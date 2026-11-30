-- Human-readable Polymarket event title for Historical Data grouping (gamma event import).

ALTER TABLE clob_capture_watchlist
    ADD COLUMN IF NOT EXISTS gamma_event_title text;