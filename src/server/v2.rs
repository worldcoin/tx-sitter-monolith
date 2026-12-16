use std::sync::Arc;
use std::time::Duration;

use ethers_core::types::{Address, H256, U256};
use poem::error::ReadBodyError;
use poem::http::{header, StatusCode};
use poem::web::{Data, Json};
use poem::{handler, post, Body, IntoResponse, Request, Response, Route};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::app::App;
use crate::config::{AwsCompatibilityConfig, CallerConfig};
use crate::db::data::RpcKind;
use crate::relayers::{self, Command, CommandError};
use crate::transactions::{
    Network, Status, Submission, SubmitError, Target, TransactionType,
};
use crate::types::{RpcRequest, TransactionPriority};

const MAX_BODY_BYTES: usize = 512 * 1024;
// Allow room for the rest of the EventBridge entry after escaping the metadata string.
const MAX_ENCODED_METADATA_BYTES: usize = 240 * 1024;

pub(super) fn routes() -> Route {
    Route::new()
        .at("/api/send", post(send))
        .at("/api/transaction", post(transaction))
        .at("/api/rpc", post(rpc))
        .at("/admin/relayer-operations", post(admin))
}

struct ApiError {
    status: StatusCode,
    id: &'static str,
    message: &'static str,
}

impl ApiError {
    fn new(
        status: StatusCode,
        id: &'static str,
        message: &'static str,
    ) -> Self {
        Self {
            status,
            id,
            message,
        }
    }

    fn invalid(message: &'static str) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid_request", message)
    }

    fn denied() -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            "scope_denied",
            "The operation is outside the caller's scope",
        )
    }

    fn unavailable() -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "The operation is temporarily unavailable",
        )
    }

    fn not_found() -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", "Transaction not found")
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(json!({ "errorId": self.id, "errorMessage": self.message })),
        )
            .into_response()
    }
}

impl From<ApiError> for poem::Error {
    fn from(error: ApiError) -> Self {
        Self::from_response(error.into_response())
    }
}

fn caller<'a>(
    request: &Request,
    app: &'a App,
) -> Result<(&'a AwsCompatibilityConfig, &'a str, &'a CallerConfig), ApiError> {
    let compatibility = app
        .config
        .aws_compatibility
        .as_ref()
        .ok_or_else(unauthorized)?;
    let token = bearer_token(request)?;
    let (id, scope) =
        compatibility.authenticate(token).ok_or_else(unauthorized)?;
    Ok((compatibility, id, scope))
}

fn unauthorized() -> ApiError {
    ApiError::new(
        StatusCode::UNAUTHORIZED,
        "unauthorized",
        "Valid bearer credentials are required",
    )
}

fn bearer_token(request: &Request) -> Result<&str, ApiError> {
    request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split_once(' '))
        .filter(|(scheme, token)| {
            scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()
        })
        .map(|(_, token)| token)
        .ok_or_else(unauthorized)
}

#[handler]
async fn admin(
    request: &Request,
    Data(app): Data<&Arc<App>>,
    body: Body,
) -> Result<Json<Value>, ApiError> {
    let config = app
        .config
        .aws_compatibility
        .as_ref()
        .ok_or_else(unauthorized)?;
    let (operator, scope) = config
        .authenticate_operator(bearer_token(request)?)
        .ok_or_else(unauthorized)?;
    let command: Command = parse_body(body).await?;
    if !command.allowed(scope) {
        return Err(ApiError::denied());
    }
    let key = request
        .headers()
        .get("Idempotency-Key")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty() && value.len() <= 255)
        .ok_or_else(|| {
            ApiError::invalid("An Idempotency-Key header is required")
        })?;
    let result = tokio::time::timeout(
        Duration::from_secs(30),
        relayers::execute(app, config, operator, key, command),
    )
    .await
    .map_err(|_| ApiError::unavailable())?;
    result.map(Json).map_err(|error| match error {
        CommandError::Invalid(message) => ApiError::invalid(message),
        CommandError::NotFound => ApiError::new(
            StatusCode::NOT_FOUND,
            "not_found",
            "Relayer not found",
        ),
        CommandError::Conflict => ApiError::new(
            StatusCode::CONFLICT,
            "idempotency_conflict",
            "Command has different parameters",
        ),
        CommandError::Unsafe(message) => {
            ApiError::new(StatusCode::CONFLICT, "unsafe_operation", message)
        }
        CommandError::Pending => ApiError::new(
            StatusCode::CONFLICT,
            "command_pending",
            "Command is pending reconciliation",
        ),
        CommandError::Failed(_) => {
            tracing::warn!(operator, "Relayer operation failed");
            ApiError::unavailable()
        }
    })
}

