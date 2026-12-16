ALTER TABLE tx_hashes
    ADD COLUMN raw_signed_tx BYTEA,
    ADD COLUMN next_broadcast_at TIMESTAMPTZ,
    ADD COLUMN broadcast_attempts INTEGER NOT NULL DEFAULT 0,
    ADD COLUMN broadcast_at TIMESTAMPTZ;

CREATE INDEX tx_hashes_broadcast_due ON tx_hashes (next_broadcast_at)
    WHERE raw_signed_tx IS NOT NULL AND broadcast_at IS NULL;

ALTER TABLE aws_submissions ADD COLUMN submitted_at TIMESTAMPTZ;

CREATE OR REPLACE FUNCTION aws_submission_changed() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'INSERT' THEN
        PERFORM aws_enqueue_transaction_update(NEW, 'queued', NULL);
    ELSIF NEW.dropped_at IS DISTINCT FROM OLD.dropped_at THEN
        PERFORM aws_enqueue_transaction_update(
            NEW,
            CASE WHEN NEW.dropped_at IS NOT NULL THEN 'dropped'
                 WHEN NEW.submitted_at IS NOT NULL THEN 'pending'
                 ELSE 'queued' END,
            NULL
        );
    ELSIF OLD.submitted_at IS NULL AND NEW.submitted_at IS NOT NULL AND NEW.dropped_at IS NULL THEN
        PERFORM aws_enqueue_transaction_update(NEW, 'pending', NULL);
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER aws_submission_broadcast
AFTER UPDATE OF submitted_at ON aws_submissions
FOR EACH ROW EXECUTE FUNCTION aws_submission_changed();
