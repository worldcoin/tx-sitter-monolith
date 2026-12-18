mod common;

use ethers_providers::{Http, Provider};
use serde_json::{json, Value};
use tx_sitter::config::{
    AwsCompatibilityConfig, CallerConfig, DatabaseConfig, OperatorConfig,
};
use tx_sitter::db::Database;
use tx_sitter::relayers::OperatorAction;
use tx_sitter::transactions::{Network, TransactionType};

use common::prelude::*;

#[tokio::test]
async fn aws_group_replay_lookup_and_rpc_share_the_v1_listener(
) -> eyre::Result<()> {
    setup_tracing();
    let (db_url, _postgres) = setup_db().await?;
    let anvil = AnvilBuilder::default().spawn().await?;
    let config = AwsCompatibilityConfig {
        networks: [(DEFAULT_ANVIL_CHAIN_ID, Network::Worldchain)].into(),
        callers: [
            (
                "bundler".to_owned(),
                CallerConfig {
                    bearer_tokens: vec!["local-bundler-test".to_owned().into()],
                    send_groups: vec!["wc:wallet-verification".into()],
                    read_relayers: vec![DEFAULT_RELAYER_ID.into()],
                    rpc_relayers: vec![DEFAULT_RELAYER_ID.into()],
                    rpc_methods: vec!["eth_chainId".into()],
                    transaction_types: vec![
                        TransactionType::WalletAddressVerification,
                    ],
                    ..Default::default()
                },
            ),
            (
                "other".to_owned(),
                CallerConfig {
                    bearer_tokens: vec!["local-other-test".to_owned().into()],
                    ..Default::default()
                },
            ),
        ]
        .into(),
        operators: [(
            "local-operator".to_owned(),
            OperatorConfig {
                bearer_tokens: vec!["local-operator-test".to_owned().into()],
                actions: vec![
                    OperatorAction::CreateRelayer,
                    OperatorAction::CopyRelayer,
                    OperatorAction::AssignRelayerGroup,
                    OperatorAction::SetIsActiveRelayerGroupMember,
                    OperatorAction::Requeue,
                ],
                relayer_ids: vec![DEFAULT_RELAYER_ID.parse()?],
                relayer_names: vec!["compatibility-test_1".into()],
                group_ids: vec![
                    "wc:wallet-verification".into(),
                    "wc:different".into(),
                    "wc:test".into(),
                ],
                ..Default::default()
            },
        )]
        .into(),
        ..Default::default()
    };
    let (_service, client_config) = ServiceBuilder::default()
        .aws_compatibility(config)
        .build(&anvil, &db_url)
        .await?;
    let database =
        Database::new(&DatabaseConfig::connection_string(&db_url)).await?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .build()?;
    let operator_url =
        format!("{}/2/admin/relayer-operations", client_config.base_path);
    let operator = |key| {
        client
            .post(&operator_url)
            .bearer_auth("local-operator-test")
            .header("Idempotency-Key", key)
    };
    let assign = json!({
        "by": "assignRelayerGroup",
        "relayerId": DEFAULT_RELAYER_ID,
        "relayerGroupId": "wc:wallet-verification"
    });
    assert_eq!(
        client
            .post(&operator_url)
            .bearer_auth("local-bundler-test")
            .header("Idempotency-Key", "assign")
            .json(&assign)
            .send()
            .await?
            .status(),
        401,
    );
    assert_eq!(
        operator("assign")
            .json(&assign)
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?,
        Value::Null
    );
    assert_eq!(
        operator("assign")
            .json(&assign)
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?,
        Value::Null
    );
    let mut conflicting_assignment = assign.clone();
    conflicting_assignment["relayerGroupId"] = json!("wc:different");
    assert_eq!(
        operator("assign")
            .json(&conflicting_assignment)
            .send()
            .await?
            .status(),
        409
    );
    assert_eq!(
        operator("new-assignment")
            .json(&conflicting_assignment)
            .send()
            .await?
            .status(),
        409
    );
    operator("activate")
        .json(&json!({
            "by": "setIsActiveRelayerGroupMember",
            "relayerId": DEFAULT_RELAYER_ID,
            "isActiveRelayerGroupMember": true
        }))
        .send()
        .await?
        .error_for_status()?;

    let create = json!({
        "by": "createRelayer",
        "name": "compatibility-test_1",
        "network": "worldchain",
        "relayerDetails": {
            "transactionType": "swap",
            "maxL1GasPrice": "5000000000",
            "maxL2GasPrice": "6000000000",
            "fundingAmount": "1000000000",
            "txPriority": "regular",
            "relayerGroupId": "wc:test"
        }
    });
    let created: Value = operator("create")
        .json(&create)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let replayed: Value = operator("create")
        .json(&create)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(created, replayed);
    assert_eq!(created["kms_key_id"], "");
    let copied: Value = operator("copy")
        .json(&json!({
            "by": "copyRelayer",
            "sourceRelayerName": "compatibility-test_1"
        }))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(copied["name"], "compatibility-test_2");
    assert_eq!(copied["is_active_relayer_group_member"], false);
    assert_ne!(copied["address"], created["address"]);
    assert_eq!(copied["max_l2_gas_price"], created["max_l2_gas_price"]);
    let endpoint = |path| format!("{}/2/api/{path}", client_config.base_path);
    let authorized = |path| {
        client
            .post(endpoint(path))
            .bearer_auth("local-bundler-test")
    };
    let request = json!({
        "relayerGroupId": "wc:wallet-verification",
        "transactionId": "verification-abc",
        "transactionType": "walletAddressVerification",
        "metadata": "{ \"large\":9007199254740993 }",
        "to": ARBITRARY_ADDRESS,
        "value": "0",
        "gasLimit": "21000"
    });
    let (first, replay) = tokio::try_join!(
        authorized("send").json(&request).send(),
        authorized("send").json(&request).send()
    )?;
    let expected =
        json!({ "jsonrpc": "2.0", "id": 1, "result": "verification-abc" });
    assert_eq!(first.error_for_status()?.json::<Value>().await?, expected);
    assert_eq!(replay.error_for_status()?.json::<Value>().await?, expected);

    let (nonce,): (i64,) =
        sqlx::query_as("SELECT nonce FROM relayers WHERE id = $1")
            .bind(DEFAULT_RELAYER_ID)
            .fetch_one(&database.pool)
            .await?;
    assert_eq!(nonce, 1);
    let mut different = request.clone();
    different["value"] = json!("1");
    let conflict = authorized("send").json(&different).send().await?;
    assert_eq!(conflict.status(), 409);

    let query =
        json!({ "by": "transactionId", "transactionId": "verification-abc" });
    let lookup = authorized("transaction")
        .json(&query)
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    let record = &lookup["transactions"][0];
    assert_eq!(record["relayer_id"], DEFAULT_RELAYER_ID);
    assert_eq!(record["transaction_type"], "walletAddressVerification");
    assert_eq!(record["metadata"], request["metadata"]);
    assert_eq!(record["gas_limit"], "0xc350");
    let queued: sqlx::types::Json<Value> = sqlx::query_scalar(
        "SELECT payload FROM aws_outbox WHERE stream = 'transactions' AND entity_id = 'verification-abc' ORDER BY id LIMIT 1",
    ).fetch_one(&database.pool).await?;
    assert_eq!(
        queued.0,
        json!({
            "txId": "verification-abc",
            "txHash": format!("0x{}", "0".repeat(64)),
            "status": "queued:worldchain",
            "transactionType": "WalletAddressVerification",
            "metadata": request["metadata"],
        })
    );
    assert!(record["status_network"]
        .as_str()
        .unwrap()
        .ends_with(":worldchain"));
    let denied = client
        .post(endpoint("transaction"))
        .bearer_auth("local-other-test")
        .json(&query)
        .send()
        .await?;
    assert_eq!(denied.status(), 404);
    let unauthenticated = client
        .post(endpoint("transaction"))
        .json(&query)
        .send()
        .await?;
    assert_eq!(unauthenticated.status(), 401);

    let rpc = authorized("rpc").json(&json!({
        "relayerId": DEFAULT_RELAYER_ID,
        "payload": { "jsonrpc": "2.0", "id": 17, "method": "eth_chainId", "params": [] }
    })).send().await?.error_for_status()?.json::<Value>().await?;
    assert_eq!(rpc["id"], 17);
    assert_eq!(rpc["result"], format!("{DEFAULT_ANVIL_CHAIN_ID:#x}"));
    client
        .get(format!("{}/health", client_config.base_path))
        .send()
        .await?
        .error_for_status()?;
    Ok(())
}

