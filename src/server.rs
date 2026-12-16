use std::net::SocketAddr;
use std::sync::Arc;

use ethers_middleware::Middleware;
use ethers_providers::{Http, Provider};
use ethers_signers::Signer;
use eyre::ContextCompat;
use poem::http::StatusCode;
use poem::listener::{Acceptor, Listener, TcpListener};
use poem::middleware::Cors;
use poem::web::{Data, LocalAddr};
use poem::{EndpointExt, IntoResponse, Result, Route};
use poem_openapi::param::{Path, Query};
use poem_openapi::payload::Json;
use poem_openapi::{ApiResponse, OpenApi, OpenApiService, Tags};
use security::BasicAuth;
use serde_json::Value;
use url::Url;

use crate::api_key::ApiKey;
use crate::app::App;
use crate::db::data::RpcKind;
use crate::db::CreateResult;
use crate::service::Service;
use crate::task_runner::TaskRunner;
use crate::types::{
    CreateApiKeyResponse, CreateNetworkRequest, CreateRelayerRequest,
    CreateRelayerResponse, ErrorResponse, GetTxResponse, NetworkResponse,
    RelayerResponse, RelayerUpdateRequest, RpcRequest, SendTxRequest,
    SendTxResponse, TxStatus,
};

mod security;
mod trace_middleware;
mod v2;

#[derive(Tags)]
enum OpenAPITags {
    AdminV1,
    RelayerV1,
    Service,
}

struct AdminApi;

#[OpenApi(prefix_path = "/1/admin/")]
impl AdminApi {
    /// Create Relayer
    #[oai(
        path = "/relayer",
        method = "post",
        operation_id = "create_relayer",
        tag = "OpenAPITags::AdminV1"
    )]
    async fn create_relayer(
        &self,
        basic_auth: BasicAuth,
        Data(app): Data<&Arc<App>>,
        Json(req): Json<CreateRelayerRequest>,
    ) -> Result<Json<CreateRelayerResponse>> {
        basic_auth.validate(app).await?;

        let (key_id, signer) = app.keys_source.new_signer(&req.name).await?;

        let address = signer.address();

        let relayer_id = uuid::Uuid::new_v4();
        let relayer_id = relayer_id.to_string();

        app.db
            .create_relayer(
                &relayer_id,
                &req.name,
                req.chain_id,
                &key_id,
                address,
            )
            .await?;

        Ok(Json(CreateRelayerResponse {
            relayer_id,
            address: address.into(),
        }))
    }

    /// Get Relayers
    #[oai(
        path = "/relayers",
        method = "get",
        operation_id = "get_relayers",
        tag = "OpenAPITags::AdminV1"
    )]
    async fn get_relayers(
        &self,
        basic_auth: BasicAuth,
        Data(app): Data<&Arc<App>>,
    ) -> Result<Json<Vec<RelayerResponse>>> {
        basic_auth.validate(app).await?;

        let relayer_info = app.db.get_relayers().await?;

        Ok(Json(relayer_info.into_iter().map(|v| v.into()).collect()))
    }

    /// Get Relayer
    #[oai(
        path = "/relayer/:relayer_id",
        method = "get",
        operation_id = "get_relayer",
        tag = "OpenAPITags::AdminV1"
    )]
    async fn get_relayer(
        &self,
        basic_auth: BasicAuth,
        Data(app): Data<&Arc<App>>,
        Path(relayer_id): Path<String>,
    ) -> Result<Json<RelayerResponse>> {
        basic_auth.validate(app).await?;

        let relayer_info = app.db.get_relayer(&relayer_id).await?;

        match relayer_info {
            Some(relayer_info) => Ok(Json(relayer_info.into())),
            None => Err(poem::error::Error::from_string(
                "Relayer not found".to_string(),
                StatusCode::NOT_FOUND,
            )),
        }
    }

    /// Update Relayer
    #[oai(
        path = "/relayer/:relayer_id",
        method = "post",
        operation_id = "update_relayer",
        tag = "OpenAPITags::AdminV1"
    )]
    async fn update_relayer(
        &self,
        basic_auth: BasicAuth,
        Data(app): Data<&Arc<App>>,
        Path(relayer_id): Path<String>,
        Json(req): Json<RelayerUpdateRequest>,
    ) -> Result<()> {
        basic_auth.validate(app).await?;

        app.db.update_relayer(&relayer_id, &req).await?;

        Ok(())
    }

    /// Reset Relayer transactions
    ///
    /// Purges unsent transactions, useful for unstucking the relayer
    #[oai(
        path = "/relayer/:relayer_id/reset",
        method = "post",
        operation_id = "reset_relayer",
        tag = "OpenAPITags::AdminV1"
    )]
    async fn purge_unsent_txs(
        &self,
        basic_auth: BasicAuth,
        Data(app): Data<&Arc<App>>,
        Path(relayer_id): Path<String>,
    ) -> Result<()> {
        basic_auth.validate(app).await?;

        app.db.purge_unsent_txs(&relayer_id).await?;

        Ok(())
    }

    /// Create Relayer API Key
    #[oai(
        path = "/relayer/:relayer_id/key",
        method = "post",
        operation_id = "relayer_create_api_key",
        tag = "OpenAPITags::AdminV1"
    )]
    async fn create_relayer_api_key(
        &self,
        basic_auth: BasicAuth,
        Data(app): Data<&Arc<App>>,
        Path(relayer_id): Path<String>,
    ) -> Result<Json<CreateApiKeyResponse>> {
        basic_auth.validate(app).await?;

        let api_key = ApiKey::random(&relayer_id);

        app.db
            .upsert_api_key(&relayer_id, api_key.api_key_secret_hash())
            .await?;

        Ok(Json(CreateApiKeyResponse { api_key }))
    }

    /// Create Network
    #[oai(
        path = "/network/:chain_id",
        method = "post",
        operation_id = "create_network",
        tag = "OpenAPITags::AdminV1"
    )]
    async fn create_network(
        &self,
        basic_auth: BasicAuth,
        Data(app): Data<&Arc<App>>,
        Path(chain_id): Path<u64>,
        Json(network): Json<CreateNetworkRequest>,
    ) -> Result<()> {
        basic_auth.validate(app).await?;

        let http_url: Url = network
            .http_rpc
            .parse::<Url>()
            .map_err(poem::error::BadRequest)?;

        let ws_url: Url = network
            .ws_rpc
            .parse::<Url>()
            .map_err(poem::error::BadRequest)?;

        app.db
            .upsert_network(
                chain_id,
                &network.name,
                http_url.as_str(),
                ws_url.as_str(),
            )
            .await?;

        let task_runner = TaskRunner::new(app.clone());
        Service::spawn_chain_tasks(&task_runner, chain_id)?;

        Ok(())
    }

    /// Get Networks
    #[oai(
        path = "/networks",
        method = "get",
        operation_id = "get_networks",
        tag = "OpenAPITags::AdminV1"
    )]
    async fn list_networks(
        &self,
        basic_auth: BasicAuth,
        Data(app): Data<&Arc<App>>,
    ) -> Result<Json<Vec<NetworkResponse>>> {
        basic_auth.validate(app).await?;

        let networks = app.db.get_networks().await?;

        Ok(Json(networks.into_iter().map(|v| v.into()).collect()))
    }
}

