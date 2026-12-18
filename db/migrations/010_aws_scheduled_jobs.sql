CREATE TABLE aws_job_runs (
    job_id TEXT PRIMARY KEY,
    slot BIGINT NOT NULL,
    lease_token UUID NOT NULL,
    lease_until TIMESTAMPTZ NOT NULL,
    completed_at TIMESTAMPTZ
);

ALTER TABLE aws_submissions ADD COLUMN job_key TEXT;
CREATE INDEX aws_submissions_outstanding_job ON aws_submissions (caller_id, job_key)
    WHERE job_key IS NOT NULL AND dropped_at IS NULL;
