-- Polymarket market/event image URL from Gamma API (icon / image fields).

ALTER TABLE clob_capture_watchlist
    ADD COLUMN IF NOT EXISTS icon_url text;

COMMENT ON COLUMN clob_capture_watchlist.icon_url IS 'HTTPS image URL from Gamma (icon or image); shared across event siblings when imported from an event URL';