struct RelayerApi;

#[OpenApi(prefix_path = "/1/api/")]
impl RelayerApi {
    /// Send Transaction
    #[oai(
        path = "/:api_token/tx",
        method = "post",
        operation_id = "create_transaction",
        tag = "OpenAPITags::RelayerV1"
    )]
    async fn send_tx(
        &self,
        Data(app): Data<&Arc<App>>,
        Path(api_token): Path<ApiKey>,
        Json(req): Json<SendTxRequest>,
    ) -> Result<Json<SendTxResponse>> {
        api_token.validate(app).await?;

        tracing::info!(?req, "Send tx");

        let tx_id = if let Some(id) = req.tx_id {
            id
        } else {
            uuid::Uuid::new_v4().to_string()
        };

        let relayer = app
            .db
            .get_relayer(api_token.relayer_id())
            .await?
            .context("Missing relayer")?;

        if !relayer.enabled {
            return Err(poem::error::Error::from_string(
                "Relayer is disabled".to_string(),
                StatusCode::FORBIDDEN,
            ));
        }

        let relayer_queued_tx_count = app
            .db
            .get_relayer_pending_txs(api_token.relayer_id())
            .await?;

        if relayer_queued_tx_count > relayer.max_queued_txs as usize {
            return Err(poem::error::Error::from_string(
                "Relayer queue is full".to_string(),
                StatusCode::TOO_MANY_REQUESTS,
            ));
        }

        let relayer_queued_tx_gas_limit_sum = app
            .db
            .get_relayer_pending_txs_gas_limit_sum(api_token.relayer_id())
            .await?;

        let block_fees = app
            .db
            .get_latest_block_fees_by_chain_id(relayer.chain_id)
            .await?;
        if let Some(block_fees) = block_fees {
            let gas_limit = relayer_queued_tx_gas_limit_sum + req.gas_limit.0;
            let estimated_transactions_cost = block_fees.gas_price * gas_limit;

            // TODO: Cache?
            let http_provider: Provider<Http> =
                app.http_provider(relayer.chain_id).await?;

            let balance = http_provider
                .get_balance(relayer.address.0, None)
                .await
                .map_err(|err| {
                    eyre::eyre!("Error checking balance: {}", err)
                })?;

            if balance < estimated_transactions_cost {
                tracing::warn!(
                    relayer_id = relayer.id,
                    relayer_address = %relayer.address,
                    balance = %balance,
                    estimated_transactions_cost = %estimated_transactions_cost,
                    "Relayer funds are insufficient for transaction to be mined"
                );

                return Err(poem::error::Error::from_string(
                    "Relayer funds are insufficient for transaction to be mined.".to_string(),
                    StatusCode::UNPROCESSABLE_ENTITY,
                ));
            }
        }

        let res = app
            .db
            .create_transaction(
                &tx_id,
                req.to.0,
                req.data.as_ref().map(|d| &d.0[..]).unwrap_or(&[]),
                req.value.0,
                req.gas_limit.0,
                req.priority,
                req.blobs,
                api_token.relayer_id(),
            )
            .await?;

        if let CreateResult::CONFLICT = res {
            return Err(poem::error::Error::from_response(
                ErrorResponse::new(
                    StatusCode::CONFLICT,
                    "transaction_already_exists",
                    "Transaction with same id already exists.",
                )
                .into_response(),
            ));
        }

        tracing::info!(
            relayer_id = relayer.id,
            relayer_address = %relayer.address,
            tx_id,
            "Transaction created"
        );

        Ok(Json(SendTxResponse { tx_id }))
    }

    /// Get Transaction
    #[oai(
        path = "/:api_token/tx/:tx_id",
        method = "get",
        operation_id = "get_transaction",
        tag = "OpenAPITags::RelayerV1"
    )]
    async fn get_tx(
        &self,
        Data(app): Data<&Arc<App>>,
        Path(api_token): Path<ApiKey>,
        Path(tx_id): Path<String>,
    ) -> Result<Json<GetTxResponse>> {
        api_token.validate(app).await?;

        let relayer_id = api_token.relayer_id();

        let tx = app
            .db
            .read_relayer_tx(relayer_id, &tx_id)
            .await?
            .ok_or_else(|| {
                poem::error::Error::from_string(
                    "Transaction not found".to_string(),
                    StatusCode::NOT_FOUND,
                )
            })?;

        let get_tx_response = GetTxResponse {
            tx_id: tx.tx_id,
            to: tx.to.into(),
            data: if tx.data.is_empty() {
                None
            } else {
                Some(tx.data.into())
            },
            value: tx.value.into(),
            gas_limit: tx.gas_limit.into(),
            nonce: tx.nonce,
            tx_hash: tx.tx_hash.map(|v| v.into()),
            status: tx.status,
        };

        Ok(Json(get_tx_response))
    }

    /// Get Transactions
    #[oai(
        path = "/:api_token/txs",
        method = "get",
        operation_id = "get_transactions",
        tag = "OpenAPITags::RelayerV1"
    )]
    async fn get_txs(
        &self,
        Data(app): Data<&Arc<App>>,
        Path(api_token): Path<ApiKey>,
        /// Optional tx status to filter by
        Query(status): Query<Option<TxStatus>>,
        /// Fetch unsent txs, overrides the status query
        #[oai(default = "default_false")]
        Query(unsent): Query<bool>,
    ) -> Result<Json<Vec<GetTxResponse>>> {
        api_token.validate(app).await?;

        let txs = if unsent {
            app.db
                .read_relayer_txs(api_token.relayer_id(), Some(None))
                .await?
        } else if let Some(status) = status {
            app.db
                .read_relayer_txs(api_token.relayer_id(), Some(Some(status)))
                .await?
        } else {
            app.db
                .read_relayer_txs(api_token.relayer_id(), None)
                .await?
        };

        let txs = txs
            .into_iter()
            .map(|tx| GetTxResponse {
                tx_id: tx.tx_id,
                to: tx.to.into(),
                data: if tx.data.is_empty() {
                    None
                } else {
                    Some(tx.data.into())
                },
                value: tx.value.into(),
                gas_limit: tx.gas_limit.into(),
                nonce: tx.nonce,
                tx_hash: tx.tx_hash.map(|v| v.into()),
                status: tx.status,
            })
            .collect();

        Ok(Json(txs))
    }

    /// Relayer RPC
    #[oai(
        path = "/:api_token/rpc",
        method = "post",
        operation_id = "call_rpc",
        tag = "OpenAPITags::RelayerV1"
    )]
    async fn relayer_rpc(
        &self,
        Data(app): Data<&Arc<App>>,
        Path(api_token): Path<ApiKey>,
        Json(req): Json<RpcRequest>,
    ) -> Result<Json<Value>> {
        api_token.validate(app).await?;

        let relayer_info = app
            .db
            .get_relayer(api_token.relayer_id())
            .await?
            .context("Missing relayer")?;

        let chain_id = relayer_info.chain_id;
        let url = app.db.get_network_rpc(chain_id, RpcKind::Http).await?;
        let response =
            forward_rpc(&app.rpc_client, &url, chain_id, &req).await?;

        Ok(Json(response))
    }
}

