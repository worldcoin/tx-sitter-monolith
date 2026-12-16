use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use ethers_core::types::transaction::eip2718::TypedTransaction;
use ethers_core::types::transaction::eip2930::AccessList;
use ethers_core::types::{
    Address, Eip1559TransactionRequest, NameOrAddress, H256, U256,
};
use ethers_providers::Middleware;
use eyre::ContextCompat;
use futures::stream::FuturesUnordered;
use futures::StreamExt;
use itertools::Itertools;

use crate::app::App;
use crate::broadcast_utils::gas_estimation::FeesEstimate;
use crate::broadcast_utils::{
    aws_fee_cap, calculate_gas_fees_from_estimates,
    should_send_relayer_transactions, FeeCap,
};
use crate::db::{SignedAttempt, UnsentTx};

const BROADCAST_POLL_INTERVAL: Duration = Duration::from_secs(2);

pub async fn broadcast_txs(app: Arc<App>) -> eyre::Result<()> {
    loop {
        let txs = app.db.get_unsent_txs().await?;
        let txs_by_relayer = sort_txs_by_relayer(txs);

        let mut futures = FuturesUnordered::new();

        for (relayer_id, txs) in txs_by_relayer {
            futures.push(broadcast_relayer_txs(&app, relayer_id, txs));
        }

        while let Some(result) = futures.next().await {
            if let Err(err) = result {
                tracing::error!(error = ?err, "Failed broadcasting transactions");
            }
        }

        tokio::time::sleep(BROADCAST_POLL_INTERVAL).await;
    }
}

#[tracing::instrument(skip(app, txs))]
async fn broadcast_relayer_txs(
    app: &App,
    relayer_id: String,
    txs: Vec<UnsentTx>,
) -> eyre::Result<()> {
    if txs.is_empty() {
        return Ok(());
    }

    let relayer = app
        .db
        .get_relayer(&relayer_id)
        .await?
        .context("Missing relayer")?;

    if !should_send_relayer_transactions(app, &relayer).await? {
        tracing::warn!(
            relayer_id,
            relayer_address = %relayer.address,
            "Skipping relayer broadcasts"
        );

        return Ok(());
    }

    tracing::info!(
        relayer_id,
        relayer_address = %relayer.address,
        num_txs = txs.len(),
        "Broadcasting relayer transactions"
    );

    let fees = app
        .db
        .get_latest_block_fees_by_chain_id(relayer.chain_id)
        .await?
        .context("Missing block fees")?
        .fee_estimates;
    let cap = match aws_fee_cap(app, &relayer, fees.base_fee_per_gas).await? {
        FeeCap::Unrestricted => None,
        FeeCap::Limit(cap) => Some(cap),
        FeeCap::Defer => {
            metrics::counter!("tx_sitter.broadcast.fee_deferred", "chain_id" => relayer.chain_id.to_string()).increment(1);
            return Ok(());
        }
    };
    for tx in txs {
        tokio::time::timeout(
            Duration::from_secs(25),
            broadcast_relayer_tx(app, tx, &fees, cap),
        )
        .await
        .map_err(|_| eyre::eyre!("Preparing signed transaction timed out"))??;
    }

    Ok(())
}

#[tracing::instrument(
    skip(app, tx, estimates),
    fields(
        relayer_id = tx.relayer_id,
        tx_id = tx.id
    )
)]
async fn broadcast_relayer_tx(
    app: &App,
    tx: UnsentTx,
    estimates: &FeesEstimate,
    cap: Option<U256>,
) -> eyre::Result<()> {
    let middleware = app
        .signer_middleware(tx.chain_id, tx.key_id.clone())
        .await?;

    let (mut max_fee_per_gas, mut max_priority_fee_per_gas) =
        calculate_gas_fees_from_estimates(
            estimates,
            tx.priority.to_percentile_index(),
            estimates.base_fee_per_gas,
        );
    if let Some(cap) = cap {
        max_priority_fee_per_gas =
            max_priority_fee_per_gas.max(100_000.into()).min(cap);
        max_fee_per_gas = estimates
            .base_fee_per_gas
            .saturating_mul(2.into())
            .saturating_add(max_priority_fee_per_gas)
            .min(cap);
    }

    let mut typed_transaction =
        TypedTransaction::Eip1559(Eip1559TransactionRequest {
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
        });

    // Fill and simulate the transaction
    middleware
        .fill_transaction(&mut typed_transaction, None)
        .await?;

    // Get the raw signed tx and derive the tx hash
    let raw_signed_tx = middleware
        .signer()
        .raw_signed_tx(&typed_transaction)
        .await?;
    let tx_hash = H256::from(ethers_core::utils::keccak256(&raw_signed_tx));

    app.db
        .stage_broadcast(
            SignedAttempt {
                tx_id: &tx.id,
                hash: tx_hash,
                raw: &raw_signed_tx,
                fee: max_fee_per_gas,
                tip: max_priority_fee_per_gas,
            },
            None,
        )
        .await?;

    Ok(())
}

fn sort_txs_by_relayer(
    mut txs: Vec<UnsentTx>,
) -> HashMap<String, Vec<UnsentTx>> {
    txs.sort_unstable_by_key(|tx| tx.relayer_id.clone());
    let txs_by_relayer = txs.into_iter().group_by(|tx| tx.relayer_id.clone());

    txs_by_relayer
        .into_iter()
        .map(|(relayer_id, txs)| {
            let mut txs = txs.collect_vec();

            txs.sort_unstable_by_key(|tx| tx.nonce);

            (relayer_id, txs)
        })
        .collect()
}
