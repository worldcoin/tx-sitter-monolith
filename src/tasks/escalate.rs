use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use ethers_core::types::transaction::eip2718::TypedTransaction;
use ethers_core::types::transaction::eip2930::AccessList;
use ethers_core::types::{
    Address, Eip1559TransactionRequest, NameOrAddress, H256, U256,
};
use eyre::ContextCompat;
use futures::stream::FuturesUnordered;
use futures::StreamExt;

use crate::app::App;
use crate::broadcast_utils::{
    aws_fee_cap, should_send_relayer_transactions, FeeCap,
};
use crate::db::{SignedAttempt, TxForEscalation};

pub async fn escalate_txs_task(app: Arc<App>) -> eyre::Result<()> {
    loop {
        escalate_txs(&app).await?;

        tokio::time::sleep(app.config.service.escalation_interval).await;
    }
}

#[tracing::instrument(skip(app))]
async fn escalate_txs(app: &App) -> eyre::Result<()> {
    tracing::info!("Escalating transactions");

    let txs_for_escalation = app
        .db
        .get_txs_for_escalation(
            app.config.service.escalation_interval,
            app.config.service.max_escalations,
        )
        .await?;

    tracing::info!("Got {} transactions to escalate", txs_for_escalation.len());

    let txs_for_escalation = split_txs_per_relayer(txs_for_escalation);

    let mut futures = FuturesUnordered::new();

    for (relayer_id, txs) in txs_for_escalation {
        futures.push(escalate_relayer_txs(app, relayer_id, txs));
    }

    while let Some(result) = futures.next().await {
        if let Err(err) = result {
            tracing::error!(error = ?err, "Failed escalating txs");
        }
    }

    Ok(())
}

#[tracing::instrument(skip(app, txs))]
async fn escalate_relayer_txs(
    app: &App,
    relayer_id: String,
    txs: Vec<TxForEscalation>,
) -> eyre::Result<()> {
    let relayer = app
        .db
        .get_relayer(&relayer_id)
        .await?
        .context("Missing relayer")?;

    if txs.is_empty() {
        tracing::info!("No transactions to escalate");
    }

    if !should_send_relayer_transactions(app, &relayer).await? {
        return Ok(());
    }
    let base_fee = app
        .db
        .get_latest_block_fees_by_chain_id(relayer.chain_id)
        .await?
        .context("Missing block fees")?
        .fee_estimates
        .base_fee_per_gas;
    let cap = match aws_fee_cap(app, &relayer, base_fee).await? {
        FeeCap::Unrestricted => None,
        FeeCap::Limit(cap) => Some(cap),
        FeeCap::Defer => return Ok(()),
    };
    for tx in txs {
        tokio::time::timeout(
            Duration::from_secs(25),
            escalate_relayer_tx(app, tx, base_fee, cap),
        )
        .await
        .map_err(|_| {
            eyre::eyre!("Signing replacement transaction timed out")
        })??;
    }

    Ok(())
}

#[tracing::instrument(
    skip(app, tx),
    fields(
        relayer_id = tx.relayer_id,
        tx_id = tx.id
    )
)]
async fn escalate_relayer_tx(
    app: &App,
    tx: TxForEscalation,
    base_fee: U256,
    cap: Option<U256>,
) -> eyre::Result<()> {
    let escalation = tx.escalation_count + 1;
    let (max_fee_per_gas, max_priority_fee_per_gas) = if let Some(cap) = cap {
        let tip = increased(
            tx.current_max_priority_fee_per_gas.0,
            100 + 10 * escalation,
        );
        let fee = increased(tx.current_max_fee_per_gas.0, 120)
            .max(base_fee.saturating_add(tip));
        if fee > cap {
            metrics::counter!("tx_sitter.broadcast.fee_deferred", "chain_id" => tx.chain_id.to_string()).increment(1);
            return Ok(());
        }
        (fee, tip)
    } else {
        let tip = tx
            .initial_max_priority_fee_per_gas
            .0
            .saturating_mul(U256::from(100 + 20 * (1 + escalation)))
            / 100;
        (base_fee.saturating_add(tip), tip)
    };
    let middleware = app.signer_middleware(tx.chain_id, tx.key_id).await?;

    let eip1559_tx = Eip1559TransactionRequest {
        from: None,
        to: Some(NameOrAddress::from(Address::from(tx.tx_to.0))),
        gas: Some(tx.gas_limit.0),
        value: Some(tx.value.0),
        data: Some(tx.data.into()),
        nonce: Some(tx.nonce.into()),
        access_list: AccessList::default(),
        max_priority_fee_per_gas: Some(max_priority_fee_per_gas),
        max_fee_per_gas: Some(max_fee_per_gas),
        chain_id: Some(tx.chain_id.into()),
    };

    let raw = middleware
        .signer()
        .raw_signed_tx(&TypedTransaction::Eip1559(eip1559_tx))
        .await?;
    let tx_hash = H256::from(ethers_core::utils::keccak256(&raw));
    app.db
        .stage_broadcast(
            SignedAttempt {
                tx_id: &tx.id,
                hash: tx_hash,
                raw: &raw,
                fee: max_fee_per_gas,
                tip: max_priority_fee_per_gas,
            },
            Some(tx.escalation_count as i64),
        )
        .await?;

    Ok(())
}

fn increased(previous: U256, percentage: usize) -> U256 {
    (previous.saturating_mul(percentage.into()) / 100)
        .max(previous.saturating_add(1.into()))
}

fn split_txs_per_relayer(
    txs: Vec<TxForEscalation>,
) -> HashMap<String, Vec<TxForEscalation>> {
    let mut txs_per_relayer = HashMap::new();

    for tx in txs {
        let relayer_id = tx.relayer_id.clone();

        let txs_for_relayer =
            txs_per_relayer.entry(relayer_id).or_insert_with(Vec::new);

        txs_for_relayer.push(tx);
    }

    for txs in txs_per_relayer.values_mut() {
        txs.sort_by_key(|tx| tx.escalation_count);
    }

    txs_per_relayer
}
