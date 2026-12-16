CREATE TABLE aws_operator_commands (
    operator_id TEXT NOT NULL,
    command_key TEXT NOT NULL,
    request_hash BYTEA NOT NULL,
    action TEXT NOT NULL,
    target TEXT NOT NULL,
    key_intent TEXT,
    provisioned_key_id TEXT,
    result JSONB,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    completed_at TIMESTAMPTZ,
    PRIMARY KEY (operator_id, command_key)
);

CREATE UNIQUE INDEX aws_relayer_name ON relayers (name) WHERE aws_network IS NOT NULL;
ALTER TABLE sent_transactions ADD COLUMN aws_escalation_requested BOOLEAN NOT NULL DEFAULT FALSE;
