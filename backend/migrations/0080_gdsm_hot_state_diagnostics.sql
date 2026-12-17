-- Additive migration: diagnostic history leaves the hot strategy row.
--
-- `engine.hold_first.log`, `engine.residual_log` and the cancel details of finished orders
-- were read and rewritten with every event transaction (about 690 KB of an 830 KB row on
-- 2026-12-17). `gdsm_archive_engine` now moves them to `gdsm_engine_history` on the next
-- save of a strategy; `gdsm_read_engine` puts them back for the detailed API, operator
-- actions and legacy ticks. Nothing is dropped: the first save after this migration
-- archives what the row holds.
--
-- Schema compatibility: no table or column changes; the hot row keeps its shape (the two
-- logs become empty arrays, `cancel_meta` keeps only live orders).
--
-- Rollback: an image-only rollback is refused, as for every migration (the previous
-- binary fails closed on a ledger newer than its own head). Roll back by restoring the
-- pre-deploy backup, or forward with a new migration that re-creates the 0076 functions;
-- rows of kinds 'hold_first_log', 'residual_log' and 'cancel_meta' may stay, the 0076
-- functions ignore them.
GRANT DELETE ON gdsm_engine_history TO pommarket_app, pommarket_worker;

CREATE OR REPLACE FUNCTION gdsm_archive_engine(p_strategy uuid, p_user uuid, p_state jsonb, p_delta boolean)
RETURNS jsonb LANGUAGE plpgsql AS $$
DECLARE
    engine jsonb := p_state->'engine';
    name text;
    path text[];
    keep_rows integer;
    hot_orders jsonb;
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

    -- Diagnostic history leaves the hot row. A record's key is its content, so
    -- archiving the same record again (a full, non-delta save) adds nothing.
    FOR name, path, keep_rows IN
        SELECT * FROM (VALUES
            ('hold_first_log', ARRAY['hold_first', 'log'], 2000),
            ('residual_log', ARRAY['residual_log'], 1000)) logs(name, path, keep_rows)
    LOOP
        IF jsonb_typeof(engine #> path) = 'array' AND jsonb_array_length(engine #> path) > 0 THEN
            INSERT INTO gdsm_engine_history (strategy_id, user_id, kind, key, payload)
            SELECT p_strategy, p_user, name,
                   COALESCE(record.value->>'ts', '0') || ':' || md5(record.value::text), record.value
            FROM jsonb_array_elements(engine #> path) WITH ORDINALITY record
            ORDER BY record.ordinality
            ON CONFLICT DO NOTHING;
            engine := jsonb_set(engine, path, '[]');
            -- Bounded: only the newest rows of a diagnostic log are kept.
            DELETE FROM gdsm_engine_history
            WHERE strategy_id = p_strategy AND kind = name
              AND seq <= (
                  SELECT seq FROM gdsm_engine_history
                  WHERE strategy_id = p_strategy AND kind = name
                  ORDER BY seq DESC OFFSET keep_rows LIMIT 1);
        END IF;
    END LOOP;

    -- Cancel details stay hot only while their order does: a live order, or one a queued
    -- replacement still refers to. The rest is kept in history under the order id.
    IF jsonb_typeof(engine->'cancel_meta') = 'object' AND engine->'cancel_meta' <> '{}'::jsonb THEN
        SELECT COALESCE(jsonb_agg(record->>'id'), '[]') INTO hot_orders
        FROM jsonb_array_elements(COALESCE(engine->'orders', '[]')) record
        WHERE (record->>'status') NOT IN ('filled', 'cancelled', 'expired', 'rejected')
           OR EXISTS (
                SELECT 1 FROM jsonb_array_elements(COALESCE(engine->'pending_replaces', '[]')) pending
                WHERE pending->>'replaces_order_id' = record->>'id');
        INSERT INTO gdsm_engine_history (strategy_id, user_id, kind, key, payload)
        SELECT p_strategy, p_user, 'cancel_meta', meta.key, meta.value
        FROM jsonb_each(engine->'cancel_meta') meta
        WHERE NOT hot_orders ? meta.key
        ON CONFLICT (strategy_id, kind, key) DO UPDATE SET payload = EXCLUDED.payload
        WHERE gdsm_engine_history.payload IS DISTINCT FROM EXCLUDED.payload;
        engine := jsonb_set(engine, '{cancel_meta}', COALESCE((
            SELECT jsonb_object_agg(meta.key, meta.value)
            FROM jsonb_each(engine->'cancel_meta') meta
            WHERE hot_orders ? meta.key), '{}'));
    END IF;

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

CREATE OR REPLACE FUNCTION gdsm_read_engine(p_strategy uuid, p_state jsonb, p_orders_only boolean DEFAULT false)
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
    -- Cancel details of finished orders belong to the order ledger.
    SELECT COALESCE(jsonb_object_agg(key, payload), '{}') INTO records
    FROM gdsm_engine_history WHERE strategy_id = p_strategy AND kind = 'cancel_meta';
    engine := jsonb_set(engine, '{cancel_meta}', records || COALESCE(engine->'cancel_meta', '{}'));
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
    -- Diagnostic history: the newest rows of each log, oldest first, then whatever the hot
    -- row still holds.
    IF jsonb_typeof(engine->'hold_first') = 'object' THEN
        SELECT COALESCE(jsonb_agg(payload ORDER BY seq), '[]') INTO records
        FROM (SELECT payload, seq FROM gdsm_engine_history
              WHERE strategy_id = p_strategy AND kind = 'hold_first_log'
              ORDER BY seq DESC LIMIT 500) newest;
        engine := jsonb_set(engine, '{hold_first,log}',
            records || COALESCE(engine->'hold_first'->'log', '[]'));
    END IF;
    SELECT COALESCE(jsonb_agg(payload ORDER BY seq), '[]') INTO records
    FROM (SELECT payload, seq FROM gdsm_engine_history
          WHERE strategy_id = p_strategy AND kind = 'residual_log'
          ORDER BY seq DESC LIMIT 64) newest;
    engine := jsonb_set(engine, '{residual_log}', records || COALESCE(engine->'residual_log', '[]'));
    RETURN jsonb_set(p_state, '{engine}', engine);
END;
$$;
