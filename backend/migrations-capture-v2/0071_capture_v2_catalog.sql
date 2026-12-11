-- Additive V2 catalog. Does not alter clob_capture_* tables.
-- Not applied by this change. Do not run against production.

CREATE TABLE IF NOT EXISTS capture_v2_sessions (
    session_id          text PRIMARY KEY,
    started_at          timestamptz NOT NULL DEFAULT now(),
    ended_at            timestamptz,
    health              text NOT NULL DEFAULT 'starting'
);

CREATE TABLE IF NOT EXISTS capture_v2_tokens (
    token_id            text PRIMARY KEY,
    condition_id        text,
    outcome             text,
    session_id          text REFERENCES capture_v2_sessions (session_id)
);

CREATE TABLE IF NOT EXISTS capture_v2_files (
    file_sha256         text PRIMARY KEY,
    relative_path       text NOT NULL UNIQUE,
    shard               integer NOT NULL,
    capture_date        date NOT NULL,
    part_no             bigint NOT NULL,
    row_count           bigint NOT NULL,
    byte_count          bigint NOT NULL,
    wal_seq_end         bigint NOT NULL,
    codec               text NOT NULL,
    layout              text NOT NULL,
    schema_version      text NOT NULL,
    data_start_us       bigint,
    data_end_us         bigint,
    session_id          text,
    registered_at       timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS capture_v2_files_date_shard
    ON capture_v2_files (capture_date, shard, part_no);

CREATE TABLE IF NOT EXISTS capture_v2_gaps (
    gap_id              bigserial PRIMARY KEY,
    token_id            text NOT NULL,
    session_id          text,
    start_us            bigint NOT NULL,
    end_us              bigint,
    reason              text NOT NULL,
    quality             text NOT NULL
);

CREATE TABLE IF NOT EXISTS capture_v2_trade_cursors (
    scope_key           text PRIMARY KEY,
    cursor              text,
    taker_only          boolean NOT NULL,
    completeness        text NOT NULL,
    updated_at          timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS capture_v2_replay_pins (
    replay_id           text NOT NULL,
    file_sha256         text NOT NULL REFERENCES capture_v2_files (file_sha256),
    PRIMARY KEY (replay_id, file_sha256)
);

COMMENT ON TABLE capture_v2_files IS
    'Sealed V2 Parquet only. A row is inserted after fsync and hash check. Independent of clob_capture_segments.';
COMMENT ON COLUMN capture_v2_trade_cursors.completeness IS
    'incomplete | backfilled_trades_only | newest_page_overlap_not_a_bounded_window. Never full L2.';
