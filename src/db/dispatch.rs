use ethers_core::types::{H256, U256};

use super::wrappers::h256::H256Wrapper;
use super::wrappers::hex_u256::HexU256Wrapper;
use super::Database;

#[derive(sqlx::FromRow)]
pub(crate) struct BroadcastAttempt {
    pub hash: H256Wrapper,
    pub raw: Vec<u8>,
    pub chain_id: i64,
    pub tx_id: String,
}

pub(crate) struct SignedAttempt<'a> {
    pub tx_id: &'a str,
    pub hash: H256,
    pub raw: &'a [u8],
    pub fee: U256,
    pub tip: U256,
}

impl Database {
    /// Commits the bytes before dispatch. Racing workers can sign the same
    /// candidate, but only the winner's immutable bytes become dispatchable.
    pub(crate) async fn stage_broadcast(
        &self,
        attempt: SignedAttempt<'_>,
        expected_escalation: Option<i64>,
    ) -> eyre::Result<()> {
        let mut tx = self.pool.begin().await?;
        let eligible: Option<(String,)> = sqlx::query_as(
            r#"
            SELECT t.id FROM transactions t JOIN relayers r ON r.id = t.relayer_id
            WHERE t.id = $1 AND r.enabled
              AND NOT EXISTS (SELECT 1 FROM aws_submissions a WHERE a.tx_id = t.id AND a.dropped_at IS NOT NULL)
            FOR UPDATE OF t FOR SHARE OF r
            "#,
        )
        .bind(attempt.tx_id)
        .fetch_optional(tx.as_mut())
        .await?;
        if eligible.is_none() {
            return Ok(());
        }
        let previous: Option<(i64, bool)> = sqlx::query_as(
            "SELECT escalation_count, status = 'pending' FROM sent_transactions WHERE tx_id = $1 FOR UPDATE",
        )
        .bind(attempt.tx_id)
        .fetch_optional(tx.as_mut())
        .await?;
        match (previous, expected_escalation) {
            (None, None) => {}
            (Some((current, true)), Some(expected)) if current == expected => {}
            _ => return Ok(()),
        }
        sqlx::query("UPDATE tx_hashes SET escalated = TRUE WHERE tx_id = $1")
            .bind(attempt.tx_id)
            .execute(tx.as_mut())
            .await?;
        sqlx::query(
            r#"
            INSERT INTO tx_hashes
                (tx_id, tx_hash, max_fee_per_gas, max_priority_fee_per_gas, raw_signed_tx, next_broadcast_at)
            VALUES ($1, $2, $3, $4, $5, now())
            "#,
        )
        .bind(attempt.tx_id)
        .bind(attempt.hash.as_bytes())
        .bind(HexU256Wrapper(attempt.fee))
        .bind(HexU256Wrapper(attempt.tip))
        .bind(attempt.raw)
        .execute(tx.as_mut())
        .await?;
        sqlx::query(
            r#"
            INSERT INTO sent_transactions (tx_id, initial_max_fee_per_gas, initial_max_priority_fee_per_gas, valid_tx_hash)
            VALUES ($1, $2, $3, $4)
            ON CONFLICT (tx_id) DO UPDATE
            SET valid_tx_hash = EXCLUDED.valid_tx_hash,
                escalation_count = sent_transactions.escalation_count + 1,
                aws_escalation_requested = false,
                last_escalation = now()
            "#,
        )
        .bind(attempt.tx_id)
        .bind(HexU256Wrapper(attempt.fee))
        .bind(HexU256Wrapper(attempt.tip))
        .bind(attempt.hash.as_bytes())
        .execute(tx.as_mut())
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn claim_broadcast(
        &self,
    ) -> sqlx::Result<Option<BroadcastAttempt>> {
        sqlx::query_as(
            r#"
            WITH candidate AS (
                SELECT h.tx_hash, r.chain_id, t.id
                FROM tx_hashes h
                JOIN sent_transactions s ON s.valid_tx_hash = h.tx_hash AND s.status = 'pending'
                JOIN transactions t ON t.id = h.tx_id
                JOIN relayers r ON r.id = t.relayer_id
                WHERE h.raw_signed_tx IS NOT NULL AND h.broadcast_at IS NULL
                  AND h.next_broadcast_at <= now() AND r.enabled
                  AND NOT EXISTS (SELECT 1 FROM aws_submissions a WHERE a.tx_id = t.id AND a.dropped_at IS NOT NULL)
                  AND NOT EXISTS (
                      SELECT 1
                      FROM transactions earlier
                      JOIN sent_transactions prior ON prior.tx_id = earlier.id
                      JOIN tx_hashes ph ON ph.tx_hash = prior.valid_tx_hash
                      LEFT JOIN aws_submissions a ON a.tx_id = earlier.id
                      WHERE earlier.relayer_id = t.relayer_id AND earlier.nonce < t.nonce
                        AND prior.status = 'pending' AND ph.raw_signed_tx IS NOT NULL
                        AND ph.broadcast_at IS NULL AND a.dropped_at IS NULL
                  )
                ORDER BY h.next_broadcast_at, t.nonce
                LIMIT 1
                FOR UPDATE OF h SKIP LOCKED
            )
            UPDATE tx_hashes h SET broadcast_attempts = h.broadcast_attempts + 1,
                next_broadcast_at = now() + make_interval(
                    secs => LEAST(300, 30 * (1 << LEAST(h.broadcast_attempts, 4)))
                )
            FROM candidate
            WHERE h.tx_hash = candidate.tx_hash
            RETURNING h.tx_hash AS hash, h.raw_signed_tx AS raw, candidate.chain_id, candidate.id AS tx_id
            "#,
        )
        .fetch_optional(&self.pool)
        .await
    }

    pub(crate) async fn record_broadcast(
        &self,
        attempt: &BroadcastAttempt,
    ) -> sqlx::Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "UPDATE tx_hashes SET broadcast_at = now() WHERE tx_hash = $1",
        )
        .bind(attempt.hash.0.as_bytes())
        .execute(tx.as_mut())
        .await?;
        sqlx::query(
            r#"
            UPDATE aws_submissions a SET submitted_at = now(), updated_at = now()
            FROM sent_transactions s WHERE a.tx_id = $1 AND s.tx_id = a.tx_id
              AND s.status = 'pending' AND a.submitted_at IS NULL
            "#,
        )
        .bind(&attempt.tx_id)
        .execute(tx.as_mut())
        .await?;
        tx.commit().await
    }
}
