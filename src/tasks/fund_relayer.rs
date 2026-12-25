use std::sync::Arc;
use std::time::Duration;

use ethers_core::types::{
    BlockId, BlockNumber, Eip1559TransactionRequest, U256,
};
use ethers_providers::Middleware;
use eyre::{Context, ContextCompat};
use tokio::time::{self, MissedTickBehavior};
use uuid::Uuid;

use crate::app::App;
use crate::broadcast_utils::should_send_relayer_transactions;
use crate::config::RelayerFundingConfig;
use crate::db::CreateResult;
use crate::types::TransactionPriority;

const INTERVAL: Duration = Duration::from_secs(5 * 60);
const CHECK_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) async fn run(
    app: Arc<App>,
    config: RelayerFundingConfig,
) -> eyre::Result<()> {
    let mut timer = time::interval(INTERVAL);
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        timer.tick().await;
        let result = time::timeout(CHECK_TIMEOUT, check(&app, &config)).await;
        let error = match result {
            Ok(Ok(())) => continue,
            Ok(Err(error)) => error,
            Err(error) => eyre::Error::new(error)
                .wrap_err("Relayer funding check timed out"),
        };
        metrics::counter!("relayer_funding.failed").increment(1);
        tracing::warn!(
            chain_id = config.chain_id,
            recipient_relayer_id = %config.recipient_relayer_id,
            %error,
            "Relayer funding check failed"
        );
    }
}

