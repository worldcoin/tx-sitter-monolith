use std::collections::HashSet;

use ethers_core::abi::Token;
use ethers_core::types::{BlockNumber, Eip1559TransactionRequest, U256};
use ethers_providers::Middleware;
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use uuid::Uuid;

use super::{contract_uint, enqueue, rpc, schedule};
use crate::app::App;
use crate::chain::GAS_ORACLE;
use crate::db::wrappers::{address::AddressWrapper, hex_u256::HexU256Wrapper};
use crate::task_runner::TaskRunner;
use crate::transactions::{Submission, Target, TransactionType};
use crate::types::TransactionPriority;

const CALLER: &str = "@relayer-funding";
const TRANSFER_GAS: u64 = 50_000;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub chain_id: u64,
    pub source_relayer_id: Uuid,
}

pub(super) fn validate(configs: &[Config]) -> eyre::Result<()> {
    let mut chains = HashSet::new();
    let mut sources = HashSet::new();
    for config in configs {
        if !matches!(config.chain_id, 10 | 480 | 11155420 | 4801)
            || !chains.insert(config.chain_id)
            || !sources.insert(config.source_relayer_id)
        {
            eyre::bail!("Automatic funding requires a distinct OP Stack chain and source per job");
        }
    }
    Ok(())
}

pub(super) fn start(runner: &TaskRunner<App>, config: &Config) {
    let key = config.chain_id.to_string();
    let config = config.clone();
    schedule(
        runner,
        "automatic_relayer_funding",
        key,
        3_600,
        0,
        move |app, slot| {
            let config = config.clone();
            async move { run(&app, &config, slot).await }
        },
    );
}

#[derive(FromRow)]
struct Pending {
    address: AddressWrapper,
    value: HexU256Wrapper,
    data: Vec<u8>,
    gas_limit: HexU256Wrapper,
    nonce: i64,
    fee: Option<HexU256Wrapper>,
    tip: Option<HexU256Wrapper>,
}