#[tokio::test]
async fn paymaster_observes_and_settles_once_across_replicas(
) -> eyre::Result<()> {
    let (db_url, _postgres) = setup_db().await?;
    let anvil = AnvilBuilder::default().spawn().await?;
    let provider = Provider::<Http>::try_from(anvil.endpoint())?;
    let paymaster = "0x00000000000000000000000000000000000000a1";
    let entry_point = "0x00000000000000000000000000000000000000a2";
    let token = "0x00000000000000000000000000000000000000a3";
    // The local fixtures return uint256(1) from balanceOf and permit settleFees.
    for contract in [paymaster, entry_point, token] {
        provider
            .request::<_, Value>(
                "anvil_setCode",
                json!([contract, "0x600160005260206000f3"]),
            )
            .await?;
    }
    let base = AwsCompatibilityConfig {
        networks: [(DEFAULT_ANVIL_CHAIN_ID, Network::Worldchain)].into(),
        ..Default::default()
    };
    let config = |settlement_enabled| -> eyre::Result<_> {
        Ok(AwsCompatibilityConfig {
            jobs: serde_json::from_value(json!({
                "paymaster": {
                    "chain_id": DEFAULT_ANVIL_CHAIN_ID,
                    "paymaster": paymaster,
                    "entry_point": entry_point,
                    "relayer_id": DEFAULT_RELAYER_ID,
                    "settlement_enabled": settlement_enabled,
                    "tokens": [{
                        "symbol": "TEST",
                        "address": token,
                        "decimals": 0,
                        "settlement_threshold": "0x1"
                    }]
                }
            }))?,
            ..base.clone()
        })
    };
    let (_observer, _) = ServiceBuilder::default()
        .aws_compatibility(config(false)?)
        .build(&anvil, &db_url)
        .await?;
    let database =
        Database::new(&DatabaseConfig::connection_string(&db_url)).await?;
    wait_for_job(&database, "paymaster_observe:%").await?;
    let before: i64 =
        sqlx::query_scalar("SELECT count(*) FROM aws_submissions")
            .fetch_one(&database.pool)
            .await?;
    assert_eq!(before, 0);

    let first = ServiceBuilder::default().aws_compatibility(config(true)?);
    let other = ServiceBuilder::default().aws_compatibility(config(true)?);
    let ((_first, _), (_other, _)) = tokio::try_join!(
        first.build(&anvil, &db_url),
        other.build(&anvil, &db_url),
    )?;
    wait_for_job(&database, "paymaster_settle:%").await?;
    let transfers: Vec<(i64, Vec<u8>, Vec<u8>, Value)> = sqlx::query_as(
        "SELECT t.nonce, t.data, t.gas_limit, a.transaction_type FROM transactions t JOIN aws_submissions a ON a.tx_id = t.id WHERE a.caller_id = '@paymaster'",
    ).fetch_all(&database.pool).await?;
    assert_eq!(transfers.len(), 1);
    let (nonce, data, gas_limit, transaction_type) = &transfers[0];
    assert_eq!(*nonce, 0);
    assert_eq!(
        &data[..4],
        &ethers_core::utils::id("settleFees(address,uint256)")
    );
    assert_eq!(U256::from_big_endian(gas_limit), U256::from(800_000));
    assert_eq!(*transaction_type, json!("swap"));
    Ok(())
}

