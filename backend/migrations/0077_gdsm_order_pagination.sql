CREATE INDEX gdsm_engine_history_order_page
    ON gdsm_engine_history (strategy_id, ((payload->>'placed_ts')::bigint), seq)
    WHERE kind = 'order';

CREATE FUNCTION gdsm_read_order_page(
    p_strategy uuid,
    p_state jsonb,
    p_offset bigint,
    p_limit integer
) RETURNS jsonb LANGUAGE sql STABLE AS $$
    WITH active AS (
        SELECT value AS payload,
               (value->>'placed_ts')::bigint AS placed,
               (9223372036854775807 - 1000000 + ordinality) AS seq
        FROM jsonb_array_elements(COALESCE(p_state->'engine'->'orders', '[]'::jsonb))
             WITH ORDINALITY
    ), all_orders AS (
        SELECT payload, placed, seq FROM active
        WHERE NOT (p_state ? 'history_version')
        UNION ALL
        SELECT cold.payload,
               (cold.payload->>'placed_ts')::bigint,
               cold.seq
        FROM gdsm_engine_history cold
        WHERE p_state ? 'history_version'
          AND cold.strategy_id = p_strategy
          AND cold.kind = 'order'
          AND NOT EXISTS (SELECT 1 FROM active WHERE active.payload->>'id' = cold.key)
        UNION ALL
        SELECT payload, placed, seq FROM active
        WHERE p_state ? 'history_version'
    ), page AS (
        SELECT COALESCE(jsonb_agg(payload ORDER BY placed DESC, seq DESC), '[]'::jsonb) AS orders
        FROM (
            SELECT payload, placed, seq FROM all_orders
            ORDER BY placed DESC, seq DESC
            OFFSET GREATEST(p_offset, 0) LIMIT GREATEST(p_limit, 0)
        ) page_rows
    ), total AS (
        SELECT count(*)::bigint AS count FROM all_orders
    )
    SELECT jsonb_build_object('orders', page.orders, 'total', total.count)
    FROM page, total
$$;

GRANT EXECUTE ON FUNCTION gdsm_read_order_page(uuid, jsonb, bigint, integer)
    TO pommarket_app, pommarket_worker;
