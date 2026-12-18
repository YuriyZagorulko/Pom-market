-- Additive migration: the hot GDSM strategy state is stored per market.
--
-- Until now every event transaction rewrote the whole `engine_state` document (about
-- 144 KB for 34 markets on 2026-12-17, 87 % of the server's WAL). From this migration on
-- a strategy that the event writer saves keeps a small core in `engine_state` and one row
-- per market in `gdsm_strategy_state_parts`; a save rewrites only the rows whose content
-- changed. `gdsm_state_doc` puts the document back together for every reader.
--
-- Nothing is moved by this migration itself. A strategy is split under its row lock on
-- the first save by a binary that knows the format (the same pattern as 0076), so the
-- change is transactional per strategy and can be interrupted at any point.
--
-- `state_rev` counts the committed changes of a strategy's persisted inputs. The event
-- writer keeps the state in memory between transactions and trusts it only while the
-- revision it read is still the row's revision.
--
-- Fencing: a split row refuses a write that puts a whole document back (a binary from
-- before this migration). Such a binary also cannot read a split row: the core has no
-- `markets` object, which it requires.
--
-- Rollback: `docs/deployment/0081_gdsm_state_parts_rollback.sql` folds every split
-- strategy back into one document, then removes these objects and the ledger row. An
-- image-only rollback is refused, as for every migration.
ALTER TABLE gdsm_strategies ADD COLUMN state_rev bigint NOT NULL DEFAULT 0;

CREATE TABLE gdsm_strategy_state_parts (
    strategy_id uuid NOT NULL REFERENCES gdsm_strategies(id) ON DELETE CASCADE,
    user_id uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    part_key text NOT NULL,
    payload jsonb NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (strategy_id, part_key)
) WITH (fillfactor = 80);
ALTER TABLE gdsm_strategy_state_parts ENABLE ROW LEVEL SECURITY;
ALTER TABLE gdsm_strategy_state_parts FORCE ROW LEVEL SECURITY;
CREATE POLICY gdsm_strategy_state_parts_owner ON gdsm_strategy_state_parts FOR ALL
    USING (app_owns(user_id)) WITH CHECK (app_owns(user_id));
CREATE POLICY gdsm_strategy_state_parts_admin_read ON gdsm_strategy_state_parts
    FOR SELECT USING (app_is_admin());
GRANT SELECT, INSERT, UPDATE, DELETE ON gdsm_strategy_state_parts TO pommarket_app, pommarket_worker;

-- The whole state document of a strategy. A row that is not split is returned as it is.
--
-- A part holds, for one market (key `m:<condition id>`): `e` (engine maps: path -> key ->
-- value, the path joined with '/'), `orders` (the market's hot orders) and `universe` (its
-- listing). A second, small part of the market (key `o:<condition id>`) holds, in the same
-- `e` layout, what changes with nearly every book: its mark, book clock, last mid, quote
-- block and unpaired report. The core
-- keeps the order of both arrays in `order_ids` / `universe_ids`. A part that the core
-- names and the table does not hold is an error, never a silently shorter document.
--
-- STABLE on purpose: the part rows are read with the snapshot of the calling statement,
-- the one that read the core, so a reader that takes no lock always gets the core and the
-- parts of one committed save. (A VOLATILE function reads with a newer snapshot and can
-- pair an old core with new parts.)
--
-- The other side of that: a statement that WAITS for the strategy's row lock
-- (`SELECT gdsm_state_doc(...) ... FOR UPDATE`) is given the row's new version when the
-- writer commits, but this function still reads the parts with the statement's snapshot,
-- taken before the wait: the new core with the old parts. Code that reads the state under
-- a row lock therefore takes the lock in a statement of its own first
-- (`SELECT 1 FROM gdsm_strategies ... FOR UPDATE`) and reads in the next statement. The
-- count checks below turn a violation into an error whenever an order or a market was
-- added or removed in between.
CREATE FUNCTION gdsm_state_doc(p_strategy uuid, p_state jsonb)
RETURNS jsonb LANGUAGE plpgsql STABLE AS $$
DECLARE
    engine jsonb;
    maps jsonb;
    orders_by_id jsonb;
    listings jsonb;
    merged jsonb;
    field text;
    entries jsonb;
    orders jsonb;
    universe jsonb;
BEGIN
    IF p_state IS NULL OR NOT (p_state ? 'parts_version') THEN
        RETURN p_state;
    END IF;
    -- One pass over the part rows: the engine maps regrouped by field, the hot orders by
    -- id and the listings by condition id.
    WITH part AS MATERIALIZED (
        SELECT payload FROM gdsm_strategy_state_parts WHERE strategy_id = p_strategy
    )
    SELECT
        (SELECT jsonb_object_agg(grouped.field, grouped.entries)
         FROM (SELECT map.key AS field, jsonb_object_agg(entry.key, entry.value) AS entries
               FROM part
               CROSS JOIN LATERAL jsonb_each(part.payload->'e') map
               CROSS JOIN LATERAL jsonb_each(map.value) entry
               GROUP BY map.key) grouped),
        (SELECT jsonb_object_agg(record.value->>'id', record.value)
         FROM part CROSS JOIN LATERAL jsonb_array_elements(part.payload->'orders') record),
        (SELECT jsonb_object_agg(part.payload->'universe'->>'condition_id', part.payload->'universe')
         FROM part WHERE part.payload ? 'universe')
    INTO maps, orders_by_id, listings;
    maps := COALESCE(maps, '{}'::jsonb);
    orders_by_id := COALESCE(orders_by_id, '{}'::jsonb);
    listings := COALESCE(listings, '{}'::jsonb);

    engine := '{"markets":{}}'::jsonb || (p_state->'engine');
    -- Top-level maps in one merge; a nested one (path joined with '/') on its own.
    SELECT jsonb_object_agg(map.key, COALESCE(engine->map.key, '{}'::jsonb) || map.value) INTO merged
    FROM jsonb_each(maps) map WHERE position('/' IN map.key) = 0;
    engine := engine || COALESCE(merged, '{}'::jsonb);
    FOR field, entries IN SELECT map.key, map.value FROM jsonb_each(maps) map WHERE position('/' IN map.key) > 0 LOOP
        engine := jsonb_set(engine, string_to_array(field, '/'),
            COALESCE(engine #> string_to_array(field, '/'), '{}'::jsonb) || entries);
    END LOOP;

    IF p_state ? 'order_ids' THEN
        SELECT COALESCE(jsonb_agg(orders_by_id->listed.id ORDER BY listed.position)
                        FILTER (WHERE orders_by_id ? listed.id), '[]'::jsonb) INTO orders
        FROM jsonb_array_elements_text(p_state->'order_ids') WITH ORDINALITY listed(id, position);
        IF jsonb_array_length(orders) <> jsonb_array_length(p_state->'order_ids') THEN
            RAISE EXCEPTION 'gdsm strategy %: % of % hot orders found in the state parts',
                p_strategy, jsonb_array_length(orders), jsonb_array_length(p_state->'order_ids');
        END IF;
        engine := jsonb_set(engine, '{orders}', orders);
    END IF;

    universe := p_state->'universe';
    IF p_state ? 'universe_ids' THEN
        SELECT COALESCE(jsonb_agg(listings->listed.id ORDER BY listed.position)
                        FILTER (WHERE listings ? listed.id), '[]'::jsonb) INTO universe
        FROM jsonb_array_elements_text(p_state->'universe_ids') WITH ORDINALITY listed(id, position);
        IF jsonb_array_length(universe) <> jsonb_array_length(p_state->'universe_ids') THEN
            RAISE EXCEPTION 'gdsm strategy %: % of % universe markets found in the state parts',
                p_strategy, jsonb_array_length(universe), jsonb_array_length(p_state->'universe_ids');
        END IF;
    END IF;

    RETURN (p_state - 'parts_version' - 'order_ids' - 'universe_ids')
        || jsonb_build_object('engine', engine, 'universe', universe);
END;
$$;
GRANT EXECUTE ON FUNCTION gdsm_state_doc(uuid, jsonb) TO pommarket_app, pommarket_worker;

-- Revision and format guard of a strategy row.
CREATE FUNCTION gdsm_strategy_state_guard() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF OLD.engine_state ? 'parts_version' AND NOT (NEW.engine_state ? 'parts_version')
        AND COALESCE(current_setting('pom.gdsm_parts_fold', true), '') <> 'on'
    THEN
        RAISE EXCEPTION 'gdsm strategy % keeps its state in parts: a whole-document write is refused', OLD.id
            USING HINT = 'This binary predates migration 0081. Fold the state back with the 0081 rollback script before running it.';
    END IF;
    -- A writer that knows the revision advances it itself. Any other change of what a
    -- step reads advances it here, so a state held in memory is never trusted past it.
    IF NEW.state_rev = OLD.state_rev AND (
        NEW.status IS DISTINCT FROM OLD.status
        OR NEW.quote_mode IS DISTINCT FROM OLD.quote_mode
        OR NEW.sim_mode IS DISTINCT FROM OLD.sim_mode
        OR NEW.deleted_at IS DISTINCT FROM OLD.deleted_at
        OR NEW.user_id IS DISTINCT FROM OLD.user_id
        OR NEW.trading_account_id IS DISTINCT FROM OLD.trading_account_id
        OR NEW.bankroll_usd IS DISTINCT FROM OLD.bankroll_usd
        OR NEW.available_cash_usd IS DISTINCT FROM OLD.available_cash_usd
        OR NEW.reserved_cash_usd IS DISTINCT FROM OLD.reserved_cash_usd
        OR NEW.invested_capital_usd IS DISTINCT FROM OLD.invested_capital_usd
        OR NEW.realized_pnl_usd IS DISTINCT FROM OLD.realized_pnl_usd
        OR NEW.config IS DISTINCT FROM OLD.config
        OR NEW.engine_state IS DISTINCT FROM OLD.engine_state)
    THEN
        NEW.state_rev := OLD.state_rev + 1;
    END IF;
    RETURN NEW;
END;
$$;
CREATE TRIGGER gdsm_strategy_state_guard BEFORE UPDATE ON gdsm_strategies
    FOR EACH ROW EXECUTE FUNCTION gdsm_strategy_state_guard();

-- Fold a split strategy back into one document (the format before this migration), in
-- the caller's transaction. Used by the rollback script and by tests. The next save by a
-- binary that knows the format splits the strategy again.
CREATE FUNCTION gdsm_fold_state_parts(p_strategy uuid) RETURNS boolean LANGUAGE plpgsql AS $$
DECLARE
    folded boolean;
BEGIN
    -- Lock first, compose in the next statement (see `gdsm_state_doc`).
    PERFORM 1 FROM gdsm_strategies WHERE id = p_strategy FOR NO KEY UPDATE;
    PERFORM set_config('pom.gdsm_parts_fold', 'on', true);
    UPDATE gdsm_strategies SET engine_state = gdsm_state_doc(id, engine_state)
    WHERE id = p_strategy AND engine_state ? 'parts_version';
    folded := FOUND;
    DELETE FROM gdsm_strategy_state_parts WHERE strategy_id = p_strategy;
    PERFORM set_config('pom.gdsm_parts_fold', 'off', true);
    RETURN folded;
END;
$$;
REVOKE ALL ON FUNCTION gdsm_fold_state_parts(uuid) FROM PUBLIC;
