-- P2: cancel_requested experiment status for Strategy Lab batch orchestration.

ALTER TABLE gdsm_strategy_experiments DROP CONSTRAINT IF EXISTS gdsm_strategy_experiments_status_check;
ALTER TABLE gdsm_strategy_experiments ADD CONSTRAINT gdsm_strategy_experiments_status_check
    CHECK (status IN (
        'draft',
        'queued',
        'running',
        'cancel_requested',
        'completed',
        'failed',
        'cancelled'
    ));