ALTER TABLE relayers
    ADD COLUMN aws_group_id TEXT,
    ADD COLUMN aws_group_active BOOLEAN NOT NULL DEFAULT FALSE,
    ADD COLUMN aws_default_priority transaction_priority NOT NULL DEFAULT 'regular',
    ADD CONSTRAINT aws_active_group_requires_id CHECK (NOT aws_group_active OR aws_group_id IS NOT NULL);

CREATE INDEX relayers_aws_group ON relayers (aws_group_id) WHERE aws_group_active;

CREATE TABLE aws_submissions (
    tx_id VARCHAR(255) PRIMARY KEY REFERENCES transactions(id) ON DELETE CASCADE,
    caller_id TEXT NOT NULL,
    request_hash BYTEA NOT NULL,
    network TEXT NOT NULL CHECK (network IN ('ethereum', 'optimism', 'worldchain')),
    transaction_type JSONB NOT NULL,
    metadata TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    dropped_at TIMESTAMPTZ,
    mined_block BIGINT
);

CREATE INDEX transactions_relayer_nonce ON transactions (relayer_id, nonce);
CREATE INDEX tx_hashes_transaction ON tx_hashes (tx_id);
