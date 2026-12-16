-- Keep the exact page total while bounding the rows sorted for an order page.
-- The old function materialized the complete active+cold UNION twice (page and
-- count), spilling large cold histories to temporary files.
CREATE OR REPLACE FUNCTION gdsm_read_order_page(
    p_strategy uuid,
    p_state jsonb,
    p_offset bigint,
    p_limit integer
) RETURNS jsonb LANGUAGE sql STABLE AS $$
    WITH bounds AS MATERIALIZED (
        SELECT GREATEST(p_offset, 0)::bigint AS offset_rows,
               GREATEST(p_limit, 0)::bigint AS limit_rows,
               LEAST(
                   GREATEST(p_offset, 0)::numeric + GREATEST(p_limit, 0)::numeric,
                   9223372036854775807::numeric
               )::bigint AS candidate_limit
    ), active AS MATERIALIZED (
        SELECT value AS payload,
               (value->>'placed_ts')::bigint AS placed,
               (9223372036854775807 - 1000000 + ordinality) AS seq
        FROM jsonb_array_elements(COALESCE(p_state->'engine'->'orders', '[]'::jsonb))
             WITH ORDINALITY
    ), active_candidates AS (
        SELECT payload, placed, seq
        FROM active
        ORDER BY placed DESC, seq DESC
        LIMIT (SELECT candidate_limit FROM bounds)
    ), cold_candidates AS (
        SELECT cold.payload,
               (cold.payload->>'placed_ts')::bigint AS placed,
               cold.seq
        FROM gdsm_engine_history cold
        WHERE p_state ? 'history_version'
          AND cold.strategy_id = p_strategy
          AND cold.kind = 'order'
          AND NOT EXISTS (
              SELECT 1 FROM active
              WHERE active.payload->>'id' = cold.key
          )
        ORDER BY (cold.payload->>'placed_ts')::bigint DESC, cold.seq DESC
        LIMIT (SELECT candidate_limit FROM bounds)
    ), page_rows AS (
        SELECT payload, placed, seq FROM active_candidates
        UNION ALL
        SELECT payload, placed, seq FROM cold_candidates
    ), page AS (
        SELECT COALESCE(jsonb_agg(page_rows.payload ORDER BY page_rows.placed DESC, page_rows.seq DESC), '[]'::jsonb) AS orders
        FROM (
            SELECT page_rows.payload, page_rows.placed, page_rows.seq
            FROM page_rows
            ORDER BY page_rows.placed DESC, page_rows.seq DESC
            OFFSET (SELECT offset_rows FROM bounds)
            LIMIT (SELECT limit_rows FROM bounds)
        ) page_rows
    ), total AS (
        SELECT (SELECT count(*)::bigint FROM active)
             + (SELECT count(*)::bigint
                FROM gdsm_engine_history cold
                WHERE p_state ? 'history_version'
                  AND cold.strategy_id = p_strategy
                  AND cold.kind = 'order'
                  AND NOT EXISTS (
                      SELECT 1 FROM active
                      WHERE active.payload->>'id' = cold.key
                  )) AS count
    )
    SELECT jsonb_build_object('orders', page.orders, 'total', total.count)
    FROM page, total
$$;

GRANT EXECUTE ON FUNCTION gdsm_read_order_page(uuid, jsonb, bigint, integer)
    TO pommarket_app, pommarket_worker;
