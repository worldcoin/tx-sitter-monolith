use std::collections::{BTreeMap, HashSet};

use ethers_core::abi::{ParamType, Token};
use ethers_core::types::Address;
use ethers_providers::{Http, Middleware, Provider};
use futures::{stream, StreamExt};
use serde::{Deserialize, Serialize};

use super::{contract_call, contract_uint, rpc, schedule, units};
use crate::app::App;
use crate::task_runner::TaskRunner;
use crate::transactions::Network;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub chain_id: u64,
    pub wallet_name: String,
    pub token: String,
    pub decimals: u8,
    pub address_tag: Option<String>,
    pub check: Check,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Check {
    NativeBalance {
        wallet: Address,
    },
    TokenBalance {
        wallet: Address,
        contract: Address,
    },
    Erc20Allowance {
        owner: Address,
        spender: Address,
        contract: Address,
    },
    SafeAllowance {
        safe: Address,
        delegate: Address,
        module: Address,
        contract: Address,
    },
}

impl Rule {
    fn key(&self) -> String {
        let kind = match self.check {
            Check::NativeBalance { .. } | Check::TokenBalance { .. } => {
                "balance"
            }
            Check::Erc20Allowance { .. } | Check::SafeAllowance { .. } => {
                "allowance"
            }
        };
        format!(
            "{}:{kind}:{}:{}",
            self.chain_id, self.wallet_name, self.token
        )
    }
}

pub(super) fn validate(rules: &[Rule]) -> eyre::Result<()> {
    let mut keys = HashSet::new();
    for rule in rules {
        eyre::ensure!(
            rule.decimals <= 77
                && !rule.wallet_name.trim().is_empty()
                && !rule.token.trim().is_empty()
                && keys.insert(rule.key())
                && Network::from_chain_id(rule.chain_id).is_some(),
            "Invalid or duplicate funding alert rule"
        );
    }
    Ok(())
}

pub(super) fn start(runner: &TaskRunner<App>, rules: &[Rule]) {
    let mut chains = BTreeMap::<_, Vec<_>>::new();
    for rule in rules {
        chains.entry(rule.chain_id).or_default().push(rule.clone());
    }
    for (chain_id, rules) in chains {
        schedule(
            runner,
            "funding_alerts",
            chain_id.to_string(),
            360,
            0,
            move |app, _| {
                let rules = rules.clone();
                async move {
                    let provider =
                        app.http_provider(chain_id).await.map_err(|_| {
                            eyre::eyre!("Loading funding alert RPC failed")
                        })?;
                    let provider = &provider;
                    let mut pending = stream::iter(rules).map(|rule| async move {
                    if let Err(error) = run(provider, &rule).await {
                        tracing::warn!(chain_id, wallet = %rule.wallet_name, token = %rule.token, %error, "Funding alert read failed");
                        return Err(error);
                    }
                    Ok(())
                }).buffer_unordered(4);
                    let mut failed = 0;
                    while let Some(result) = pending.next().await {
                        failed += usize::from(result.is_err());
                    }
                    eyre::ensure!(
                        failed == 0,
                        "{failed} funding alert reads failed"
                    );
                    Ok(())
                }
            },
        );
    }
}

async fn run(provider: &Provider<Http>, rule: &Rule) -> eyre::Result<()> {
    let balance = match rule.check {
        Check::NativeBalance { wallet } => (
            wallet,
            rpc("Reading wallet balance", provider.get_balance(wallet, None))
                .await?,
        ),
        Check::TokenBalance { wallet, contract } => (
            wallet,
            contract_uint(
                provider,
                contract,
                "balanceOf(address)",
                &[Token::Address(wallet)],
            )
            .await?,
        ),
        Check::Erc20Allowance {
            owner,
            spender,
            contract,
        } => {
            let allowance = contract_uint(
                provider,
                contract,
                "allowance(address,address)",
                &[Token::Address(owner), Token::Address(spender)],
            )
            .await?;
            metrics::gauge!("wallet.allowance.gauge", "wallet_name" => rule.wallet_name.clone()).set(units(allowance, rule.decimals).trunc());
            return Ok(());
        }
        Check::SafeAllowance {
            safe,
            delegate,
            module,
            contract,
        } => {
            let mut values = contract_call(
                provider,
                module,
                "getTokenAllowance(address,address,address)",
                &[
                    Token::Address(safe),
                    Token::Address(delegate),
                    Token::Address(contract),
                ],
                &[ParamType::FixedArray(Box::new(ParamType::Uint(256)), 4)],
            )
            .await?;
            let fields = values
                .pop()
                .and_then(Token::into_fixed_array)
                .ok_or_else(|| eyre::eyre!("Invalid Safe allowance result"))?;
            let [Token::Uint(limit), Token::Uint(spent), ..] =
                fields.as_slice()
            else {
                eyre::bail!("Invalid Safe allowance fields");
            };
            let labels = [
                ("wallet_name", rule.wallet_name.clone()),
                ("token", rule.token.clone()),
            ];
            metrics::gauge!("wallet.allowance.gauge", &labels)
                .set(units(*spent, rule.decimals).trunc());
            metrics::gauge!("wallet.remaining_allowance.gauge", &labels).set(
                units(limit.saturating_sub(*spent), rule.decimals).trunc(),
            );
            return Ok(());
        }
    };
    let chain = Network::from_chain_id(rule.chain_id)
        .ok_or_else(|| eyre::eyre!("Funding alert network is unsupported"))?;
    let labels = [
        ("wallet_name", rule.wallet_name.clone()),
        ("token", rule.token.clone()),
        (
            "address",
            rule.address_tag.clone().unwrap_or_else(|| {
                ethers_core::utils::to_checksum(&balance.0, None)
            }),
        ),
        ("chain", chain.as_str().to_owned()),
    ];
    metrics::gauge!("wallet.balances.gauge", &labels)
        .set(units(balance.1, rule.decimals).trunc());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_rules_file_is_valid() -> eyre::Result<()> {
        let settings = config::Config::builder()
            .add_source(config::File::from_str(
                include_str!("../../docs/aws-funding-alerts.toml"),
                config::FileFormat::Toml,
            ))
            .build()?;
        let rules: crate::jobs::JobConfig =
            settings.get("aws_compatibility.jobs")?;
        assert_eq!(rules.funding_alerts.len(), 61);
        validate(&rules.funding_alerts)
    }
}
