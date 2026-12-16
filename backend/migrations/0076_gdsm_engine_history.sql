-- Additive migration. An existing strategy is split under its row lock
-- when the event writer first takes ownership of its state.
ALTER TABLE gdsm_journal ADD COLUMN engine_history_seq bigint;
CREATE SEQUENCE gdsm_history_seq;
GRANT USAGE ON SEQUENCE gdsm_history_seq TO pommarket_app, pommarket_worker;
CREATE INDEX gdsm_journal_engine_history
    ON gdsm_journal (strategy_id, kind, engine_history_seq)
    WHERE engine_history_seq IS NOT NULL;

CREATE TABLE gdsm_engine_history (
    strategy_id uuid NOT NULL REFERENCES gdsm_strategies(id) ON DELETE CASCADE,
    user_id uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    kind text NOT NULL,
    key text NOT NULL,
    payload jsonb NOT NULL,
    seq bigint NOT NULL DEFAULT nextval('gdsm_history_seq'),
    PRIMARY KEY (strategy_id, kind, key)
);
CREATE INDEX gdsm_engine_history_sequence ON gdsm_engine_history (strategy_id, kind, seq);
ALTER TABLE gdsm_engine_history ENABLE ROW LEVEL SECURITY;
ALTER TABLE gdsm_engine_history FORCE ROW LEVEL SECURITY;
CREATE POLICY gdsm_engine_history_owner ON gdsm_engine_history FOR ALL
    USING (app_owns(user_id)) WITH CHECK (app_owns(user_id));
GRANT SELECT, INSERT, UPDATE ON gdsm_engine_history TO pommarket_app, pommarket_worker;

CREATE FUNCTION gdsm_archive_engine(p_strategy uuid, p_user uuid, p_state jsonb, p_delta boolean)
RETURNS jsonb LANGUAGE plpgsql AS $$
DECLARE
    engine jsonb := p_state->'engine';
    name text;
    offset_rows bigint;
BEGIN
    INSERT INTO gdsm_journal (user_id, strategy_id, kind, idempotency_key, payload, created_at, engine_history_seq)
    SELECT p_user, p_strategy, x.kind, p_strategy::text || ':' || (record.value->>'id'), record.value,
           to_timestamp(COALESCE((record.value->>'observed_ts')::bigint, (record.value->>'ts')::bigint)),
           nextval('gdsm_history_seq')
    FROM (VALUES ('fill', 'fills'), ('merge', 'merges')) x(kind, field)
    CROSS JOIN LATERAL jsonb_array_elements(COALESCE(engine->x.field, '[]')) WITH ORDINALITY record
    ORDER BY x.kind, record.ordinality
    ON CONFLICT (idempotency_key) DO UPDATE SET engine_history_seq = EXCLUDED.engine_history_seq
    WHERE gdsm_journal.engine_history_seq IS NULL
      AND gdsm_journal.strategy_id = EXCLUDED.strategy_id
      AND gdsm_journal.payload = EXCLUDED.payload;

    INSERT INTO gdsm_engine_history (strategy_id, user_id, kind, key, payload)
    SELECT p_strategy, p_user, 'order', record->>'id', record
    FROM jsonb_array_elements(COALESCE(engine->'orders', '[]')) record
    WHERE (record->>'status') IN ('filled', 'cancelled', 'expired', 'rejected')
    ON CONFLICT (strategy_id, kind, key) DO UPDATE SET payload = EXCLUDED.payload
    WHERE gdsm_engine_history.payload IS DISTINCT FROM EXCLUDED.payload;

    INSERT INTO gdsm_engine_history (strategy_id, user_id, kind, key, payload)
    SELECT p_strategy, p_user, x.field, record.value, 'null'::jsonb
    FROM (VALUES ('fill_keys'), ('merge_keys'), ('settle_keys')) x(field)
    CROSS JOIN LATERAL jsonb_array_elements_text(COALESCE(engine->x.field, '[]')) record
    ON CONFLICT DO NOTHING;

    INSERT INTO gdsm_engine_history (strategy_id, user_id, kind, key, payload)
    SELECT p_strategy, p_user, 'liquidation_keys', record.key, record.value
    FROM jsonb_each(COALESCE(engine->'liquidation_keys', '{}')) record
    ON CONFLICT (strategy_id, kind, key) DO UPDATE SET payload = EXCLUDED.payload
    WHERE gdsm_engine_history.payload IS DISTINCT FROM EXCLUDED.payload;

    FOREACH name IN ARRAY ARRAY['second_leg_secs', 'order_lifetimes_secs', 'pair_complete_secs'] LOOP
        IF jsonb_array_length(COALESCE(engine->'stats'->name, '[]')) > 0 THEN
            offset_rows := 0;
            IF p_delta THEN
                SELECT COALESCE((
                    SELECT key::bigint FROM gdsm_engine_history
                    WHERE strategy_id = p_strategy AND kind = name
                    ORDER BY seq DESC LIMIT 1), 0) INTO offset_rows;
            END IF;
            INSERT INTO gdsm_engine_history (strategy_id, user_id, kind, key, payload)
            SELECT p_strategy, p_user, name, (offset_rows + record.ordinality)::text, record.value
            FROM jsonb_array_elements(engine->'stats'->name) WITH ORDINALITY record
            ORDER BY record.ordinality
            ON CONFLICT DO NOTHING;
            engine := jsonb_set(engine, ARRAY['stats', name], '[]');
        END IF;
    END LOOP;

    engine := engine - 'fills' - 'merges' || jsonb_build_object(
        'fill_keys', '[]'::jsonb, 'merge_keys', '[]'::jsonb, 'settle_keys', '[]'::jsonb,
        'liquidation_keys', '{}'::jsonb,
        'orders', COALESCE((
            SELECT jsonb_agg(record.value ORDER BY record.ordinality)
            FROM jsonb_array_elements(COALESCE(engine->'orders', '[]')) WITH ORDINALITY record
            WHERE (record.value->>'status') NOT IN ('filled', 'cancelled', 'expired', 'rejected')
               OR EXISTS (
                    SELECT 1 FROM jsonb_array_elements(COALESCE(engine->'pending_replaces', '[]')) pending
                    WHERE pending->>'replaces_order_id' = record.value->>'id')
        ), '[]'));
    RETURN jsonb_set(p_state, '{engine}', engine) || '{"history_version":1}'::jsonb;