const MAX_RPC_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

pub(crate) async fn forward_rpc(
    client: &reqwest::Client,
    url: &str,
    chain_id: u64,
    request: &RpcRequest,
) -> Result<Value> {
    let mut response = client
        .post(url)
        .json(request)
        .send()
        .await
        .map_err(|error| rpc_transport_error(chain_id, error))?;
    let status = response.status();

    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| rpc_transport_error(chain_id, error))?
    {
        if chunk.len() > MAX_RPC_RESPONSE_BYTES - body.len() {
            tracing::warn!(chain_id, "RPC response exceeded the size limit");
            return Err(poem::Error::from_status(StatusCode::BAD_GATEWAY));
        }
        body.extend_from_slice(&chunk);
    }

    let response: Value = serde_json::from_slice(&body).map_err(|error| {
        tracing::warn!(chain_id, upstream_status = %status, kind = ?error.classify(), "Invalid RPC response JSON");
        poem::Error::from_status(StatusCode::BAD_GATEWAY)
    })?;

    if (status.is_client_error() || status.is_server_error())
        && !is_matching_rpc_error(&response, request.id)
    {
        tracing::warn!(chain_id, upstream_status = %status, "RPC upstream error did not contain a matching JSON-RPC error");
        return Err(poem::Error::from_status(StatusCode::BAD_GATEWAY));
    }

    Ok(response)
}