#[tokio::test]
async fn automatic_funding_admits_a_top_up() -> eyre::Result<()> {
    let (db_url, _postgres) = setup_db().await?;
    let anvil = ethers_core::utils::Anvil::new()
        .chain_id(480_u64)
        .block_time(1_u64)
        .spawn();
    let provider = Provider::<Http>::try_from(anvil.endpoint())?;
    provider
        .request::<_, Value>(
            "anvil_setCode",
            json!([
                "0x420000000000000000000000000000000000000f",
                "0x600160005260206000f3",
            ]),
        )
        .await?;
    let (_initial, _) =
        ServiceBuilder::default().build(&anvil, &db_url).await?;
    let database =
        Database::new(&DatabaseConfig::connection_string(&db_url)).await?;
    let recipient_id = "4ca37e59-a39a-438d-a56b-2620dace700f";
    let recipient = "0x00000000000000000000000000000000000000a4".parse()?;
    database
        .create_relayer(
            recipient_id,
            "funding-fixture",
            480,
            "fixture",
            recipient,
        )
        .await?;
    sqlx::query("UPDATE relayers SET aws_max_l2_gas_price = decode(lpad(to_hex($2::bigint), 64, '0'), 'hex') WHERE id = $1")
        .bind(DEFAULT_RELAYER_ID).bind(100_000_000_000_i64)
        .execute(&database.pool).await?;
    sqlx::query("UPDATE relayers SET aws_funding_amount = decode(lpad(to_hex($2::bigint), 64, '0'), 'hex') WHERE id = $1")
        .bind(recipient_id).bind(1_000_000_000_i64)
        .execute(&database.pool).await?;
    let config = AwsCompatibilityConfig {
        jobs: serde_json::from_value(json!({"automatic_funding": [{
            "chain_id": 480,
            "source_relayer_id": DEFAULT_RELAYER_ID
        }]}))?,
        ..Default::default()
    };
    let (_funding, _) = ServiceBuilder::default()
        .aws_compatibility(config)
        .build(&anvil, &db_url)
        .await?;
    wait_for_job(&database, "automatic_relayer_funding:%").await?;
    let (to, amount, priority, transaction_type): (Vec<u8>, Vec<u8>, String, Value) = sqlx::query_as(
        "SELECT t.tx_to, t.value, t.priority::text, a.transaction_type FROM transactions t JOIN aws_submissions a ON a.tx_id = t.id WHERE a.caller_id = '@relayer-funding'",
    ).fetch_one(&database.pool).await?;
    assert_eq!(to, recipient.as_bytes());
    assert_eq!(
        U256::from_big_endian(&amount),
        U256::from(1_000_000_000_u64)
    );
    assert_eq!(priority, "fastest");
    assert_eq!(transaction_type, json!("automaticRelayerFunding"));
    Ok(())
}

