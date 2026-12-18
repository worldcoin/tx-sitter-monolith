use std::collections::BTreeMap;

use ethers_core::types::{H256, U256};
use sha3::{Digest, Sha3_256};
use sqlx::types::Json;

use super::wrappers::address::AddressWrapper;
use super::wrappers::h256::H256Wrapper;
use super::wrappers::hex_u256::HexU256Wrapper;
use super::Database;
use crate::transactions::{
    Network, Status, Submission, SubmitError, Target, TransactionRecord,
    TransactionType,
};
use crate::types::TransactionPriority;

impl Database {
    pub(crate) async fn submit_aws(
        &self,
        caller_id: &str,
        id: &str,
        submission: &Submission,
        networks: &BTreeMap<u64, Network>,
    ) -> Result<(), SubmitError> {
        self.admit_aws(caller_id, id, submission, networks, None)
            .await
    }

    pub(crate) async fn submit_aws_job(
        &self,
        caller_id: &str,
        id: &str,
        submission: &Submission,
        networks: &BTreeMap<u64, Network>,
        job_key: &str,
        expected_nonce: u64,
    ) -> Result<(), SubmitError> {
        self.admit_aws(
            caller_id,
            id,
            submission,
            networks,
            Some((job_key, expected_nonce)),
        )
        .await
    }

