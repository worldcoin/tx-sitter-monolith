use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use crate::app::App;
use crate::db::data::RpcKind;
use crate::types::{JsonRpcVersion, RpcRequest};

pub(crate) async fn run(app: Arc<App>) -> eyre::Result<()> {
    loop {
        let Some(attempt) = app.db.claim_broadcast().await? else {
            tokio::time::sleep(Duration::from_millis(500)).await;
            continue;
        };
        let chain_id = attempt.chain_id as u64;
        let url = app.db.get_network_rpc(chain_id, RpcKind::Http).await?;
        let request = RpcRequest {
            id: 1,
            method: "eth_sendRawTransaction".to_owned(),
            params: json!([format!("0x{}", hex::encode(&attempt.raw))]),
            jsonrpc: JsonRpcVersion::V2,
        };
        let result = crate::server::forward_rpc(
            &app.rpc_client,
            &url,
            chain_id,
            &request,
        )
        .await;
        let accepted = result.as_ref().is_ok_and(|response| {
            response["jsonrpc"] == "2.0"
                && response["id"] == request.id
                && (response["result"]
                    .as_str()
                    .and_then(|hash| hash.parse().ok())
                    == Some(attempt.hash.0)
                    || response["error"]["message"].as_str().is_some_and(
                        |message| {
                            message.eq_ignore_ascii_case("already known")
                                || message
                                    .eq_ignore_ascii_case("already imported")
                        },
                    ))
        });
        if accepted {
            app.db.record_broadcast(&attempt).await?;
        } else {
            metrics::counter!("transaction_dispatch_failures").increment(1);
            tracing::warn!(chain_id, tx_id = attempt.tx_id, hash = %attempt.hash.0, "Transaction dispatch did not receive confirmation");
        }
    }
}
