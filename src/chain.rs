use std::future::Future;
use std::time::Duration;

use ethers_core::abi::{self, ParamType, Token};
use ethers_core::types::{Address, TransactionRequest, U256};
use ethers_providers::{Http, Middleware, Provider};
use eyre::Context;

pub(crate) const RPC_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const GAS_ORACLE: Address = ethers_core::types::H160([
    0x42, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x0f,
]);

pub(crate) async fn rpc<T, E>(
    operation: &'static str,
    request: impl Future<Output = Result<T, E>>,
) -> eyre::Result<T> {
    tokio::time::timeout(RPC_TIMEOUT, request)
        .await
        .map_err(|_| eyre::eyre!("{operation} timed out"))?
        .map_err(|_| eyre::eyre!("{operation} failed"))
}

pub(crate) fn calldata(signature: &str, arguments: &[Token]) -> Vec<u8> {
    let mut output = ethers_core::utils::id(signature).to_vec();
    output.extend(abi::encode(arguments));
    output
}

pub(crate) async fn contract_call(
    provider: &Provider<Http>,
    to: Address,
    signature: &str,
    arguments: &[Token],
    output: &[ParamType],
) -> eyre::Result<Vec<Token>> {
    let tx = TransactionRequest::new()
        .to(to)
        .data(calldata(signature, arguments))
        .into();
    let response =
        rpc("Reading contract state", provider.call(&tx, None)).await?;
    abi::decode(output, &response).wrap_err("Decoding contract state")
}

pub(crate) async fn contract_uint(
    provider: &Provider<Http>,
    to: Address,
    signature: &str,
    args: &[Token],
) -> eyre::Result<U256> {
    let values =
        contract_call(provider, to, signature, args, &[ParamType::Uint(256)])
            .await?;
    values
        .into_iter()
        .next()
        .and_then(Token::into_uint)
        .ok_or_else(|| eyre::eyre!("Expected a uint256 contract result"))
}