fn is_matching_rpc_error(response: &Value, request_id: i32) -> bool {
    response["jsonrpc"].as_str() == Some("2.0")
        && response["id"].as_i64() == Some(i64::from(request_id))
        && response["error"]["code"].is_i64()
        && response["error"]["message"].is_string()
        && response.get("result").is_none()
}

fn rpc_transport_error(chain_id: u64, error: reqwest::Error) -> poem::Error {
    let is_timeout = error.is_timeout();
    tracing::warn!(
        chain_id,
        is_timeout,
        is_connect = error.is_connect(),
        "RPC proxy request failed"
    );
    poem::Error::from_status(if is_timeout {
        StatusCode::GATEWAY_TIMEOUT
    } else {
        StatusCode::BAD_GATEWAY
    })
}

fn default_false() -> bool {
    false
}

struct ServiceApi;

#[derive(ApiResponse)]
enum ServiceResponse {
    #[oai(status = 200)]
    Healthy,
}

#[OpenApi]
impl ServiceApi {
    /// Health
    #[oai(
        path = "/health",
        method = "get",
        operation_id = "health",
        tag = "OpenAPITags::Service"
    )]
    async fn health(&self) -> ServiceResponse {
        ServiceResponse::Healthy
    }
}

pub struct ServerHandle {
    pub local_addrs: Vec<LocalAddr>,
    pub server_handle: tokio::task::JoinHandle<eyre::Result<()>>,
}

impl ServerHandle {
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addrs
            .iter()
            .filter_map(|addr| addr.as_socket_addr())
            .next()
            .cloned()
            .expect("Not bound to any address")
    }
}

pub async fn generate_spec_yaml(server_address: Option<&String>) -> String {
    let api_service = create_api_service(server_address);

    api_service.spec_yaml()
}

