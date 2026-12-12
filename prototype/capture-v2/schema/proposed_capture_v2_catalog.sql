-- PROPOSAL ONLY. Do not apply to production.
-- Assign the next free backend/migrations/00NN number at cutover approval.
-- One row per sealed Parquet file, never one row per market event.
-- Registration is idempotent on file_sha256.

CREATE TABLE IF NOT EXISTS capture_v2_files (
    file_sha256        text PRIMARY KEY,
    relative_path      text NOT NULL UNIQUE,
    shard              integer NOT NULL,
    capture_date       date NOT NULL,
    part_no            bigint NOT NULL,
    row_count          bigint NOT NULL,
    byte_count         bigint NOT NULL,
    wal_seq_end        bigint NOT NULL,
    codec              text NOT NULL,
    layout             text NOT NULL,
    schema_version     text NOT NULL,
    data_start_us      bigint,
    data_end_us        bigint,
    registered_at      timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS capture_v2_files_date_shard
    ON capture_v2_files (capture_date, shard, part_no);

-- Live-capture start per token. This is metadata, not a market-event log.
CREATE TABLE IF NOT EXISTS capture_v2_coverage (
    token_id              text PRIMARY KEY,
    condition_id          text,
    market_id             text,
    live_capture_start_us bigint,
    backfill_start_us     bigint,
    backfill_end_us       bigint,
    backfill_kind         text NOT NULL DEFAULT 'none',
    updated_at            timestamptz NOT NULL DEFAULT now()
);

COMMENT ON TABLE capture_v2_files IS
    'V2 sealed-file catalog. Independent of clob_capture_segments. Batch insert on seal.';
COMMENT ON COLUMN capture_v2_coverage.backfill_kind IS
    'none | trades_only | activity_wallet | partial. Never claim full L2 history.';
