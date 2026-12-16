use ethers_core::types::U256;
use eyre::ContextCompat;

use self::gas_estimation::FeesEstimate;
use crate::app::App;
use crate::chain::{contract_uint, GAS_ORACLE};
use crate::db::data::RelayerInfo;
use crate::db::wrappers::hex_u256::HexU256Wrapper;

pub(crate) enum FeeCap {
    Unrestricted,
    Limit(U256),
    Defer,
}

pub(crate) async fn aws_fee_cap(
    app: &App,
    relayer: &RelayerInfo,
    base_fee: U256,
) -> eyre::Result<FeeCap> {
    if app.config.aws_compatibility.is_none() {
        return Ok(FeeCap::Unrestricted);
    }
    let caps: (Option<HexU256Wrapper>, Option<HexU256Wrapper>) = sqlx::query_as(
        "SELECT aws_max_l1_gas_price, aws_max_l2_gas_price FROM relayers WHERE id = $1",
    ).bind(&relayer.id).fetch_one(&app.db.pool).await?;
    let (Some(HexU256Wrapper(l1_cap)), Some(HexU256Wrapper(l2_cap))) = caps
    else {
        return Ok(FeeCap::Unrestricted);
    };
    let is_op_stack = matches!(relayer.chain_id, 10 | 480 | 11155420 | 4801);
    let cap = if is_op_stack { l2_cap } else { l1_cap };
    if base_fee >= cap {
        return Ok(FeeCap::Defer);
    }
    if is_op_stack {
        let provider = app
            .http_provider(relayer.chain_id)
            .await
            .map_err(|_| eyre::eyre!("Loading the L1 fee oracle RPC failed"))?;
        let (l1_fee, blob_fee) = tokio::try_join!(
            contract_uint(&provider, GAS_ORACLE, "l1BaseFee()", &[]),
            contract_uint(&provider, GAS_ORACLE, "blobBaseFee()", &[]),
        )?;
        if l1_fee > l1_cap || blob_fee > U256::from(400_000_000_000_u64) {
            return Ok(FeeCap::Defer);
        }
    }
    Ok(FeeCap::Limit(cap))
}

pub mod gas_estimation;

/// Returns a tuple of max and max priority fee per gas
pub fn calculate_gas_fees_from_estimates(
    estimates: &FeesEstimate,
    tx_priority_index: usize,
    max_base_fee_per_gas: U256,
) -> (U256, U256) {
    let max_priority_fee_per_gas = estimates.percentile_fees[tx_priority_index];

    let max_fee_per_gas = max_base_fee_per_gas + max_priority_fee_per_gas;

    (max_fee_per_gas, max_priority_fee_per_gas)
}

pub async fn should_send_relayer_transactions(
    app: &App,
    relayer: &RelayerInfo,
) -> eyre::Result<bool> {
    if !relayer.enabled {
        tracing::warn!(
            relayer_id = relayer.id,
            relayer_address = %relayer.address,
            chain_id = relayer.chain_id,
            "Relayer is disabled, skipping transactions broadcast"
        );

        return Ok(false);
    }

    for gas_limit in &relayer.gas_price_limits {
        let chain_fees = app
            .db
            .get_latest_block_fees_by_chain_id(relayer.chain_id)
            .await?
            .context("Missing block")?;

        if chain_fees.gas_price > gas_limit.value.0 {
            tracing::warn!(
                relayer_id = relayer.id,
                relayer_address = %relayer.address,
                chain_id = relayer.chain_id,
                gas_price = ?chain_fees.gas_price,
                gas_limit = ?gas_limit.value.0,
                "Gas price is too high for relayer"
            );

            return Ok(false);
        }
    }

    Ok(true)
}
