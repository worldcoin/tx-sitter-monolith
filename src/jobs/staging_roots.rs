use ethers_core::abi::Token;
use ethers_core::types::{Address, TransactionRequest, U256};
use ethers_providers::Middleware;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{calldata, contract_uint, enqueue, has_outstanding, rpc, schedule};
use crate::app::App;
use crate::task_runner::TaskRunner;
use crate::transactions::{Submission, Target, TransactionType};

const CALLER: &str = "@staging-roots";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub source_chain_id: u64,
    pub source_contract: Address,
    pub destination_chain_id: u64,
    pub destination_contract: Address,
    pub relayer_id: Uuid,
}

impl Config {
    pub(super) fn validate(&self) -> eyre::Result<()> {
        eyre::ensure!(
            self.source_chain_id != self.destination_chain_id
                && !self.source_contract.is_zero()
                && !self.destination_contract.is_zero(),
            "Staging roots requires two chains and two contract addresses"
        );
        Ok(())
    }
}

pub(super) fn start(runner: &TaskRunner<App>, config: &Config) {
    let key = format!(
        "{}:{:#x}",
        config.destination_chain_id, config.destination_contract
    );
    let config = config.clone();
    schedule(runner, "staging_roots", key, 600, 0, move |app, slot| {
        let config = config.clone();
        async move { run(&app, &config, slot).await }
    });
}

async fn run(app: &App, config: &Config, slot: i64) -> eyre::Result<()> {
    let source = app
        .http_provider(config.source_chain_id)
        .await
        .map_err(|_| eyre::eyre!("Loading source root RPC failed"))?;
    let destination = app
        .http_provider(config.destination_chain_id)
        .await
        .map_err(|_| eyre::eyre!("Loading destination root RPC failed"))?;
    let key = format!(
        "{}:{:#x}",
        config.destination_chain_id, config.destination_contract
    );
    if has_outstanding(app, CALLER, &key).await? {
        return Ok(());
    }
    let (latest, current) = tokio::try_join!(
        contract_uint(&source, config.source_contract, "latestRoot()", &[]),
        contract_uint(
            &destination,
            config.destination_contract,
            "latestRoot()",
            &[]
        ),
    )?;
    if latest == current {
        return Ok(());
    }
    let relayer = app.db.get_relayer(&config.relayer_id.to_string()).await?
        .filter(|relayer| relayer.enabled && relayer.chain_id == config.destination_chain_id)
        .ok_or_else(|| eyre::eyre!("Staging root relayer is disabled, missing, or on the wrong chain"))?;
    let data = calldata("receiveRoot(uint256)", &[Token::Uint(latest)]);
    let tx = TransactionRequest::new()
        .from(relayer.address.0)
        .to(config.destination_contract)
        .data(data.clone())
        .into();
    let gas = rpc(
        "Preflighting receiveRoot",
        destination.estimate_gas(&tx, None),
    )
    .await?;
    let request = Submission {
        target: Target::Relayer(config.relayer_id.to_string()),
        to: config.destination_contract,
        data,
        value: U256::zero(),
        gas_limit: gas.saturating_mul(125.into()) / 100,
        priority: None,
        transaction_type: TransactionType::RootPropagation,
        metadata: String::new(),
    };
    enqueue(app, CALLER, slot, &key, &request, relayer.nonce).await?;
    metrics::counter!("tx_sitter.staging_roots.relayed").increment(1);
    Ok(())
}
