use ethers_core::abi::Token;
use ethers_core::types::{Address, TransactionRequest, U256};
use ethers_providers::{Middleware, ProviderError, RpcError};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    calldata, contract_uint, enqueue, has_outstanding, rpc, schedule, units,
};
use crate::app::App;
use crate::task_runner::TaskRunner;
use crate::transactions::{Submission, Target, TransactionType};
use crate::types::TransactionPriority;

const CALLER: &str = "@paymaster";
const METRIC_PREFIX: &str = "tx_sitter.paymaster";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub chain_id: u64,
    pub paymaster: Address,
    pub entry_point: Address,
    pub relayer_id: Uuid,
    pub tokens: Vec<FeeToken>,
    #[serde(default)]
    pub settlement_enabled: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FeeToken {
    pub symbol: String,
    pub address: Address,
    pub decimals: u8,
    pub settlement_threshold: U256,
}

impl Config {
    pub(super) fn validate(&self) -> eyre::Result<()> {
        let mut tokens = std::collections::HashSet::new();
        if self.paymaster.is_zero()
            || self.entry_point.is_zero()
            || self.tokens.is_empty()
            || self.tokens.iter().any(|token| {
                token.address.is_zero()
                    || token.symbol.is_empty()
                    || token.decimals > 77
                    || token.settlement_threshold.is_zero()
                    || !tokens.insert(token.address)
            })
        {
            eyre::bail!("Invalid PaymasterSettlement configuration");
        }
        Ok(())
    }
}

pub(super) fn start(runner: &TaskRunner<App>, config: &Config) {
    let observe = config.clone();
    let key = format!("{}:{:#x}", config.chain_id, config.paymaster);
    schedule(
        runner,
        "paymaster_observe",
        key.clone(),
        300,
        0,
        move |app, slot| {
            let config = observe.clone();
            async move { run(&app, &config, false, slot).await }
        },
    );
    if config.settlement_enabled {
        let config = config.clone();
        schedule(
            runner,
            "paymaster_settle",
            key,
            3_600,
            1_200,
            move |app, slot| {
                let config = config.clone();
                async move { run(&app, &config, true, slot).await }
            },
        );
    }
}