async fn parse_body<T: DeserializeOwned>(body: Body) -> Result<T, ApiError> {
    let bytes = tokio::time::timeout(
        Duration::from_secs(10),
        body.into_bytes_limit(MAX_BODY_BYTES),
    )
    .await
    .map_err(|_| ApiError::invalid("Request body timed out"))?
    .map_err(|error| match error {
        ReadBodyError::PayloadTooLarge => ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            "Request body exceeds the allowed size",
        ),
        _ => ApiError::invalid("Could not read request body"),
    })?;
    serde_json::from_slice(&bytes)
        .map_err(|_| ApiError::invalid("Invalid request body"))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SendRequest {
    to: Address,
    value: String,
    gas_limit: String,
    #[serde(default)]
    data: String,
    relayer_id: Option<Uuid>,
    relayer_group_id: Option<String>,
    transaction_id: Option<String>,
    priority: Option<TransactionPriority>,
    transaction_type: Option<TransactionType>,
    metadata: Option<String>,
}

fn parse_quantity(value: &str) -> Result<U256, ApiError> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(ApiError::invalid(
            "Value and gasLimit must be decimal strings",
        ));
    }
    U256::from_dec_str(value)
        .map_err(|_| ApiError::invalid("Quantity exceeds the uint256 range"))
}

fn validate_id(id: &str) -> Result<(), ApiError> {
    if id.is_empty() || id.chars().count() > 255 || id.contains('\0') {
        return Err(ApiError::invalid("Invalid transaction ID"));
    }
    Ok(())
}

#[handler]
async fn send(
    request: &Request,
    Data(app): Data<&Arc<App>>,
    body: Body,
) -> Result<Json<Value>, ApiError> {
    let (config, caller_id, scope) = caller(request, app)?;
    let request: SendRequest = parse_body(body).await?;
    let target = match (request.relayer_id, request.relayer_group_id) {
        (Some(id), None) => {
            let id = id.to_string();
            if !scope.send_relayers.contains(&id) {
                return Err(ApiError::denied());
            }
            Target::Relayer(id)
        }
        (None, Some(group))
            if Network::from_group_id(&group).is_some()
                && !group.contains('\0') =>
        {
            if !scope.send_groups.contains(&group) {
                return Err(ApiError::denied());
            }
            Target::Group(group)
        }
        _ => {
            return Err(ApiError::invalid(
                "Specify one relayerId or a valid relayerGroupId",
            ))
        }
    };
    let transaction_type = request.transaction_type.unwrap_or_default();
    if !scope.transaction_types.contains(&transaction_type) {
        return Err(ApiError::denied());
    }
    let id = request
        .transaction_id
        .unwrap_or_else(|| format!("{:#x}", H256::random()));
    validate_id(&id)?;
    let metadata = request.metadata.unwrap_or_default();
    if metadata.contains('\0') {
        return Err(ApiError::invalid(
            "Metadata contains an unsupported null character",
        ));
    }
    if encoded_metadata_size(&metadata)? > MAX_ENCODED_METADATA_BYTES {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            "Metadata exceeds the callback payload limit",
        ));
    }

    let submission = Submission {
        target,
        to: request.to,
        data: hex::decode(
            request.data.strip_prefix("0x").unwrap_or(&request.data),
        )
        .map_err(|_| ApiError::invalid("Calldata must be hexadecimal"))?,
        value: parse_quantity(&request.value)?,
        gas_limit: parse_quantity(&request.gas_limit)?,
        priority: request.priority,
        transaction_type,
        metadata,
    };
    tokio::time::timeout(
        Duration::from_secs(10),
        app.db
            .submit_aws(caller_id, &id, &submission, &config.networks),
    )
    .await
    .map_err(|_| ApiError::unavailable())??;

    Ok(Json(json!({ "jsonrpc": "2.0", "id": 1, "result": id })))
}

fn encoded_metadata_size(metadata: &str) -> Result<usize, ApiError> {
    serde_json::to_vec(metadata)
        .map(|body| body.len())
        .map_err(|_| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "Could not encode metadata",
            )
        })
}

