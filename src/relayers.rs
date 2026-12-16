use ethers_core::types::{Address, BlockNumber, H256, U256};
use ethers_providers::Middleware;
use ethers_signers::Signer;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha3::{Digest, Sha3_256};
use sqlx::types::Json;
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use crate::app::App;
use crate::config::{AwsCompatibilityConfig, OperatorConfig};
use crate::db::wrappers::{
    address::AddressWrapper, h256::H256Wrapper, hex_u256::HexU256Wrapper,
};
use crate::transactions::{Network, Status, TransactionType};
use crate::types::TransactionPriority;

mod adoption;
pub(crate) mod recovery;

pub(crate) use adoption::adopt;
pub use adoption::AdoptRelayer;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum OperatorAction {
    CreateRelayer,
    CopyRelayer,
    AssignRelayerGroup,
    SetIsActiveRelayerGroupMember,
    Requeue,
    Noop,
    FillNonceHoles,
    SetTransactionStatus,
    DeleteRelayerTransactions,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "by", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub(crate) enum Command {
    CreateRelayer {
        name: String,
        network: Network,
        relayer_details: RelayerDetails,
    },
    CopyRelayer {
        source_relayer_name: String,
    },
    AssignRelayerGroup {
        relayer_id: Uuid,
        relayer_group_id: String,
        force: Option<bool>,
    },
    SetIsActiveRelayerGroupMember {
        relayer_id: Uuid,
        is_active_relayer_group_member: bool,
    },
    Requeue {
        relayer_id: Uuid,
        limit: u64,
        escalation: bool,
    },
    Noop {
        relayer_id: Uuid,
        nonce: u64,
    },
    FillNonceHoles {
        relayer_id: Uuid,
    },
    SetTransactionStatus {
        relayer_id: Uuid,
        from_status: Status,
        dry_run: bool,
    },
    DeleteRelayerTransactions {
        relayer_id: Uuid,
        relayer_name: String,
        limit: u64,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RelayerDetails {
    transaction_type: TransactionType,
    max_l1_gas_price: String,
    max_l2_gas_price: String,
    funding_amount: String,
    #[serde(default)]
    tx_priority: TransactionPriority,
    relayer_group_id: Option<String>,
}

impl Command {
    pub(crate) fn action(&self) -> OperatorAction {
        match self {
            Self::CreateRelayer { .. } => OperatorAction::CreateRelayer,
            Self::CopyRelayer { .. } => OperatorAction::CopyRelayer,
            Self::AssignRelayerGroup { .. } => {
                OperatorAction::AssignRelayerGroup
            }
            Self::SetIsActiveRelayerGroupMember { .. } => {
                OperatorAction::SetIsActiveRelayerGroupMember
            }
            Self::Requeue { .. } => OperatorAction::Requeue,
            Self::Noop { .. } => OperatorAction::Noop,
            Self::FillNonceHoles { .. } => OperatorAction::FillNonceHoles,
            Self::SetTransactionStatus { .. } => {
                OperatorAction::SetTransactionStatus
            }
            Self::DeleteRelayerTransactions { .. } => {
                OperatorAction::DeleteRelayerTransactions
            }
        }
    }

    pub(crate) fn allowed(&self, scope: &OperatorConfig) -> bool {
        if !scope.actions.contains(&self.action()) {
            return false;
        }
        if scope.all_targets {
            return true;
        }
        let allows_group = |group: &str| {
            group == "__NONE" || scope.group_ids.iter().any(|id| id == group)
        };
        match self {
            Self::CreateRelayer {
                name,
                relayer_details,
                ..
            } => {
                scope.relayer_names.contains(name)
                    && relayer_details
                        .relayer_group_id
                        .as_deref()
                        .is_none_or(allows_group)
            }
            Self::CopyRelayer {
                source_relayer_name,
            } => scope.relayer_names.contains(source_relayer_name),
            Self::AssignRelayerGroup {
                relayer_id,
                relayer_group_id,
                ..
            } => {
                scope.relayer_ids.contains(relayer_id)
                    && allows_group(relayer_group_id)
            }
            Self::SetIsActiveRelayerGroupMember { relayer_id, .. }
            | Self::Requeue { relayer_id, .. }
            | Self::Noop { relayer_id, .. }
            | Self::FillNonceHoles { relayer_id }
            | Self::SetTransactionStatus { relayer_id, .. }
            | Self::DeleteRelayerTransactions { relayer_id, .. } => {
                scope.relayer_ids.contains(relayer_id)
            }
        }
    }

    fn target(&self) -> String {
        match self {
            Self::CreateRelayer { name, .. } => name.clone(),
            Self::CopyRelayer {
                source_relayer_name,
            } => source_relayer_name.clone(),
            Self::AssignRelayerGroup { relayer_id, .. }
            | Self::SetIsActiveRelayerGroupMember { relayer_id, .. }
            | Self::Requeue { relayer_id, .. }
            | Self::Noop { relayer_id, .. }
            | Self::FillNonceHoles { relayer_id }
            | Self::SetTransactionStatus { relayer_id, .. }
            | Self::DeleteRelayerTransactions { relayer_id, .. } => {
                relayer_id.to_string()
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum CommandError {
    #[error("{0}")]
    Invalid(&'static str),
    #[error("The operator command conflicts with an earlier request")]
    Conflict,
    #[error("{0}")]
    Unsafe(&'static str),
    #[error("The relayer was not found")]
    NotFound,
    #[error("The command is pending reconciliation")]
    Pending,
    #[error("The command failed")]
    Failed(#[from] eyre::Report),
}

impl From<sqlx::Error> for CommandError {
    fn from(error: sqlx::Error) -> Self {
        Self::Failed(error.into())
    }
}

type CommandResult<T> = Result<T, CommandError>;

enum ChainEvidence {
    None,
    Nonce(i64),
    Receipts(Vec<Receipt>),
}

struct Receipt {
    id: String,
    hash: H256,
    block: i64,
    timestamp: chrono::DateTime<chrono::Utc>,
}

#[derive(sqlx::FromRow)]
struct StoredCommand {
    request_hash: Vec<u8>,
    result: Option<Json<Value>>,
    provisioned_key_id: Option<String>,
}

pub(crate) async fn execute(
    app: &App,
    config: &AwsCompatibilityConfig,
    operator: &str,
    key: &str,
    command: Command,
) -> CommandResult<Value> {
    let fingerprint = Sha3_256::digest(
        serde_json::to_vec(&command).map_err(eyre::Report::from)?,
    );
    if let Some(stored) = stored_command(app, operator, key).await? {
        return resume(
            app,
            config,
            operator,
            key,
            &command,
            stored,
            &fingerprint,
        )
        .await;
    }

    let key_plan = provision_plan(app, config, &command).await?;
    let evidence = chain_evidence(app, &command).await?;
    let action = command.action();
    let target = command.target();
    if target.is_empty() || target.len() > 255 || target.contains('\0') {
        return Err(CommandError::Invalid("Invalid relayer name or ID"));
    }
    let action_name =
        serde_json::to_value(action).map_err(eyre::Report::from)?;
    let intent = if key_plan.is_some() && !app.config.keys.is_local() {
        let intent =
            serde_json::to_vec(&(operator, key)).map_err(eyre::Report::from)?;
        Some(format!(
            "operation-{}",
            hex::encode(Sha3_256::digest(intent))
        ))
    } else {
        None
    };
    let mut tx = app.db.pool.begin().await?;
    let inserted = sqlx::query(
        r#"
        INSERT INTO aws_operator_commands (operator_id, command_key, request_hash, action, target, key_intent)
        VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT DO NOTHING
        "#,
    )
    .bind(operator).bind(key).bind(&fingerprint[..])
    .bind(action_name.as_str().unwrap_or_default()).bind(&target).bind(&intent)
    .execute(tx.as_mut()).await?;
    if inserted.rows_affected() == 0 {
        tx.rollback().await?;
        let stored = stored_command(app, operator, key)
            .await?
            .ok_or(CommandError::Pending)?;
        return resume(
            app,
            config,
            operator,
            key,
            &command,
            stored,
            &fingerprint,
        )
        .await;
    }

    let result = if let Some(plan) = key_plan {
        if let Some(intent) = intent {
            // CreateKey has no idempotency token. Commit the intent before KMS
            // and record the key before doing the remaining database work.
            tx.commit().await?;
            let (key_id, signer) = app.keys_source.new_signer(&intent).await?;
            sqlx::query(
                "UPDATE aws_operator_commands SET provisioned_key_id = $3 WHERE operator_id = $1 AND command_key = $2 AND provisioned_key_id IS NULL",
            ).bind(operator).bind(key).bind(&key_id).execute(&app.db.pool).await?;
            return finish_provision(
                app,
                operator,
                key,
                plan,
                key_id,
                signer.address(),
            )
            .await;
        }
        let (key_id, signer) = app.keys_source.new_signer(&plan.name).await?;
        insert_relayer(&mut tx, plan, signer.address(), key_id, false).await?
    } else {
        apply_command(&mut tx, config, command, evidence).await?
    };
    complete_command(&mut tx, operator, key, &result).await?;
    tx.commit().await?;
    tracing::info!(
        operator,
        ?action,
        target,
        "AWS-compatible relayer command completed"
    );
    Ok(result)
}

async fn stored_command(
    app: &App,
    operator: &str,
    key: &str,
) -> sqlx::Result<Option<StoredCommand>> {
    sqlx::query_as(
        "SELECT request_hash, result, provisioned_key_id FROM aws_operator_commands WHERE operator_id = $1 AND command_key = $2",
    ).bind(operator).bind(key).fetch_optional(&app.db.pool).await
}

async fn resume(
    app: &App,
    config: &AwsCompatibilityConfig,
    operator: &str,
    key: &str,
    command: &Command,
    stored: StoredCommand,
    fingerprint: &[u8],
) -> CommandResult<Value> {
    if stored.request_hash != fingerprint {
        return Err(CommandError::Conflict);
    }
    if let Some(result) = stored.result {
        return Ok(result.0);
    }
    let key_id = stored.provisioned_key_id.ok_or(CommandError::Pending)?;
    let plan = provision_plan(app, config, command).await;
    let Ok(Some(plan)) = plan else {
        // Another replica may have finished the provisioning since we read the intent.
        if let Some(result) = stored_command(app, operator, key)
            .await?
            .and_then(|row| row.result)
        {
            return Ok(result.0);
        }
        return Err(plan.err().unwrap_or(CommandError::Pending));
    };
    let signer = app.keys_source.load_signer(key_id.clone()).await?;
    finish_provision(app, operator, key, plan, key_id, signer.address()).await
}

async fn finish_provision(
    app: &App,
    operator: &str,
    key: &str,
    plan: Provision,
    key_id: String,
    address: Address,
) -> CommandResult<Value> {
    let mut tx = app.db.pool.begin().await?;
    let (result, recorded_key): (Option<Json<Value>>, Option<String>) = sqlx::query_as(
        "SELECT result, provisioned_key_id FROM aws_operator_commands WHERE operator_id = $1 AND command_key = $2 FOR UPDATE",
    ).bind(operator).bind(key).fetch_one(tx.as_mut()).await?;
    if let Some(result) = result {
        return Ok(result.0);
    }
    if recorded_key.as_deref() != Some(&key_id) {
        return Err(CommandError::Pending);
    }
    let result = insert_relayer(&mut tx, plan, address, key_id, true).await?;
    complete_command(&mut tx, operator, key, &result).await?;
    tx.commit().await?;
    tracing::info!(operator, relayer = %result["id"], "AWS-compatible relayer provisioned");
    Ok(result)
}

async fn complete_command(
    tx: &mut Transaction<'_, Postgres>,
    operator: &str,
    key: &str,
    result: &Value,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE aws_operator_commands SET result = $3, completed_at = now() WHERE operator_id = $1 AND command_key = $2",
    ).bind(operator).bind(key).bind(Json(result)).execute(tx.as_mut()).await?;
    Ok(())
}

struct Provision {
    name: String,
    chain_id: i64,
    network: Network,
    group: Option<String>,
    priority: TransactionPriority,
    kind: TransactionType,
    l1_cap: U256,
    l2_cap: U256,
    funding: U256,
    copy: bool,
}

fn quantity(value: &str) -> CommandResult<U256> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(CommandError::Invalid(
            "Fee caps and funding amounts must be decimal strings",
        ));
    }
    U256::from_dec_str(value).map_err(|_| {
        CommandError::Invalid("Quantity exceeds the uint256 range")
    })
}

fn group(network: Network, group_id: &str) -> CommandResult<Option<String>> {
    if group_id == "__NONE" {
        return Ok(None);
    }
    if group_id.len() > 255
        || group_id.contains('\0')
        || Network::from_group_id(group_id) != Some(network)
    {
        return Err(CommandError::Invalid(
            "The group must belong to the relayer network",
        ));
    }
    Ok(Some(group_id.to_owned()))
}

fn network_label(
    config: &AwsCompatibilityConfig,
    chain_id: u64,
) -> CommandResult<Network> {
    config
        .networks
        .get(&chain_id)
        .copied()
        .or_else(|| Network::from_chain_id(chain_id))
        .ok_or(CommandError::Unsafe(
            "The chain requires an AWS network mapping",
        ))
}

async fn provision_plan(
    app: &App,
    config: &AwsCompatibilityConfig,
    command: &Command,
) -> CommandResult<Option<Provision>> {
    match command {
        Command::CreateRelayer {
            name,
            network,
            relayer_details,
        } => {
            let chains: Vec<_> = app
                .db
                .get_networks()
                .await?
                .into_iter()
                .filter(|chain| {
                    network_label(config, chain.chain_id).ok() == Some(*network)
                })
                .collect();
            let [chain] = chains.as_slice() else {
                return Err(CommandError::Unsafe(
                    "Exactly one chain must map to the requested AWS network",
                ));
            };
            let exists: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM relayers WHERE name = $1)",
            )
            .bind(name)
            .fetch_one(&app.db.pool)
            .await?;
            if exists {
                return Err(CommandError::Unsafe(
                    "A relayer with that name already exists",
                ));
            }
            let details = relayer_details;
            Ok(Some(Provision {
                name: name.clone(),
                chain_id: chain.chain_id as i64,
                network: *network,
                group: group(
                    *network,
                    details.relayer_group_id.as_deref().unwrap_or("__NONE"),
                )?,
                priority: details.tx_priority,
                kind: details.transaction_type,
                l1_cap: quantity(&details.max_l1_gas_price)?,
                l2_cap: quantity(&details.max_l2_gas_price)?,
                funding: quantity(&details.funding_amount)?,
                copy: false,
            }))
        }
        Command::CopyRelayer {
            source_relayer_name,
        } => {
            #[derive(sqlx::FromRow)]
            struct CopySettings {
                chain_id: i64,
                aws_group_id: Option<String>,
                aws_default_priority: TransactionPriority,
                aws_transaction_type: Json<TransactionType>,
                aws_max_l1_gas_price: Option<HexU256Wrapper>,
                aws_max_l2_gas_price: Option<HexU256Wrapper>,
                aws_funding_amount: Option<HexU256Wrapper>,
            }
            let settings: CopySettings = sqlx::query_as(
                r#"SELECT chain_id, aws_group_id, aws_default_priority, aws_transaction_type,
                          aws_max_l1_gas_price, aws_max_l2_gas_price, aws_funding_amount
                   FROM relayers WHERE name = $1 AND aws_network IS NOT NULL"#,
            ).bind(source_relayer_name).fetch_optional(&app.db.pool).await?
                .ok_or(CommandError::NotFound)?;
            Ok(Some(Provision {
                name: source_relayer_name.clone(),
                chain_id: settings.chain_id,
                network: network_label(config, settings.chain_id as u64)?,
                group: settings.aws_group_id,
                priority: settings.aws_default_priority,
                kind: settings.aws_transaction_type.0,
                l1_cap: settings
                    .aws_max_l1_gas_price
                    .map(|amount| amount.0)
                    .unwrap_or_default(),
                l2_cap: settings
                    .aws_max_l2_gas_price
                    .map(|amount| amount.0)
                    .unwrap_or_default(),
                funding: settings
                    .aws_funding_amount
                    .ok_or(CommandError::Unsafe(
                        "The source relayer has no funding target",
                    ))?
                    .0,
                copy: true,
            }))
        }
        _ => Ok(None),
    }
}

async fn insert_relayer(
    tx: &mut Transaction<'_, Postgres>,
    plan: Provision,
    address: Address,
    key_id: String,
    expose_key_id: bool,
) -> CommandResult<Value> {
    // Serialize name assignment and address adoption for AWS-managed relayers.
    sqlx::query("SELECT pg_advisory_xact_lock(94217)")
        .execute(tx.as_mut())
        .await?;
    let name = if plan.copy {
        let (prefix, suffix) = plan
            .name
            .rsplit_once('_')
            .and_then(|(prefix, suffix)| {
                Some((prefix, suffix.parse::<u32>().ok()?))
            })
            .unwrap_or((&plan.name, 0));
        let first = suffix
            .checked_add(1)
            .ok_or(CommandError::Invalid("Relayer name suffix is too large"))?;
        sqlx::query_scalar::<_, String>(
            r#"SELECT $1::text || '_' || suffix::text
               FROM generate_series($2::bigint, $2::bigint + 999) suffix
               WHERE NOT EXISTS (SELECT 1 FROM relayers WHERE name = $1 || '_' || suffix::text)
               ORDER BY suffix LIMIT 1"#,
        ).bind(prefix).bind(i64::from(first)).fetch_optional(tx.as_mut()).await?
            .ok_or(CommandError::Unsafe("No available name for the copied relayer"))?
    } else {
        plan.name
    };
    if name.chars().count() > 255 {
        return Err(CommandError::Invalid(
            "Relayer name exceeds storage limit",
        ));
    }
    let id = Uuid::new_v4().to_string();
    let key_reference = expose_key_id.then_some(key_id.as_str());
    let times: (i64, i64) = sqlx::query_as(
        r#"
        INSERT INTO relayers (id, name, chain_id, key_id, address, aws_network, aws_key_reference,
            aws_group_id, aws_default_priority, aws_transaction_type, aws_max_l1_gas_price,
            aws_max_l2_gas_price, aws_funding_amount)
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
        RETURNING floor(extract(epoch FROM created_at))::bigint, floor(extract(epoch FROM updated_at))::bigint
        "#,
    ).bind(&id).bind(&name).bind(plan.chain_id).bind(&key_id).bind(address.as_bytes())
      .bind(plan.network.as_str()).bind(key_reference).bind(&plan.group).bind(plan.priority).bind(Json(plan.kind))
      .bind(HexU256Wrapper(plan.l1_cap)).bind(HexU256Wrapper(plan.l2_cap)).bind(HexU256Wrapper(plan.funding))
      .fetch_one(tx.as_mut()).await?;
    Ok(json!({
        "id": id, "name": name, "network": plan.network, "nonce": 0, "current_nonce": 0,
        "kms_key_id": key_reference.unwrap_or_default(), "address": address,
        "created_at": times.0, "updated_at": times.1, "transaction_type": plan.kind,
        "max_l1_gas_price": plan.l1_cap, "max_l2_gas_price": plan.l2_cap, "tx_priority": plan.priority,
        "disabled": false, "balance_check": false, "relayer_group_id": plan.group.unwrap_or_else(|| "__NONE".into()),
        "is_active_relayer_group_member": false
    }))
}

async fn chain_evidence(
    app: &App,
    command: &Command,
) -> CommandResult<ChainEvidence> {
    let id = match command {
        Command::Noop { relayer_id, .. }
        | Command::FillNonceHoles { relayer_id }
        | Command::Requeue { relayer_id, .. }
        | Command::SetTransactionStatus { relayer_id, .. } => {
            relayer_id.to_string()
        }
        _ => return Ok(ChainEvidence::None),
    };
    let relayer = app
        .db
        .get_relayer(&id)
        .await?
        .ok_or(CommandError::NotFound)?;
    let provider = app.http_provider(relayer.chain_id).await?;
    if let Command::SetTransactionStatus { from_status, .. } = command {
        let attempts: Vec<(String, H256Wrapper)> = sqlx::query_as(
            r#"
            SELECT t.id, h.tx_hash FROM transactions t
            JOIN aws_submissions a ON a.tx_id = t.id
            JOIN tx_hashes h ON h.tx_id = t.id
            LEFT JOIN sent_transactions s ON s.tx_id = t.id
            WHERE t.relayer_id = $1 AND
                  (CASE WHEN s.status IN ('mined', 'finalized') THEN s.status::text
                        WHEN a.dropped_at IS NOT NULL THEN 'dropped'
                        WHEN a.submitted_at IS NULL THEN 'queued'
                        ELSE COALESCE(s.status::text, 'queued') END) = $2
            ORDER BY t.nonce, h.created_at DESC
            "#,
        ).bind(&id).bind(from_status.as_str()).fetch_all(&app.db.pool).await?;
        let mut receipts = Vec::new();
        for (id, hash) in attempts {
            if receipts.iter().any(|receipt: &Receipt| receipt.id == id) {
                continue;
            }
            let Some(receipt) = provider
                .get_transaction_receipt(hash.0)
                .await
                .map_err(eyre::Report::from)?
            else {
                continue;
            };
            if receipt.transaction_hash != hash.0
                || receipt.from != relayer.address.0
            {
                return Err(CommandError::Unsafe(
                    "Receipt does not match the relayer attempt",
                ));
            }
            let (Some(block), Some(expected_hash)) =
                (receipt.block_number, receipt.block_hash)
            else {
                continue;
            };
            let Some(canonical) = provider
                .get_block(block)
                .await
                .map_err(eyre::Report::from)?
            else {
                continue;
            };
            if canonical.hash == Some(expected_hash) {
                let timestamp = chrono::DateTime::from_timestamp(
                    canonical
                        .timestamp
                        .as_u64()
                        .try_into()
                        .map_err(eyre::Report::from)?,
                    0,
                )
                .ok_or(CommandError::Unsafe("Invalid block timestamp"))?;
                receipts.push(Receipt {
                    id,
                    hash: hash.0,
                    block: block
                        .as_u64()
                        .try_into()
                        .map_err(eyre::Report::from)?,
                    timestamp,
                });
            }
        }
        Ok(ChainEvidence::Receipts(receipts))
    } else {
        let nonce = provider
            .get_transaction_count(
                relayer.address.0,
                Some(BlockNumber::Latest.into()),
            )
            .await
            .map_err(eyre::Report::from)?;
        let nonce = i64::try_from(nonce).map_err(|_| {
            CommandError::Unsafe("Chain nonce exceeds storage range")
        })?;
        Ok(ChainEvidence::Nonce(nonce))
    }
}

async fn apply_command(
    tx: &mut Transaction<'_, Postgres>,
    config: &AwsCompatibilityConfig,
    command: Command,
    evidence: ChainEvidence,
) -> CommandResult<Value> {
    let id = command.target();
    let relayer: LockedRelayer = sqlx::query_as(
        "SELECT name, chain_id, address, enabled, nonce, current_nonce, aws_group_id FROM relayers WHERE id = $1 FOR UPDATE",
    ).bind(&id).fetch_optional(tx.as_mut()).await?.ok_or(CommandError::NotFound)?;
    match (command, evidence) {
        (
            Command::AssignRelayerGroup {
                relayer_group_id,
                force,
                ..
            },
            _,
        ) => {
            let network = network_label(config, relayer.chain_id as u64)?;
            let group = group(network, &relayer_group_id)?;
            if relayer.aws_group_id.is_some()
                && group != relayer.aws_group_id
                && !force.unwrap_or(false)
            {
                return Err(CommandError::Unsafe(
                    "Replacing a relayer group requires force",
                ));
            }
            sqlx::query(
                "UPDATE relayers SET aws_group_id = $2, aws_group_active = aws_group_active AND aws_group_id = $2 AND $2 IS NOT NULL, aws_network = $3, updated_at = now() WHERE id = $1",
            ).bind(&id).bind(group).bind(network.as_str()).execute(tx.as_mut()).await?;
        }
        (
            Command::SetIsActiveRelayerGroupMember {
                is_active_relayer_group_member,
                ..
            },
            _,
        ) => {
            if is_active_relayer_group_member && relayer.aws_group_id.is_none()
            {
                return Err(CommandError::Unsafe(
                    "Assign a group before activating the relayer",
                ));
            }
            sqlx::query("UPDATE relayers SET aws_group_active = $2, updated_at = now() WHERE id = $1")
                .bind(&id).bind(is_active_relayer_group_member).execute(tx.as_mut()).await?;
        }
        (
            Command::Requeue {
                limit, escalation, ..
            },
            ChainEvidence::Nonce(observed),
        ) => {
            let first = observed.max(relayer.current_nonce);
            let end = relayer
                .current_nonce
                .saturating_add(i64::try_from(limit).unwrap_or(i64::MAX));
            sqlx::query(
                r#"
                UPDATE sent_transactions s SET aws_escalation_requested = $4
                FROM transactions t JOIN aws_submissions a ON a.tx_id = t.id
                WHERE s.tx_id = t.id AND t.relayer_id = $1 AND t.nonce BETWEEN $2 AND $3 AND s.status = 'pending'
                "#,
            ).bind(&id).bind(first).bind(end).bind(escalation).execute(tx.as_mut()).await?;
            sqlx::query(
                r#"
                UPDATE aws_submissions a SET dropped_at = NULL, updated_at = now()
                FROM transactions t LEFT JOIN sent_transactions s ON s.tx_id = t.id
                WHERE a.tx_id = t.id AND t.relayer_id = $1 AND t.nonce BETWEEN $2 AND $3
                  AND (s.status IS NULL OR s.status = 'pending') AND a.dropped_at IS NOT NULL
                "#,
            ).bind(&id).bind(first).bind(end).execute(tx.as_mut()).await?;
            if !escalation {
                sqlx::query(
                    r#"
                    UPDATE tx_hashes h SET broadcast_at = NULL, next_broadcast_at = now()
                    FROM sent_transactions s JOIN transactions t ON s.tx_id = t.id
                    JOIN aws_submissions a ON a.tx_id = t.id
                    WHERE h.tx_hash = s.valid_tx_hash AND s.status = 'pending' AND h.raw_signed_tx IS NOT NULL
                      AND t.relayer_id = $1 AND t.nonce BETWEEN $2 AND $3
                    "#,
                ).bind(&id).bind(first).bind(end).execute(tx.as_mut()).await?;
            }
        }
        (Command::Noop { nonce, .. }, ChainEvidence::Nonce(observed)) => {
            let nonce = i64::try_from(nonce).map_err(|_| {
                CommandError::Invalid("Nonce exceeds storage range")
            })?;
            if nonce < observed.max(relayer.current_nonce)
                || nonce >= relayer.nonce
            {
                return Err(CommandError::Unsafe(
                    "The nonce is consumed or outside the allocated range",
                ));
            }
            let network = network_label(config, relayer.chain_id as u64)?;
            if !insert_noop(tx, &id, &relayer, network, nonce).await? {
                return Err(CommandError::Unsafe(
                    "This nonce already has a transaction",
                ));
            }
        }
        (Command::FillNonceHoles { .. }, ChainEvidence::Nonce(observed)) => {
            let first = observed.max(relayer.current_nonce);
            let network = network_label(config, relayer.chain_id as u64)?;
            for nonce in first..first.saturating_add(10).min(relayer.nonce) {
                insert_noop(tx, &id, &relayer, network, nonce).await?;
            }
        }
        (
            Command::SetTransactionStatus {
                from_status,
                dry_run,
                ..
            },
            ChainEvidence::Receipts(receipts),
        ) => {
            let mut reconciled = 0;
            for receipt in receipts {
                let updated = sqlx::query(
                    r#"
                    UPDATE sent_transactions s
                    SET status = 'mined', valid_tx_hash = $3, mined_at = $4
                    FROM transactions t JOIN aws_submissions a ON a.tx_id = t.id
                    WHERE s.tx_id = t.id AND t.id = $1 AND t.relayer_id = $2 AND NOT $6 AND s.status <> 'finalized'
                      AND (CASE WHEN s.status IN ('mined', 'finalized') THEN s.status::text
                                WHEN a.dropped_at IS NOT NULL THEN 'dropped'
                                WHEN a.submitted_at IS NULL THEN 'queued'
                                ELSE s.status::text END) = $5
                      AND EXISTS (SELECT 1 FROM tx_hashes h WHERE h.tx_id = t.id AND h.tx_hash = $3)
                    "#,
                ).bind(&receipt.id).bind(&id).bind(receipt.hash.as_bytes()).bind(receipt.timestamp)
                    .bind(from_status.as_str()).bind(dry_run).execute(tx.as_mut()).await?;
                if updated.rows_affected() != 0 {
                    sqlx::query("UPDATE aws_submissions SET mined_block = $2 WHERE tx_id = $1")
                        .bind(&receipt.id).bind(receipt.block).execute(tx.as_mut()).await?;
                    reconciled += 1;
                }
            }
            tracing::info!(
                relayer_id = id,
                dry_run,
                reconciled,
                "Checked transaction receipts for reconciliation"
            );
        }
        (
            Command::DeleteRelayerTransactions {
                relayer_name,
                limit,
                ..
            },
            _,
        ) => {
            if relayer.enabled || relayer.name != relayer_name {
                return Err(CommandError::Unsafe("Disable the relayer and confirm its exact name before deleting records"));
            }
            sqlx::query(
                r#"
                DELETE FROM transactions WHERE id IN (
                    SELECT t.id FROM transactions t JOIN aws_submissions a ON a.tx_id = t.id
                    JOIN sent_transactions s ON s.tx_id = t.id
                    WHERE t.relayer_id = $1 AND s.status = 'finalized'
                      AND a.updated_at < now() - interval '30 days'
                      AND NOT EXISTS (SELECT 1 FROM aws_outbox e WHERE e.stream = 'transactions'
                                      AND e.entity_id = t.id AND e.delivered_at IS NULL)
                    ORDER BY t.nonce LIMIT $2
                )
                "#,
            ).bind(&id).bind(i64::try_from(limit).unwrap_or(i64::MAX)).execute(tx.as_mut()).await?;
        }
        _ => {
            return Err(CommandError::Unsafe(
                "Chain evidence is missing for the command",
            ))
        }
    }
    Ok(Value::Null)
}

#[derive(sqlx::FromRow)]
struct LockedRelayer {
    name: String,
    chain_id: i64,
    address: AddressWrapper,
    enabled: bool,
    nonce: i64,
    current_nonce: i64,
    aws_group_id: Option<String>,
}

async fn insert_noop(
    tx: &mut Transaction<'_, Postgres>,
    relayer_id: &str,
    relayer: &LockedRelayer,
    network: Network,
    nonce: i64,
) -> CommandResult<bool> {
    let id = format!("noop:{relayer_id}:{nonce}");
    let result = sqlx::query(
        r#"
        INSERT INTO transactions (id, tx_to, data, value, gas_limit, priority, relayer_id, nonce)
        SELECT $1, $2, ''::bytea, $3, $4, 'fastest', $5, $6
        WHERE NOT EXISTS (SELECT 1 FROM transactions WHERE relayer_id = $5 AND nonce = $6)
        ON CONFLICT DO NOTHING
        "#,
    ).bind(&id).bind(relayer.address.0.as_bytes()).bind(HexU256Wrapper(U256::zero()))
        .bind(HexU256Wrapper(U256::from(100_000))).bind(relayer_id).bind(nonce)
        .execute(tx.as_mut()).await?;
    if result.rows_affected() == 0 {
        return Ok(false);
    }
    sqlx::query(
        r#"INSERT INTO aws_submissions (tx_id, caller_id, request_hash, network, transaction_type, metadata)
           VALUES ($1, '', ''::bytea, $2, '"noop"', '')"#,
    ).bind(id).bind(network.as_str()).execute(tx.as_mut()).await?;
    Ok(true)
}