async fn run(
    app: &App,
    config: &Config,
    settle: bool,
    slot: i64,
) -> eyre::Result<()> {
    let provider = app
        .http_provider(config.chain_id)
        .await
        .map_err(|_| eyre::eyre!("Loading paymaster RPC failed"))?;
    let relayer = app.db.get_relayer(&config.relayer_id.to_string()).await?
        .filter(|relayer| relayer.chain_id == config.chain_id)
        .ok_or_else(|| eyre::eyre!("Paymaster settlement relayer is missing or belongs to the wrong chain"))?;
    let network = app
        .config
        .aws_compatibility
        .as_ref()
        .and_then(|aws| aws.networks.get(&config.chain_id).copied())
        .or_else(|| {
            crate::transactions::Network::from_chain_id(config.chain_id)
        })
        .ok_or_else(|| {
            eyre::eyre!("Paymaster chain has no AWS network mapping")
        })?;
    let labels = [
        ("paymaster", format!("{:#x}", config.paymaster)),
        ("network", network.as_str().to_owned()),
        ("service", "paymaster-settlement".to_owned()),
    ];
    let mode = if settle { "settle" } else { "observe" };
    let started = std::time::Instant::now();
    let paymaster_argument = [Token::Address(config.paymaster)];
    let (deposit, gas_balance) = tokio::join!(
        contract_uint(
            &provider,
            config.entry_point,
            "balanceOf(address)",
            &paymaster_argument
        ),
        rpc(
            "Reading settlement relayer balance",
            provider.get_balance(relayer.address.0, None)
        ),
    );
    if let Ok(deposit) = deposit {
        metrics::gauge!(
            format!("{METRIC_PREFIX}.entrypoint.deposit_eth"),
            &labels
        )
        .set(units(deposit, 18));
    } else {
        let mut tags = labels.to_vec();
        tags.push(("reason", "rpc".to_owned()));
        metrics::counter!(
            format!("{METRIC_PREFIX}.entrypoint.deposit_read_failed"),
            &tags
        )
        .increment(1);
        tracing::warn!(
            chain_id = config.chain_id,
            "Could not read paymaster EntryPoint deposit"
        );
    }
    if let Ok(balance) = gas_balance {
        let mut tags = labels.to_vec();
        tags.push(("relayer", config.relayer_id.to_string()));
        metrics::gauge!(
            format!("{METRIC_PREFIX}.settlement.relayer_balance_eth"),
            &tags
        )
        .set(units(balance, 18));
    } else {
        tracing::warn!(
            chain_id = config.chain_id,
            "Could not read paymaster settlement relayer balance"
        );
    }
    let mut nonce = relayer.nonce;
    for token in &config.tokens {
        let mut tags = labels.to_vec();
        tags.push(("token", token.symbol.clone()));
        let balance = match contract_uint(
            &provider,
            token.address,
            "balanceOf(address)",
            &[Token::Address(config.paymaster)],
        )
        .await
        {
            Ok(balance) => balance,
            Err(error) => {
                tracing::warn!(token = %token.symbol, %error, "Could not read paymaster fee token balance");
                tags.push(("reason", "rpc".to_owned()));
                metrics::counter!(
                    format!("{METRIC_PREFIX}.fees.balance_read_failed"),
                    &tags
                )
                .increment(1);
                continue;
            }
        };
        let settleable = balance >= token.settlement_threshold;
        metrics::gauge!(format!("{METRIC_PREFIX}.fees.balance"), &tags)
            .set(units(balance, token.decimals));
        metrics::gauge!(format!("{METRIC_PREFIX}.fees.settleable"), &tags)
            .set(f64::from(settleable));
        if !settle {
            continue;
        }
        let key = format!(
            "{}:{:#x}:{:#x}",
            config.chain_id, config.paymaster, token.address
        );
        let skip = if !settleable {
            Some("below_threshold")
        } else if has_outstanding(app, CALLER, &key).await? {
            Some("outstanding")
        } else {
            None
        };
        if let Some(reason) = skip {
            tags.push(("reason", reason.to_owned()));
            metrics::counter!(
                format!("{METRIC_PREFIX}.settlement.skipped"),
                &tags
            )
            .increment(1);
            continue;
        }
        let data = calldata(
            "settleFees(address,uint256)",
            &[Token::Address(token.address), Token::Uint(10_000.into())],
        );
        let tx = TransactionRequest::new()
            .from(relayer.address.0)
            .to(config.paymaster)
            .data(data.clone())
            .into();
        let estimate = tokio::time::timeout(
            super::RPC_TIMEOUT,
            provider.estimate_gas(&tx, None),
        )
        .await
        .map_err(|_| "timeout")
        .and_then(|result| result.map_err(|error| revert_reason(&error)));
        let estimate = match estimate {
            Ok(estimate) => estimate,
            Err(reason) => {
                tags.push(("reason", reason.to_owned()));
                metrics::counter!(
                    format!("{METRIC_PREFIX}.settlement.failed"),
                    &tags
                )
                .increment(1);
                tracing::warn!(token = %token.symbol, reason, "Paymaster settlement preflight failed");
                continue;
            }
        };
        let gas_limit = (estimate.saturating_mul(12_500.into()) / 10_000)
            .max(800_000.into());
        let submission = Submission {
            target: Target::Relayer(config.relayer_id.to_string()),
            to: config.paymaster,
            data,
            value: U256::zero(),
            gas_limit,
            priority: Some(TransactionPriority::Regular),
            transaction_type: TransactionType::Swap,
            metadata: String::new(),
        };
        match enqueue(app, CALLER, slot, &key, &submission, nonce).await {
            Ok(()) => {
                nonce += 1;
                metrics::counter!(
                    format!("{METRIC_PREFIX}.settlement.relayed"),
                    &tags
                )
                .increment(1);
                metrics::gauge!(
                    format!("{METRIC_PREFIX}.settlement.gas_limit"),
                    &tags
                )
                .set(units(gas_limit, 0));
            }
            Err(error) => {
                tags.push(("reason", "admission".to_owned()));
                metrics::counter!(
                    format!("{METRIC_PREFIX}.settlement.failed"),
                    &tags
                )
                .increment(1);
                tracing::warn!(token = %token.symbol, %error, "Paymaster settlement admission failed");
                nonce = app
                    .db
                    .get_relayer(&config.relayer_id.to_string())
                    .await?
                    .ok_or_else(|| {
                        eyre::eyre!("Settlement relayer disappeared")
                    })?
                    .nonce;
            }
        }
    }
    let mut tags = labels.to_vec();
    tags.push(("mode", mode.to_owned()));
    metrics::counter!(format!("{METRIC_PREFIX}.run.completed"), &tags)
        .increment(1);
    metrics::gauge!(format!("{METRIC_PREFIX}.run.duration_ms"), &tags)
        .set(started.elapsed().as_secs_f64() * 1_000.0);
    Ok(())
}

fn revert_reason(error: &ProviderError) -> &'static str {
    let Some(response) = error.as_error_response() else {
        return "rpc_error";
    };
    let data = response.as_revert_data().unwrap_or_default();
    let selector = data.get(..4);
    for (signature, reason) in [
        ("NothingToSwap()", "nothing_to_swap"),
        (
            "SwapBelowOracleFloor(uint256,uint256)",
            "below_oracle_floor",
        ),
        ("TokenNotSupported(address)", "token_not_supported"),
        ("InvalidConfig()", "invalid_config"),
        ("AmountTooLarge()", "amount_too_large"),
    ] {
        if selector == Some(ethers_core::utils::id(signature).as_slice()) {
            return reason;
        }
    }
    "unknown"
}
