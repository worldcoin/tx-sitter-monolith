use std::time::Duration;

use ethers_core::types::{Address, BlockNumber, U256};
use ethers_providers::Middleware;
use ethers_signers::Signer;
use eyre::Context;
use serde::{Deserialize, Serialize};
use sqlx::types::Json;
use uuid::Uuid;

use super::{group, network_label};
use crate::app::App;
use crate::config::AwsCompatibilityConfig;
use crate::db::wrappers::hex_u256::HexU256Wrapper;
use crate::transactions::{Network, TransactionType};
use crate::types::TransactionPriority;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AdoptRelayer {
    pub id: Uuid,
    pub name: String,
    pub chain_id: u64,
    pub kms_key_id: String,
    pub address: Address,
    pub group_id: Option<String>,
    #[serde(default)]
    pub priority: TransactionPriority,
    #[serde(default)]
    pub transaction_type: TransactionType,
    pub max_l1_gas_price: U256,
    pub max_l2_gas_price: U256,
    #[serde(default)]
    pub funding_amount: U256,
}

impl AdoptRelayer {
    pub(crate) fn validate(&self) -> eyre::Result<()> {
        eyre::ensure!(!self.name.trim().is_empty() && self.name.chars().count() <= 255
            && !self.name.contains('\0') && !self.address.is_zero()
            && !self.kms_key_id.trim().is_empty() && !self.kms_key_id.starts_with("alias/")
            && !self.kms_key_id.contains(":alias/"),
            "Relayer adoption requires a name, signer address and immutable KMS key ID or ARN");
        Ok(())
    }
}

pub(crate) async fn adopt(
    app: &App,
    config: &AwsCompatibilityConfig,
) -> eyre::Result<()> {
    if config.adopt_relayers.is_empty() {
        return Ok(());
    }
    eyre::ensure!(
        !app.config.keys.is_local(),
        "Relayer adoption requires KMS keys"
    );
    for spec in &config.adopt_relayers {
        tokio::time::timeout(
            Duration::from_secs(30),
            adopt_one(app, config, spec),
        )
        .await
        .wrap_err_with(|| {
            format!("Relayer adoption timed out for {}", spec.id)
        })?
        .wrap_err_with(|| format!("Relayer adoption failed for {}", spec.id))?;
    }
    Ok(())
}

async fn adopt_one(
    app: &App,
    config: &AwsCompatibilityConfig,
    spec: &AdoptRelayer,
) -> eyre::Result<()> {
    let id = spec.id.to_string();
    let chain_id = i64::try_from(spec.chain_id)?;
    let network = network_label(config, spec.chain_id)?;
    let group = group(network, spec.group_id.as_deref().unwrap_or("__NONE"))?;
    if existing_adoption(app, spec, &id, chain_id, network).await? {
        return Ok(());
    }
    let signer = app
        .keys_source
        .load_signer(spec.kms_key_id.clone())
        .await
        .map_err(|_| eyre::eyre!("Loading the adoption KMS signer failed"))?;
    eyre::ensure!(
        signer.address() == spec.address,
        "The adoption key does not match the signer address"
    );
    let provider = app
        .http_provider(spec.chain_id)
        .await
        .map_err(|_| eyre::eyre!("Loading adoption chain RPC failed"))?;
    let reported_chain = provider
        .get_chainid()
        .await
        .map_err(|_| eyre::eyre!("Reading adoption RPC chain ID failed"))?;
    eyre::ensure!(
        reported_chain == U256::from(spec.chain_id),
        "Adoption RPC chain ID is incorrect"
    );
    let (latest, pending) = tokio::try_join!(
        provider.get_transaction_count(
            spec.address,
            Some(BlockNumber::Latest.into())
        ),
        provider.get_transaction_count(
            spec.address,
            Some(BlockNumber::Pending.into())
        ),
    )
    .map_err(|_| eyre::eyre!("Reading signer nonce for adoption failed"))?;
    eyre::ensure!(
        latest == pending,
        "Pending transactions must clear before signer adoption"
    );
    let nonce = i64::try_from(latest)
        .map_err(|_| eyre::eyre!("Signer nonce exceeds the supported range"))?;

    let mut tx = app.db.pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(94217)")
        .execute(tx.as_mut())
        .await?;
    let inserted = sqlx::query(
        r#"
        INSERT INTO relayers (id, name, chain_id, key_id, address, nonce, current_nonce, enabled,
            aws_network, aws_key_reference, aws_group_id, aws_default_priority,
            aws_transaction_type, aws_max_l1_gas_price, aws_max_l2_gas_price, aws_funding_amount)
        SELECT $1, $2, $3, $4, $5, $6, $6, FALSE, $7, $4, $8, $9, $10, $11, $12, $13
        WHERE NOT EXISTS (SELECT 1 FROM relayers WHERE name = $2 OR (chain_id = $3 AND address = $5))
        ON CONFLICT (id) DO NOTHING
        "#,
    ).bind(&id).bind(&spec.name).bind(chain_id).bind(&spec.kms_key_id).bind(spec.address.as_bytes())
        .bind(nonce).bind(network.as_str()).bind(group).bind(spec.priority).bind(Json(spec.transaction_type))
        .bind(HexU256Wrapper(spec.max_l1_gas_price)).bind(HexU256Wrapper(spec.max_l2_gas_price))
        .bind(HexU256Wrapper(spec.funding_amount)).execute(tx.as_mut()).await?;
    tx.commit().await?;
    if inserted.rows_affected() == 0 {
        eyre::ensure!(
            existing_adoption(app, spec, &id, chain_id, network).await?,
            "Relayer name or signer is already in use"
        );
    } else {
        tracing::info!(relayer_id = %id, chain_id, "Adopted disabled AWS relayer");
    }
    Ok(())
}

async fn existing_adoption(
    app: &App,
    spec: &AdoptRelayer,
    id: &str,
    chain_id: i64,
    network: Network,
) -> eyre::Result<bool> {
    let matches: Option<bool> = sqlx::query_scalar(
        "SELECT COALESCE(chain_id = $2 AND key_id = $3 AND address = $4 AND aws_network = $5, FALSE) FROM relayers WHERE id = $1",
    ).bind(id).bind(chain_id).bind(&spec.kms_key_id).bind(spec.address.as_bytes()).bind(network.as_str())
        .fetch_optional(&app.db.pool).await?;
    eyre::ensure!(
        matches != Some(false),
        "Relayer ID already belongs to a different signer"
    );
    Ok(matches == Some(true))
}