    async fn admit_aws(
        &self,
        caller_id: &str,
        id: &str,
        submission: &Submission,
        networks: &BTreeMap<u64, Network>,
        job: Option<(&str, u64)>,
    ) -> Result<(), SubmitError> {
        let fingerprint = Sha3_256::digest(serde_json::to_vec(submission)?);
        let mut tx = self.pool.begin().await?;
        // Serialize admission by request ID before selecting or locking a signer.
        sqlx::query(
            "SELECT pg_advisory_xact_lock(hashtextextended($1, 94216))",
        )
        .bind(id)
        .execute(tx.as_mut())
        .await?;

        let existing: Option<(Option<String>, Option<Vec<u8>>)> = sqlx::query_as(
            "SELECT a.caller_id, a.request_hash FROM transactions t LEFT JOIN aws_submissions a ON a.tx_id = t.id WHERE t.id = $1",
        )
        .bind(id)
        .fetch_optional(tx.as_mut())
        .await?;
        if let Some((caller, hash)) = existing {
            return if caller.as_deref() == Some(caller_id)
                && hash.as_deref() == Some(&fingerprint[..])
            {
                Ok(())
            } else {
                Err(SubmitError::Conflict)
            };
        }

        let (relayer, group) = match &submission.target {
            Target::Relayer(id) => (Some(id), None),
            Target::Group(id) => (None, Some(id)),
        };
        let candidate: Option<(String, i64, i64, TransactionPriority, bool)> =
            sqlx::query_as(
                r#"
                SELECT id, chain_id, nonce, aws_default_priority,
                       nonce - current_nonce >= max_queued_txs AS queue_full
                FROM relayers
                WHERE enabled AND nonce >= current_nonce
                  AND (($1::text IS NOT NULL AND id = $1)
                    OR ($2::text IS NOT NULL AND aws_group_id = $2
                        AND aws_group_active))
                ORDER BY queue_full, nonce - current_nonce, id
                LIMIT 1
                FOR UPDATE
                "#,
            )
            .bind(relayer)
            .bind(group)
            .fetch_optional(tx.as_mut())
            .await?;
        let (relayer_id, chain_id, nonce, default_priority, full) =
            candidate.ok_or(SubmitError::Unavailable)?;
        if job.is_some_and(|(_, expected)| expected != nonce as u64) {
            return Err(SubmitError::Conflict);
        }
        if full {
            return Err(SubmitError::QueueFull);
        }

        let chain_id = chain_id as u64;
        let network = networks
            .get(&chain_id)
            .copied()
            .or_else(|| Network::from_chain_id(chain_id))
            .ok_or(SubmitError::Unavailable)?;
        if let Some(group) = group {
            if Network::from_group_id(group) != Some(network) {
                return Err(SubmitError::Unavailable);
            }
        }

        let sql = r#"
            INSERT INTO transactions (id, tx_to, data, value, gas_limit, priority, relayer_id, nonce)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
            ON CONFLICT (id) DO NOTHING
        "#;
        let inserted = sqlx::query(sql)
            .bind(id)
            .bind(submission.to.as_bytes())
            .bind(&submission.data)
            .bind(HexU256Wrapper(submission.value))
            .bind(HexU256Wrapper(if job.is_some() {
                submission.gas_limit
            } else {
                submission.gas_limit.max(U256::from(50_000))
            }))
            .bind(submission.priority.unwrap_or(default_priority))
            .bind(&relayer_id)
            .bind(nonce)
            .execute(tx.as_mut())
            .await?;
        if inserted.rows_affected() != 1 {
            return Err(SubmitError::Conflict);
        }
        sqlx::query("UPDATE relayers SET nonce = nonce + 1, updated_at = now() WHERE id = $1")
            .bind(&relayer_id)
            .execute(tx.as_mut())
            .await?;
        sqlx::query(
            r#"
            INSERT INTO aws_submissions (tx_id, caller_id, request_hash, network, transaction_type, metadata, job_key)
            VALUES ($1, $2, $3, $4, $5, $6, $7)
            "#,
        )
        .bind(id)
        .bind(caller_id)
        .bind(&fingerprint[..])
        .bind(network.as_str())
        .bind(Json(submission.transaction_type))
        .bind(&submission.metadata)
        .bind(job.map(|(key, _)| key))
        .execute(tx.as_mut())
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn read_aws_transactions(
        &self,
        id: Option<&str>,
        relayer: Option<&str>,
        status: Option<Status>,
        caller_id: &str,
        readable_relayers: &[String],
    ) -> eyre::Result<Vec<TransactionRecord>> {
        let rows: Vec<StoredTransaction> = sqlx::query_as(
            r#"
            SELECT t.id, t.tx_to AS "to", t.data, t.value, t.gas_limit, t.nonce,
                   t.priority, a.metadata, a.transaction_type, a.network, state.status,
                   CASE WHEN s.status IN ('mined', 'finalized') THEN s.valid_tx_hash END AS tx_hash,
                   COALESCE(a.mined_block, block.block_number, 0) AS block_mined_at,
                   r.id AS relayer_id, r.name AS relayer_name, r.address AS relayer_address,
                   s.initial_max_fee_per_gas, s.initial_max_priority_fee_per_gas,
                   h.max_fee_per_gas, h.max_priority_fee_per_gas,
                   ARRAY(SELECT tx_hash FROM tx_hashes WHERE tx_id = t.id ORDER BY created_at, tx_hash) AS attempts,
                   floor(extract(epoch FROM a.created_at))::bigint AS created_at,
                   floor(extract(epoch FROM a.updated_at))::bigint AS updated_at,
                   COALESCE(floor(extract(epoch FROM a.submitted_at))::bigint, 0) AS first_submitted_at,
                   COALESCE(floor(extract(epoch FROM s.mined_at))::bigint, 0) AS mined_at,
                   COALESCE(s.escalation_count, 0) AS escalation_count, COALESCE(s.reorg, FALSE) AS reorg
            FROM aws_submissions a
            JOIN transactions t ON a.tx_id = t.id
            JOIN relayers r ON t.relayer_id = r.id
            LEFT JOIN sent_transactions s ON s.tx_id = t.id
            LEFT JOIN tx_hashes h ON h.tx_hash = s.valid_tx_hash
            LEFT JOIN LATERAL (
                SELECT block_number FROM block_txs
                WHERE tx_hash = s.valid_tx_hash AND chain_id = r.chain_id AND s.status IN ('mined', 'finalized')
                ORDER BY block_number DESC LIMIT 1
            ) block ON TRUE
            CROSS JOIN LATERAL (
                SELECT CASE
                    WHEN s.status IN ('mined', 'finalized') THEN s.status::text
                    WHEN a.dropped_at IS NOT NULL THEN 'dropped'
                    WHEN a.submitted_at IS NULL AND NOT COALESCE(s.reorg, FALSE) THEN 'queued'
                    ELSE COALESCE(s.status::text, 'queued')
                END AS status
            ) state
            WHERE ($1::text IS NULL OR t.id = $1)
              AND ($2::text IS NULL OR r.id = $2)
              AND ($3::text IS NULL OR state.status = $3)
              AND (($1 IS NOT NULL AND a.caller_id = $4) OR r.id = ANY($5::text[]))
            "#,
        )
        .bind(id)
        .bind(relayer)
        .bind(status.map(Status::as_str))
        .bind(caller_id)
        .bind(readable_relayers)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(Into::into).collect())
    }
}