impl From<SubmitError> for ApiError {
    fn from(error: SubmitError) -> Self {
        match error {
            SubmitError::Conflict => Self::new(
                StatusCode::CONFLICT,
                "tx_id_conflict",
                "The transaction ID is already in use",
            ),
            SubmitError::Unavailable => Self::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "relayer_unavailable",
                "No eligible relayer is available",
            ),
            SubmitError::QueueFull => Self::new(
                StatusCode::TOO_MANY_REQUESTS,
                "queue_full",
                "The relayer queue is full",
            ),
            SubmitError::Storage(error) => {
                tracing::warn!(database_code = ?error.as_database_error().and_then(|error| error.code()), "Could not store AWS-compatible submission");
                Self::unavailable()
            }
            SubmitError::Encoding(_) => Self::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "Could not encode submission",
            ),
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "by", rename_all = "camelCase", rename_all_fields = "camelCase")]
enum TransactionQuery {
    TransactionId { transaction_id: String },
    RelayerId { relayer_id: Uuid, status: Status },
}

#[handler]
async fn transaction(
    request: &Request,
    Data(app): Data<&Arc<App>>,
    body: Body,
) -> Result<Json<Value>, ApiError> {
    let (_, caller_id, scope) = caller(request, app)?;
    let query: TransactionQuery = parse_body(body).await?;
    let (id, relayer, status) = match query {
        TransactionQuery::TransactionId { transaction_id } => {
            validate_id(&transaction_id)?;
            (Some(transaction_id), None, None)
        }
        TransactionQuery::RelayerId { relayer_id, status } => {
            let id = relayer_id.to_string();
            if !scope.read_relayers.contains(&id) {
                return Err(ApiError::denied());
            }
            (None, Some(id), Some(status))
        }
    };
    let records = tokio::time::timeout(
        Duration::from_secs(10),
        app.db.read_aws_transactions(
            id.as_deref(),
            relayer.as_deref(),
            status,
            caller_id,
            &scope.read_relayers,
        ),
    )
    .await
    .map_err(|_| ApiError::unavailable())?
    .map_err(|_| {
        tracing::warn!("Failed to query AWS-compatible transaction records");
        ApiError::unavailable()
    })?;
    if id.is_some() && records.is_empty() {
        return Err(ApiError::not_found());
    }
    Ok(Json(json!({ "transactions": records })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RelayerRpcRequest {
    relayer_id: Uuid,
    payload: RpcRequest,
}

#[handler]
async fn rpc(
    request: &Request,
    Data(app): Data<&Arc<App>>,
    body: Body,
) -> Result<Json<Value>, ApiError> {
    let (_, _, scope) = caller(request, app)?;
    let request: RelayerRpcRequest = parse_body(body).await?;
    let relayer_id = request.relayer_id.to_string();
    if !scope.rpc_relayers.contains(&relayer_id)
        || !scope.rpc_methods.contains(&request.payload.method)
    {
        return Err(ApiError::denied());
    }
    let relayer = app
        .db
        .get_relayer(&relayer_id)
        .await
        .map_err(|_| ApiError::unavailable())?
        .ok_or_else(ApiError::unavailable)?;
    let chain_id = relayer.chain_id;
    let url = app
        .db
        .get_network_rpc(chain_id, RpcKind::Http)
        .await
        .map_err(|_| ApiError::unavailable())?;
    let response =
        super::forward_rpc(&app.rpc_client, &url, chain_id, &request.payload)
            .await
            .map_err(|error| match error.status() {
                StatusCode::GATEWAY_TIMEOUT => ApiError::new(
                    StatusCode::GATEWAY_TIMEOUT,
                    "upstream_timeout",
                    "RPC request timed out",
                ),
                _ => upstream_failure(),
            })?;
    if response["jsonrpc"] != "2.0"
        || response["id"].as_i64() != Some(i64::from(request.payload.id))
        || (response.get("result").is_none()
            && !super::is_matching_rpc_error(&response, request.payload.id))
        || (response.get("result").is_some() && response.get("error").is_some())
    {
        return Err(upstream_failure());
    }
    Ok(Json(response))
}

fn upstream_failure() -> ApiError {
    ApiError::new(
        StatusCode::BAD_GATEWAY,
        "upstream_failure",
        "Invalid response from the RPC provider",
    )
}