pub async fn spawn_server(app: Arc<App>) -> eyre::Result<ServerHandle> {
    let api_service =
        create_api_service(app.config.server.server_address.as_ref());

    let router = Route::new()
        .nest("/2", v2::routes())
        .nest("/rapidoc", api_service.rapidoc())
        .nest("/swagger", api_service.swagger_ui())
        .nest("/redoc", api_service.redoc())
        .nest("/schema.json", api_service.spec_endpoint())
        .nest("/schema.yml", api_service.spec_endpoint_yaml())
        .nest("/", api_service)
        .with(trace_middleware::TraceMiddleware)
        .with(Cors::new())
        .data(app.clone());

    let listener = TcpListener::bind(app.config.server.host);
    let acceptor = listener.into_acceptor().await?;

    let local_addrs = acceptor.local_addr();

    let server = poem::Server::new_with_acceptor(acceptor);

    let server_handle = tokio::spawn(async move {
        server.run(router).await?;
        Ok(())
    });

    Ok(ServerHandle {
        local_addrs,
        server_handle,
    })
}

fn create_api_service(
    server_address: Option<&String>,
) -> OpenApiService<(AdminApi, RelayerApi, ServiceApi), ()> {
    let mut api_service = OpenApiService::new(
        (AdminApi, RelayerApi, ServiceApi),
        "Tx Sitter",
        version::version!(),
    )
    .description(include_str!("./server/description.md"));

    if let Some(server_address) = server_address {
        api_service = api_service.server(server_address.clone());
    }

    api_service
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rpc_proxy_forwards_json_and_bounds_upstream_failures() {
        use poem::{endpoint::make, Request, Response};
        use serde_json::json;

        let endpoint = make(|request: Request| async move {
            match request.uri().path() {
                path @ ("/valid" | "/bad-request" | "/server-error"
                | "/wrong-id") => {
                    let status = match path {
                        "/valid" => StatusCode::OK,
                        "/server-error" => StatusCode::SERVICE_UNAVAILABLE,
                        _ => StatusCode::BAD_REQUEST,
                    };
                    let wrong_id = path == "/wrong-id";
                    let request: Value =
                        request.into_body().into_json().await.unwrap();
                    assert_eq!(request["method"], "eth_blockNumber");
                    let id = if wrong_id {
                        json!(2)
                    } else {
                        request["id"].clone()
                    };
                    let response = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {"code": -32000, "message": "RPC error", "data": "0x1234"},
                    });
                    (status, Json(response)).into_response()
                }
                "/upstream-error" => {
                    StatusCode::SERVICE_UNAVAILABLE.into_response()
                }
                "/invalid-json" => "invalid JSON".into_response(),
                path @ ("/at-limit" | "/over-limit") => {
                    let size = MAX_RPC_RESPONSE_BYTES
                        + usize::from(path == "/over-limit");
                    let mut body =
                        br#"{"jsonrpc":"2.0","id":1,"result":"ok"}"#.to_vec();
                    body.resize(size, b' ');
                    Response::builder().body(body)
                }
                "/slow" => std::future::pending().await,
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        });
        let acceptor = TcpListener::bind("127.0.0.1:0")
            .into_acceptor()
            .await
            .unwrap();
        let address = *acceptor.local_addr()[0].as_socket_addr().unwrap();
        let server = tokio::spawn(
            poem::Server::new_with_acceptor(acceptor).run(endpoint),
        );

        let request = RpcRequest {
            id: 1,
            method: "eth_blockNumber".into(),
            params: json!([]),
            jsonrpc: crate::types::JsonRpcVersion::V2,
        };
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap();
        for path in ["valid", "bad-request", "server-error"] {
            let response = forward_rpc(
                &client,
                &format!("http://{address}/{path}"),
                1,
                &request,
            )
            .await
            .unwrap();
            assert_eq!(response["id"], 1);
            assert_eq!(response["error"]["code"], -32000);
            assert_eq!(response["error"]["data"], "0x1234");
        }

        let response = forward_rpc(
            &client,
            &format!("http://{address}/at-limit"),
            1,
            &request,
        )
        .await
        .unwrap();
        assert_eq!(response["result"], "ok");

        for path in ["upstream-error", "invalid-json", "wrong-id", "over-limit"]
        {
            let url =
                format!("http://{address}/{path}?test-credential=placeholder");
            let error =
                forward_rpc(&client, &url, 1, &request).await.unwrap_err();
            assert_eq!(error.status(), StatusCode::BAD_GATEWAY);
            assert!(!format!("{error:?}").contains("test-credential"));
        }

        let fast_timeout = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(100))
            .build()
            .unwrap();
        let error = forward_rpc(
            &fast_timeout,
            &format!("http://{address}/slow"),
            1,
            &request,
        )
        .await
        .unwrap_err();
        assert_eq!(error.status(), StatusCode::GATEWAY_TIMEOUT);
        server.abort();
    }
}