#[derive(sqlx::FromRow)]
struct StoredTransaction {
    id: String,
    to: AddressWrapper,
    data: Vec<u8>,
    value: HexU256Wrapper,
    gas_limit: HexU256Wrapper,
    nonce: i64,
    priority: TransactionPriority,
    metadata: String,
    transaction_type: Json<TransactionType>,
    network: String,
    status: String,
    tx_hash: Option<H256Wrapper>,
    block_mined_at: i64,
    relayer_id: String,
    relayer_name: String,
    relayer_address: AddressWrapper,
    initial_max_fee_per_gas: Option<HexU256Wrapper>,
    initial_max_priority_fee_per_gas: Option<HexU256Wrapper>,
    max_fee_per_gas: Option<HexU256Wrapper>,
    max_priority_fee_per_gas: Option<HexU256Wrapper>,
    attempts: Vec<Vec<u8>>,
    created_at: i64,
    updated_at: i64,
    first_submitted_at: i64,
    mined_at: i64,
    escalation_count: i64,
    reorg: bool,
}

impl From<StoredTransaction> for TransactionRecord {
    fn from(row: StoredTransaction) -> Self {
        let quantity = |q: Option<HexU256Wrapper>| {
            q.map(|value| value.0).unwrap_or_default()
        };
        Self {
            id: row.id,
            to: row.to.0,
            data: if row.data.is_empty() {
                String::new()
            } else {
                format!("0x{}", hex::encode(row.data))
            },
            value: row.value.0,
            gas_limit: row.gas_limit.0,
            nonce: row.nonce,
            tx_priority: row.priority,
            metadata: row.metadata,
            transaction_type: row.transaction_type.0,
            status_network: format!("{}:{}", row.status, row.network),
            tx_hash: row.tx_hash.map(|hash| hash.0).unwrap_or_default(),
            block_mined_at: row.block_mined_at,
            relayer_id: row.relayer_id,
            relayer_name: row.relayer_name,
            relayer_address: row.relayer_address.0,
            initial_max_fee_per_gas: quantity(row.initial_max_fee_per_gas),
            initial_max_priority_fee_per_gas: quantity(
                row.initial_max_priority_fee_per_gas,
            ),
            current_max_fee_per_gas: quantity(row.max_fee_per_gas),
            current_max_priority_fee_per_gas: quantity(
                row.max_priority_fee_per_gas,
            ),
            pending_tx_hashes: row
                .attempts
                .iter()
                .map(|hash| H256::from_slice(hash))
                .collect(),
            created_at: row.created_at,
            updated_at: row.updated_at,
            first_submitted_at: row.first_submitted_at,
            mined_at: row.mined_at,
            escalation_count: row.escalation_count,
            reorg: row.reorg,
            ttl: row.updated_at + 30 * 24 * 60 * 60,
        }
    }
}