async fn check(app: &App, config: &RelayerFundingConfig) -> eyre::Result<()> {
    let recipient = app
        .db
        .get_relayer(&config.recipient_relayer_id.to_string())
        .await
        .wrap_err("Reading funding recipient")?
        .filter(|relayer| relayer.chain_id == config.chain_id)
        .wrap_err("Funding recipient is missing or on the wrong chain")?;
    if !recipient.enabled {
        return Ok(());
    }

    let provider = app
        .http_provider(config.chain_id)
        .await
        .wrap_err("Loading Ethereum funding RPC")?;
    let block = provider
        .get_block_number()
        .await
        .wrap_err("Reading funding snapshot block")?;
    let block = Some(BlockId::from(block));
    let recipient_balance = provider
        .get_balance(recipient.address.0, block)
        .await
        .wrap_err("Reading funding recipient balance")?;
    if recipient_balance >= config.minimum_balance_wei.0 {
        return Ok(());
    }

    let source_id = config.source_relayer_id.to_string();
    let source = app
        .db
        .get_relayer(&source_id)
        .await
        .wrap_err("Reading funding source")?
        .filter(|relayer| {
            relayer.enabled && relayer.chain_id == config.chain_id
        })
        .wrap_err(
            "Funding source is disabled, missing, or on the wrong chain",
        )?;
    eyre::ensure!(
        source.max_inflight_txs > 0,
        "Funding source has no in-flight transaction capacity"
    );
    eyre::ensure!(
        source.address != recipient.address,
        "Funding source and recipient share an address"
    );

    let chain_id = provider
        .get_chainid()
        .await
        .wrap_err("Checking Ethereum funding RPC chain")?;
    eyre::ensure!(
        chain_id == config.chain_id.into(),
        "Ethereum funding RPC returned the wrong chain ID"
    );
    let confirmed_nonce = provider
        .get_transaction_count(source.address.0, block)
        .await
        .wrap_err("Reading confirmed funding source nonce")?;
    let pending_nonce = provider
        .get_transaction_count(
            source.address.0,
            Some(BlockNumber::Pending.into()),
        )
        .await
        .wrap_err("Reading pending funding source nonce")?;
    let next_nonce = U256::from(source.nonce);
    eyre::ensure!(
        confirmed_nonce.max(pending_nonce) <= next_nonce,
        "Funding source has transactions outside Tx Sitter's allocated nonce range"
    );
    if confirmed_nonce != next_nonce {
        // Wait until all source transactions are reflected in the balance snapshot.
        return Ok(());
    }

    let code = provider
        .get_code(recipient.address.0, block)
        .await
        .wrap_err("Checking funding recipient account code")?;
    eyre::ensure!(
        code.is_empty(),
        "Funding recipient must be an account without code"
    );
    let source_balance = provider
        .get_balance(source.address.0, block)
        .await
        .wrap_err("Reading funding source balance")?;
    let value = config.target_balance_wei.0 - recipient_balance;
    eyre::ensure!(
        source_balance >= value,
        "Funding source cannot cover the top-up"
    );

    let fees = app
        .db
        .get_latest_block_fees_by_chain_id(config.chain_id)
        .await
        .wrap_err("Reading Ethereum fee estimates for funding")?
        .wrap_err("Ethereum fee estimates are unavailable for funding")?;
    let priority_fee = fees
        .fee_estimates
        .percentile_fees
        .get(TransactionPriority::Fastest.to_percentile_index())
        .wrap_err(
            "Ethereum fee estimates are missing the fastest priority fee",
        )?;
    let gas_price_reserve = fees
        .fee_estimates
        .base_fee_per_gas
        .saturating_mul(2.into())
        .saturating_add(*priority_fee);
    let transfer = Eip1559TransactionRequest::new()
        .from(source.address.0)
        .to(recipient.address.0)
        .value(value)
        .into();
    let gas_limit = provider
        .estimate_gas(&transfer, block)
        .await
        .wrap_err("Estimating gas for the Ethereum relayer top-up")?;
    eyre::ensure!(
        source_balance - value >= gas_limit.saturating_mul(gas_price_reserve),
        "Funding source cannot cover the top-up and gas reserve"
    );
    if !should_send_relayer_transactions(app, &source)
        .await
        .wrap_err("Checking the funding source's gas price limits")?
    {
        return Ok(());
    }

    let tx_id = format!("relayer-funding:{}", Uuid::new_v4());
    // The nonce check in the insert also fences overlapping funding checks and API submissions.
    let result = app
        .db
        .create_funding_transaction(
            &tx_id,
            recipient.address.0,
            value,
            gas_limit,
            &source_id,
            source.nonce,
        )
        .await
        .wrap_err("Queuing Ethereum relayer top-up")?;
    if matches!(result, CreateResult::SUCCESS) {
        metrics::counter!("relayer_funding.queued").increment(1);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use ethers_core::utils::{parse_ether, Anvil};

    use super::*;
    use crate::broadcast_utils::gas_estimation::FeesEstimate;
    use crate::config::Config;
    use crate::service::Service;

    #[tokio::test]
    async fn sepolia_funding_reserves_gas_and_queues_one_top_up(
    ) -> eyre::Result<()> {
        let source_id = Uuid::new_v4().to_string();
        let recipient_id = Uuid::new_v4().to_string();
        let anvil = Anvil::new()
            .chain_id(11_155_111u64)
            .args(["--hardfork", "amsterdam"])
            .spawn();
        let postgres = postgres_docker_utils::setup().await?;
        let config: Config = toml::from_str(&format!(
            r#"
            [service]
            escalation_interval = "1m"

            [service.relayer_funding]
            chain_id = 11155111
            source_relayer_id = "{source_id}"
            recipient_relayer_id = "{recipient_id}"
            minimum_balance_wei = "1000000000000000000"
            target_balance_wei = "5000000000000000000"

            [server]
            host = "127.0.0.1:0"

            [database]
            kind = "connection_string"
            connection_string = "postgres://postgres:postgres@{}/database"

            [keys]
            kind = "local"
            "#,
            postgres.address(),
        ))?;
        let funding = config.service.relayer_funding.clone().unwrap();
        let app = App::new(config.clone()).await?;
        app.db
            .upsert_network(
                funding.chain_id,
                "Sepolia",
                &anvil.endpoint(),
                &anvil.ws_endpoint(),
            )
            .await?;
        let source = anvil.addresses()[0];
        let recipient = anvil.addresses()[1];
        for (index, id, address) in
            [(0, &source_id, source), (1, &recipient_id, recipient)]
        {
            let key_id = hex::encode(anvil.keys()[index].to_bytes());
            app.db
                .create_relayer(id, id, funding.chain_id, &key_id, address)
                .await?;
        }
        app.db
            .save_block(0, funding.chain_id, chrono::Utc::now(), &[])
            .await?;
        let base_fee_per_gas = 1_000_000_000u64;
        let priority_fee_per_gas = 1u64;
        app.db
            .save_block_fees(
                0,
                funding.chain_id,
                &FeesEstimate {
                    base_fee_per_gas: base_fee_per_gas.into(),
                    percentile_fees: vec![priority_fee_per_gas.into(); 5],
                },
                (base_fee_per_gas + priority_fee_per_gas).into(),
            )
            .await?;

        let provider = app.http_provider(funding.chain_id).await?;
        let target = funding.target_balance_wei.0;
        provider
            .request::<_, ()>("anvil_setBalance", (recipient, U256::zero()))
            .await?;
        let legacy_gas_reserve =
            U256::from(21_000 * (2 * base_fee_per_gas + priority_fee_per_gas));
        provider
            .request::<_, ()>(
                "anvil_setBalance",
                (source, target + legacy_gas_reserve),
            )
            .await?;
        let error = check(&app, &funding).await.unwrap_err();
        assert!(error.to_string().contains("gas reserve"));
        assert!(app.db.get_unsent_txs().await?.is_empty());

        provider
            .request::<_, ()>("anvil_setBalance", (source, parse_ether(10)?))
            .await?;
        tokio::try_join!(check(&app, &funding), check(&app, &funding))?;
        let txs = app.db.get_unsent_txs().await?;
        assert_eq!(txs.len(), 1);
        assert_eq!(txs[0].tx_to.0, recipient);
        assert_eq!(txs[0].value.0, target);
        assert!(txs[0].gas_limit.0 > 21_000.into());

        let _service = Service::new(config).await?;
        time::timeout(Duration::from_secs(20), async {
            while provider.get_balance(recipient, None).await? != target {
                time::sleep(Duration::from_millis(100)).await;
            }
            Ok::<_, eyre::Report>(())
        })
        .await??;

        check(&app, &funding).await?;
        assert_eq!(app.db.get_relayer(&source_id).await?.unwrap().nonce, 1);
        Ok(())
    }
}