END;
$$;

-- Compatibility projection for detailed API, operator actions, and diagnostic legacy ticks.
-- The event writer uses the strategy's engine_state column directly.
CREATE FUNCTION gdsm_read_engine(p_strategy uuid, p_state jsonb, p_orders_only boolean DEFAULT false)
RETURNS jsonb LANGUAGE plpgsql STABLE AS $$
DECLARE
    engine jsonb := p_state->'engine';
    name text;
    records jsonb;
BEGIN
    IF NOT (p_state ? 'history_version') THEN
        RETURN p_state;
    END IF;

    SELECT COALESCE(jsonb_agg(value ORDER BY placed, seq), '[]') INTO records
    FROM (
        SELECT payload AS value, (payload->>'placed_ts')::bigint AS placed, seq
        FROM gdsm_engine_history cold
        WHERE strategy_id = p_strategy AND kind = 'order'
          AND NOT EXISTS (
              SELECT 1 FROM jsonb_array_elements(engine->'orders') active
              WHERE active->>'id' = cold.key)
        UNION ALL
        SELECT value, (value->>'placed_ts')::bigint, (9223372036854775807 - 1000000 + ordinality)
        FROM jsonb_array_elements(engine->'orders') WITH ORDINALITY
    ) orders;
    engine := jsonb_set(engine, '{orders}', records);
    IF p_orders_only THEN
        RETURN jsonb_set(p_state, '{engine}', engine);
    END IF;

    FOREACH name IN ARRAY ARRAY['fill', 'merge'] LOOP
        SELECT COALESCE(jsonb_agg(payload ORDER BY engine_history_seq), '[]') INTO records
        FROM gdsm_journal
        WHERE strategy_id = p_strategy AND kind = name AND engine_history_seq IS NOT NULL;
        engine := jsonb_set(engine, ARRAY[name || 's'], records);
    END LOOP;
    FOREACH name IN ARRAY ARRAY['fill_keys', 'merge_keys', 'settle_keys'] LOOP
        SELECT COALESCE(jsonb_agg(key ORDER BY key), '[]') INTO records
        FROM gdsm_engine_history WHERE strategy_id = p_strategy AND kind = name;
        engine := jsonb_set(engine, ARRAY[name], records);
    END LOOP;
    FOREACH name IN ARRAY ARRAY['second_leg_secs', 'order_lifetimes_secs', 'pair_complete_secs'] LOOP
        SELECT COALESCE(jsonb_agg(payload ORDER BY seq), '[]') INTO records
        FROM gdsm_engine_history WHERE strategy_id = p_strategy AND kind = name;
        engine := jsonb_set(engine, ARRAY['stats', name], records);
    END LOOP;
    SELECT COALESCE(jsonb_object_agg(key, payload), '{}') INTO records
    FROM gdsm_engine_history WHERE strategy_id = p_strategy AND kind = 'liquidation_keys';
    engine := jsonb_set(engine, '{liquidation_keys}', records);
    RETURN jsonb_set(p_state, '{engine}', engine);
END;
$$;
