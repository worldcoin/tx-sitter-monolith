use ethers_core::types::BlockNumber;
use ethers_providers::Middleware;
use futures::{stream, StreamExt};
use sqlx::FromRow;

use super::{insert_noop, network_label, LockedRelayer};
use crate::app::App;
use crate::chain::rpc;
use crate::jobs::schedule;
use crate::task_runner::TaskRunner;

#[derive(FromRow)]
struct ManagedRelayer {
    id: String,
    name: String,
    chain_id: i64,
    network: String,
    group_id: Option<String>,
    queued: i64,
    oldest_seconds: f64,
    gap: bool,
}

pub(crate) fn start(runner: &TaskRunner<App>) {
    schedule(
        runner,
        "relayer_recovery",
        "managed".into(),
        120,
        0,
        |app, _| async move { run(&app).await },
    );
}

async fn run(app: &App) -> eyre::Result<()> {
    sqlx::query(
        r#"
        UPDATE tx_hashes h SET broadcast_at = NULL, next_broadcast_at = now()
        FROM sent_transactions s
        JOIN aws_submissions a ON a.tx_id = s.tx_id
        JOIN transactions t ON t.id = s.tx_id
        JOIN relayers r ON r.id = t.relayer_id
        WHERE h.tx_hash = s.valid_tx_hash AND s.status = 'pending'
          AND h.raw_signed_tx IS NOT NULL AND h.broadcast_at <= now() - interval '1 hour'
          AND a.dropped_at IS NULL AND r.enabled
          AND t.nonce = r.current_nonce
        "#,
    ).execute(&app.db.pool).await?;

    let relayers: Vec<ManagedRelayer> = sqlx::query_as(
        r#"
        SELECT r.id, r.name, r.chain_id, r.aws_network AS network, r.aws_group_id AS group_id,
               active.queued, active.oldest_seconds,
               r.enabled AND EXISTS (
                   SELECT 1 FROM generate_series(r.current_nonce, LEAST(r.current_nonce + 9, r.nonce - 1)) gap(nonce)
                   WHERE NOT EXISTS (SELECT 1 FROM transactions t WHERE t.relayer_id = r.id AND t.nonce = gap.nonce)
               ) AS gap
        FROM relayers r CROSS JOIN LATERAL (
            SELECT COUNT(*) AS queued,
                   COALESCE(extract(epoch FROM now() - MIN(a.created_at)), 0)::float8 AS oldest_seconds
            FROM transactions t JOIN aws_submissions a ON a.tx_id = t.id
            LEFT JOIN sent_transactions s ON s.tx_id = t.id
            WHERE t.relayer_id = r.id AND t.nonce >= r.current_nonce AND a.dropped_at IS NULL
              AND (s.status IS NULL OR s.status = 'pending')
        ) active
        WHERE r.aws_network IS NOT NULL
        "#,
    ).fetch_all(&app.db.pool).await?;

    let mut pending = stream::iter(relayers).map(|relayer| async move {
        let mut labels = vec![("name", relayer.name.clone()), ("network", relayer.network.clone())];
        metrics::gauge!("tx.sitter.relayer.pending.gauge", &labels).set(relayer.queued as f64);
        if let Some(group) = &relayer.group_id {
            labels.push(("relayer_group_id", group.clone()));
        }
        metrics::gauge!("tx.sitter.relayer.oldest_outstanding_transaction_age_seconds", &labels).set(relayer.oldest_seconds);
        if relayer.gap {
            let filled = repair_nonce_holes(app, &relayer).await.inspect_err(|error| {
                tracing::warn!(relayer_id = %relayer.id, chain_id = relayer.chain_id, %error, "Checking AWS relayer nonce holes failed");
            })?;
            if filled > 0 {
                metrics::counter!("tx.sitter.relayer.noop.transaction", &labels).increment(filled);
            }
        }
        Ok::<(), eyre::Report>(())
    }).buffer_unordered(4);
    let mut failed = 0;
    while let Some(result) = pending.next().await {
        failed += usize::from(result.is_err());
    }
    eyre::ensure!(
        failed == 0,
        "Nonce recovery failed for {failed} managed relayers"
    );
    Ok(())
}

async fn repair_nonce_holes(
    app: &App,
    candidate: &ManagedRelayer,
) -> eyre::Result<u64> {
    let relayer =
        app.db.get_relayer(&candidate.id).await?.ok_or_else(|| {
            eyre::eyre!("Relayer disappeared during recovery")
        })?;
    let config = app.config.aws_compatibility.as_ref().ok_or_else(|| {
        eyre::eyre!("AWS compatibility configuration is absent")
    })?;
    let network = network_label(config, relayer.chain_id)?;
    let provider = app
        .http_provider(relayer.chain_id)
        .await
        .map_err(|_| eyre::eyre!("Loading nonce recovery RPC failed"))?;
    let observed = rpc(
        "Reading pending nonce",
        provider.get_transaction_count(
            relayer.address.0,
            Some(BlockNumber::Pending.into()),
        ),
    )
    .await?;
    let observed = i64::try_from(observed)
        .map_err(|_| eyre::eyre!("Observed nonce exceeds storage range"))?;
    let mut tx = app.db.pool.begin().await?;
    let relayer: LockedRelayer = sqlx::query_as(
        "SELECT name, chain_id, address, enabled, nonce, current_nonce, aws_group_id FROM relayers WHERE id = $1 FOR UPDATE",
    ).bind(&candidate.id).fetch_one(tx.as_mut()).await?;
    if !relayer.enabled {
        return Ok(0);
    }
    let first = observed.max(relayer.current_nonce);
    let mut filled = 0;
    for nonce in first..first.saturating_add(10).min(relayer.nonce) {
        filled += u64::from(
            insert_noop(&mut tx, &candidate.id, &relayer, network, nonce)
                .await?,
        );
    }
    tx.commit().await?;
    Ok(filled)
}
