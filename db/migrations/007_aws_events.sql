CREATE TABLE aws_outbox (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    stream TEXT NOT NULL CHECK (stream IN ('transactions', 'relayers')),
    entity_id TEXT NOT NULL,
    payload JSONB NOT NULL,
    destination TEXT,
    detail_type TEXT,
    attempts INTEGER NOT NULL DEFAULT 0,
    next_attempt_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    delivered_at TIMESTAMPTZ,
    failed_at TIMESTAMPTZ
);

CREATE INDEX aws_outbox_ready ON aws_outbox (stream, next_attempt_at, id)
    WHERE delivered_at IS NULL AND failed_at IS NULL;
CREATE INDEX aws_outbox_undelivered_by_entity ON aws_outbox (stream, entity_id, id)
    WHERE delivered_at IS NULL;

CREATE FUNCTION aws_enqueue_transaction_update(
    submission aws_submissions,
    status TEXT,
    mined_hash BYTEA
) RETURNS VOID LANGUAGE SQL AS $$
    INSERT INTO aws_outbox (stream, entity_id, payload)
    VALUES ('transactions', submission.tx_id, jsonb_build_object(
        'txId', submission.tx_id,
        'txHash', '0x' || COALESCE(encode(mined_hash, 'hex'), repeat('0', 64)),
        'status', status || ':' || submission.network,
        'transactionType', upper(left(submission.transaction_type #>> '{}', 1))
            || substr(submission.transaction_type #>> '{}', 2),
        'metadata', submission.metadata
    ));
$$;

CREATE FUNCTION aws_submission_changed() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'INSERT' THEN
        PERFORM aws_enqueue_transaction_update(NEW, 'queued', NULL);
    ELSIF NEW.dropped_at IS DISTINCT FROM OLD.dropped_at THEN
        PERFORM aws_enqueue_transaction_update(
            NEW,
            CASE WHEN NEW.dropped_at IS NULL THEN 'queued' ELSE 'dropped' END,
            NULL
        );
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER aws_submission_update
AFTER INSERT OR UPDATE OF dropped_at ON aws_submissions
FOR EACH ROW EXECUTE FUNCTION aws_submission_changed();

CREATE FUNCTION aws_sent_transaction_changed() RETURNS TRIGGER LANGUAGE plpgsql AS $$
DECLARE
    submission aws_submissions;
    winning_hash BYTEA;
    old_winning_hash BYTEA;
    winning_block BIGINT;
BEGIN
    IF NEW.status IN ('mined', 'finalized') THEN
        winning_hash := NEW.valid_tx_hash;
        SELECT bt.block_number INTO winning_block
        FROM transactions t JOIN relayers r ON t.relayer_id = r.id
        JOIN block_txs bt ON bt.chain_id = r.chain_id AND bt.tx_hash = winning_hash
        WHERE t.id = NEW.tx_id
        ORDER BY bt.block_number DESC LIMIT 1;
    END IF;
    IF TG_OP = 'UPDATE' AND OLD.status IN ('mined', 'finalized') THEN
        old_winning_hash := OLD.valid_tx_hash;
    END IF;

    UPDATE aws_submissions
    SET updated_at = now(),
        mined_block = CASE WHEN winning_hash IS NULL THEN NULL
                           WHEN winning_hash = old_winning_hash THEN COALESCE(winning_block, mined_block)
                           ELSE winning_block END
    WHERE tx_id = NEW.tx_id
    RETURNING * INTO submission;
    IF NOT FOUND THEN
        RETURN NEW;
    END IF;
    IF TG_OP = 'INSERT' OR OLD.status <> NEW.status OR old_winning_hash IS DISTINCT FROM winning_hash THEN
        IF (submission.dropped_at IS NULL OR winning_hash IS NOT NULL)
            AND (TG_OP <> 'INSERT' OR winning_hash IS NOT NULL) THEN
            PERFORM aws_enqueue_transaction_update(submission, NEW.status::text, winning_hash);
        END IF;
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER aws_sent_transaction_update
AFTER INSERT OR UPDATE OF status, valid_tx_hash ON sent_transactions
FOR EACH ROW EXECUTE FUNCTION aws_sent_transaction_changed();

ALTER TABLE relayers
    ADD COLUMN aws_network TEXT CHECK (aws_network IN ('ethereum', 'optimism', 'worldchain')),
    ADD COLUMN aws_key_reference TEXT,
    ADD COLUMN aws_transaction_type JSONB NOT NULL DEFAULT '"all"',
    ADD COLUMN aws_max_l1_gas_price BYTEA,
    ADD COLUMN aws_max_l2_gas_price BYTEA,
    ADD COLUMN aws_funding_amount BYTEA;

CREATE FUNCTION aws_relayer_image(r relayers) RETURNS JSONB LANGUAGE SQL STABLE AS $$
    SELECT jsonb_strip_nulls(jsonb_build_object(
        'id', jsonb_build_object('S', trim(r.id)),
        'name', jsonb_build_object('S', r.name),
        'network', jsonb_build_object('S', r.aws_network),
        'nonce', jsonb_build_object('N', r.nonce::text),
        'current_nonce', jsonb_build_object('N', GREATEST(r.current_nonce - 1, 0)::text),
        'kms_key_id', CASE WHEN r.aws_key_reference IS NOT NULL THEN jsonb_build_object('S', r.aws_key_reference) END,
        'address', jsonb_build_object('S', '0x' || encode(r.address, 'hex')),
        'created_at', jsonb_build_object('N', floor(extract(epoch FROM r.created_at))::bigint::text),
        'updated_at', jsonb_build_object('N', floor(extract(epoch FROM r.updated_at))::bigint::text),
        'transaction_type', jsonb_build_object('S', upper(left(r.aws_transaction_type #>> '{}', 1))
            || substr(r.aws_transaction_type #>> '{}', 2)),
        'max_l1_gas_price', jsonb_build_object('S', '0x' || COALESCE(NULLIF(ltrim(encode(r.aws_max_l1_gas_price, 'hex'), '0'), ''), '0')),
        'max_l2_gas_price', jsonb_build_object('S', '0x' || COALESCE(NULLIF(ltrim(encode(r.aws_max_l2_gas_price, 'hex'), '0'), ''), '0')),
        'tx_priority', jsonb_build_object('S', r.aws_default_priority::text),
        'disabled', jsonb_build_object('BOOL', NOT r.enabled),
        'balance_check', jsonb_build_object('BOOL', false),
        'relayer_group_id', CASE WHEN r.aws_group_id IS NOT NULL THEN jsonb_build_object('S', r.aws_group_id) END,
        'is_active_relayer_group_member', jsonb_build_object('BOOL', r.aws_group_active)
    ));
$$;

CREATE FUNCTION aws_relayer_changed() RETURNS TRIGGER LANGUAGE plpgsql AS $$
DECLARE
    old_image JSONB;
    new_image JSONB;
    entity TEXT;
    event_name TEXT;
BEGIN
    IF TG_OP <> 'INSERT' AND OLD.aws_network IS NOT NULL THEN
        old_image := aws_relayer_image(OLD);
        entity := trim(OLD.id);
    END IF;
    IF TG_OP <> 'DELETE' AND NEW.aws_network IS NOT NULL THEN
        new_image := aws_relayer_image(NEW);
        entity := trim(NEW.id);
    END IF;
    IF old_image IS NOT DISTINCT FROM new_image THEN
        RETURN NULL;
    END IF;
    event_name := CASE WHEN old_image IS NULL THEN 'INSERT'
                       WHEN new_image IS NULL THEN 'REMOVE' ELSE 'MODIFY' END;
    INSERT INTO aws_outbox (stream, entity_id, payload)
    VALUES ('relayers', entity, jsonb_build_object(
        'eventName', event_name,
        'eventSource', 'aws:dynamodb',
        'dynamodb', jsonb_strip_nulls(jsonb_build_object(
            'Keys', jsonb_build_object('id', jsonb_build_object('S', entity)),
            'OldImage', old_image,
            'NewImage', new_image,
            'ApproximateCreationDateTime', floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint
        ))
    ));
    RETURN NULL;
END;
$$;

CREATE TRIGGER aws_relayer_update
AFTER INSERT OR UPDATE OR DELETE ON relayers
FOR EACH ROW EXECUTE FUNCTION aws_relayer_changed();