async fn run(app: &App, config: &Config, slot: i64) -> eyre::Result<()> {
    let source_id = config.source_relayer_id.to_string();
    let source = app
        .db
        .get_relayer(&source_id)
        .await?
        .filter(|relayer| {
            relayer.enabled && relayer.chain_id == config.chain_id
        })
        .ok_or_else(|| {
            eyre::eyre!(
                "Funding source is disabled, missing, or on the wrong chain"
            )
        })?;
    let cap: Option<HexU256Wrapper> = sqlx::query_scalar(
        "SELECT aws_max_l2_gas_price FROM relayers WHERE id = $1",
    )
    .bind(&source_id)
    .fetch_one(&app.db.pool)
    .await?;
    let cap = cap
        .map(|cap| cap.0)
        .filter(|cap| !cap.is_zero())
        .ok_or_else(|| {
            eyre::eyre!("Funding source requires a positive L2 gas price cap")
        })?;
    let provider = app
        .http_provider(config.chain_id)
        .await
        .map_err(|_| eyre::eyre!("Loading funding RPC failed"))?;
    let block = rpc(
        "Reading funding snapshot block",
        provider.get_block_number(),
    )
    .await?;
    let (balance, confirmed_nonce, pending_nonce) = tokio::try_join!(
        rpc(
            "Reading funding source balance",
            provider.get_balance(source.address.0, Some(block.into()))
        ),
        rpc(
            "Reading funding source nonce",
            provider
                .get_transaction_count(source.address.0, Some(block.into()))
        ),
        rpc(
            "Reading funding source pending nonce",
            provider.get_transaction_count(
                source.address.0,
                Some(BlockNumber::Pending.into())
            )
        ),
    )?;
    eyre::ensure!(
        confirmed_nonce.max(pending_nonce) <= U256::from(source.nonce),
        "Funding source has on-chain activity outside its allocated nonce range"
    );
    let confirmed_nonce = i64::try_from(confirmed_nonce)
        .map_err(|_| eyre::eyre!("Funding nonce exceeds database range"))?;
    let pending: Vec<Pending> = sqlx::query_as(
        r#"
        SELECT t.tx_to AS address, t.value, t.data, t.gas_limit, t.nonce,
               h.max_fee_per_gas AS fee, h.max_priority_fee_per_gas AS tip
        FROM transactions t
        LEFT JOIN sent_transactions s ON s.tx_id = t.id
        LEFT JOIN tx_hashes h ON h.tx_hash = s.valid_tx_hash
        WHERE t.relayer_id = $1 AND t.nonce >= $2
        ORDER BY t.nonce LIMIT 101
        "#,
    )
    .bind(&source_id)
    .bind(confirmed_nonce)
    .fetch_all(&app.db.pool)
    .await?;
    eyre::ensure!(
        pending.len() <= 100,
        "Too many outstanding funding source reservations"
    );
    let mut reserved = U256::zero();
    let mut recipients = HashSet::new();
    for tx in pending {
        let fee = tx.fee.map_or(cap, |fee| fee.0);
        let tip = tx.tip.map_or(cap, |tip| tip.0);
        let request = Eip1559TransactionRequest::new()
            .chain_id(config.chain_id)
            .to(tx.address.0)
            .value(tx.value.0)
            .data(tx.data)
            .gas(tx.gas_limit.0)
            .nonce(tx.nonce as u64)
            .max_fee_per_gas(fee)
            .max_priority_fee_per_gas(tip);
        let l1_fee = estimate_l1_fee(&provider, &request).await?;
        reserved = reserved.saturating_add(total_cost(
            tx.value.0,
            tx.gas_limit.0,
            cap.max(fee),
            l1_fee,
        ));
        recipients.insert(tx.address.0);
    }

    let targets: Vec<(String, AddressWrapper, HexU256Wrapper)> = sqlx::query_as(
        r#"
        SELECT id, address, aws_funding_amount
        FROM relayers
        WHERE chain_id = $1 AND id <> $2 AND enabled AND aws_funding_amount IS NOT NULL
          AND aws_funding_amount <> decode(repeat('00', 32), 'hex')
        ORDER BY id
        "#,
    ).bind(config.chain_id as i64).bind(&source_id).fetch_all(&app.db.pool).await?;
    let mut nonce = source.nonce;
    for (id, AddressWrapper(address), HexU256Wrapper(amount)) in targets {
        if address == source.address.0 || recipients.contains(&address) {
            continue;
        }
        let current = match rpc(
            "Reading funding recipient balance",
            provider.get_balance(address, None),
        )
        .await
        {
            Ok(balance) => balance,
            Err(error) => {
                tracing::warn!(chain_id = config.chain_id, relayer = %id, %error, "Skipping automatic funding recipient");
                continue;
            }
        };
        if current >= amount {
            continue;
        }
        let request = Eip1559TransactionRequest::new()
            .chain_id(config.chain_id)
            .to(address)
            .value(amount)
            .gas(TRANSFER_GAS)
            .nonce(nonce)
            .max_fee_per_gas(cap)
            .max_priority_fee_per_gas(cap);
        let l1_fee = match estimate_l1_fee(&provider, &request).await {
            Ok(fee) => fee,
            Err(error) => {
                tracing::warn!(chain_id = config.chain_id, relayer = %id, %error, "Skipping unpriced funding recipient");
                continue;
            }
        };
        let cost = total_cost(amount, TRANSFER_GAS.into(), cap, l1_fee);
        if balance.saturating_sub(reserved) < cost {
            tracing::warn!(chain_id = config.chain_id, relayer = %id, "Funding source cannot reserve value and fees");
            metrics::counter!("tx_sitter.automatic_funding.insufficient_balance", "chain_id" => config.chain_id.to_string()).increment(1);
            continue;
        }
        let key = format!("{}:{address:#x}", config.chain_id);
        let submission = Submission {
            target: Target::Relayer(source_id.clone()),
            to: address,
            data: Vec::new(),
            value: amount,
            gas_limit: TRANSFER_GAS.into(),
            priority: Some(TransactionPriority::Fastest),
            transaction_type: TransactionType::AutomaticRelayerFunding,
            metadata: String::new(),
        };
        enqueue(app, CALLER, slot, &key, &submission, nonce).await?;
        metrics::counter!("tx_sitter.automatic_funding.relayed", "chain_id" => config.chain_id.to_string()).increment(1);
        nonce += 1;
        reserved = reserved.saturating_add(cost);
        recipients.insert(address);
    }
    Ok(())
}

async fn estimate_l1_fee(
    provider: &ethers_providers::Provider<ethers_providers::Http>,
    request: &Eip1559TransactionRequest,
) -> eyre::Result<U256> {
    let tx: ethers_core::types::transaction::eip2718::TypedTransaction =
        request.clone().into();
    contract_uint(
        provider,
        GAS_ORACLE,
        "getL1Fee(bytes)",
        &[Token::Bytes(tx.rlp().to_vec())],
    )
    .await
}

fn total_cost(
    value: U256,
    gas_limit: U256,
    gas_price: U256,
    l1_fee: U256,
) -> U256 {
    value
        .saturating_add(gas_limit.saturating_mul(gas_price))
        .saturating_add(l1_fee)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reservation_covers_both_gas_components_and_saturates() {
        assert_eq!(
            total_cost(200.into(), 50.into(), 3.into(), 40.into()),
            390.into()
        );
        assert_eq!(
            total_cost(1.into(), U256::MAX, 2.into(), 1.into()),
            U256::MAX
        );
    }
}