#[tokio::test]
async fn staging_roots_enqueues_a_changed_root() -> eyre::Result<()> {
    let (db_url, _postgres) = setup_db().await?;
    let source = ethers_core::utils::Anvil::new()
        .chain_id(11155111_u64)
        .spawn();
    let destination = ethers_core::utils::Anvil::new()
        .chain_id(480_u64)
        .block_time(1_u64)
        .spawn();
    let source_contract = "0x00000000000000000000000000000000000000b1";
    let destination_contract = "0x00000000000000000000000000000000000000b2";
    let source_provider = Provider::<Http>::try_from(source.endpoint())?;
    let destination_provider =
        Provider::<Http>::try_from(destination.endpoint())?;
    source_provider
        .request::<_, Value>(
            "anvil_setCode",
            json!([source_contract, "0x600160005260206000f3"]),
        )
        .await?;
    destination_provider
        .request::<_, Value>(
            "anvil_setCode",
            json!([destination_contract, "0x600060005260206000f3"]),
        )
        .await?;
    let database =
        Database::new(&DatabaseConfig::connection_string(&db_url)).await?;
    database
        .upsert_network(
            source.chain_id(),
            "Sepolia fixture",
            &source.endpoint(),
            &source.ws_endpoint(),
        )
        .await?;
    let config = AwsCompatibilityConfig {
        jobs: serde_json::from_value(json!({"staging_roots": {
            "source_chain_id": source.chain_id(),
            "source_contract": source_contract,
            "destination_chain_id": destination.chain_id(),
            "destination_contract": destination_contract,
            "relayer_id": DEFAULT_RELAYER_ID
        }}))?,
        ..Default::default()
    };
    let (_service, _) = ServiceBuilder::default()
        .aws_compatibility(config)
        .build(&destination, &db_url)
        .await?;
    wait_for_job(&database, "staging_roots:%").await?;
    let (call, kind): (Vec<u8>, Value) = sqlx::query_as(
        "SELECT t.data, a.transaction_type FROM transactions t JOIN aws_submissions a ON a.tx_id = t.id WHERE a.caller_id = '@staging-roots'",
    ).fetch_one(&database.pool).await?;
    assert_eq!(&call[..4], &ethers_core::utils::id("receiveRoot(uint256)"));
    assert_eq!(U256::from_big_endian(&call[4..]), U256::one());
    assert_eq!(kind, json!("rootPropagation"));
    Ok(())
}

async fn wait_for_job(database: &Database, name: &str) -> eyre::Result<()> {
    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            let completed: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM aws_job_runs WHERE job_id LIKE $1 AND completed_at IS NOT NULL)",
            ).bind(name).fetch_one(&database.pool).await?;
            if completed {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }).await??;
    Ok(())
}
