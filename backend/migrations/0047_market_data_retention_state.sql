-- Retention worker state. 0040–0046 are unchanged.

ALTER TABLE market_data_segment_state DROP CONSTRAINT IF EXISTS market_data_segment_state_state_check;
ALTER TABLE market_data_segment_state ADD CONSTRAINT market_data_segment_state_state_check
    CHECK (state IN ('active', 'repack', 'deleting', 'deleted'));
ALTER TABLE market_data_segment_state ADD COLUMN IF NOT EXISTS detail jsonb NOT NULL DEFAULT '{}'::jsonb;
