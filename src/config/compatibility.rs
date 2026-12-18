use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};
use sha3::{Digest, Sha3_256};
use subtle::ConstantTimeEq;

use crate::jobs::JobConfig;
use crate::relayers::{AdoptRelayer, OperatorAction};
use crate::transactions::{Network, TransactionType};
use crate::types::secret_string::SecretString;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AwsCompatibilityConfig {
    #[serde(default)]
    pub callers: BTreeMap<String, CallerConfig>,
    #[serde(default)]
    pub operators: BTreeMap<String, OperatorConfig>,
    /// Overrides the legacy network label for a nonstandard chain, such as a local test chain.
    #[serde(default)]
    pub networks: BTreeMap<u64, Network>,
    #[serde(default)]
    pub outbox: OutboxConfig,
    #[serde(default)]
    pub jobs: JobConfig,
    #[serde(default)]
    pub adopt_relayers: Vec<AdoptRelayer>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OutboxConfig {
    pub transactions: Option<EventBridgeConfig>,
    pub relayer_stream_arn: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EventBridgeConfig {
    pub bus: String,
    pub detail_type: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CallerConfig {
    pub bearer_tokens: Vec<SecretString>,
    #[serde(default)]
    pub send_relayers: Vec<String>,
    #[serde(default)]
    pub send_groups: Vec<String>,
    #[serde(default)]
    pub read_relayers: Vec<String>,
    #[serde(default)]
    pub rpc_relayers: Vec<String>,
    #[serde(default)]
    pub rpc_methods: Vec<String>,
    #[serde(default)]
    pub transaction_types: Vec<TransactionType>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OperatorConfig {
    pub bearer_tokens: Vec<SecretString>,
    pub actions: Vec<OperatorAction>,
    #[serde(default)]
    pub relayer_ids: Vec<uuid::Uuid>,
    #[serde(default)]
    pub relayer_names: Vec<String>,
    #[serde(default)]
    pub group_ids: Vec<String>,
    #[serde(default)]
    pub all_targets: bool,
}

impl AwsCompatibilityConfig {
    pub(crate) fn validate(&self) -> eyre::Result<()> {
        self.jobs.validate()?;
        let mut ids = HashSet::new();
        let mut addresses = HashSet::new();
        for relayer in &self.adopt_relayers {
            relayer.validate()?;
            if !ids.insert(relayer.id)
                || !addresses.insert((relayer.chain_id, relayer.address))
            {
                eyre::bail!("Duplicate AWS relayer import");
            }
        }
        if self.outbox.transactions.as_ref().is_some_and(|target| {
            target.bus.trim().is_empty() || target.detail_type.trim().is_empty()
        }) || self.outbox.relayer_stream_arn.as_ref().is_some_and(|arn| {
            !arn.starts_with("arn:")
                || !arn.contains(":kinesis:")
                || !arn.contains(":stream/")
        }) {
            eyre::bail!("Invalid AWS compatibility outbox destination");
        }
        let mut credentials = HashSet::new();
        let identities = self
            .callers
            .iter()
            .map(|(name, caller)| (name, &caller.bearer_tokens))
            .chain(
                self.operators
                    .iter()
                    .map(|(name, operator)| (name, &operator.bearer_tokens)),
            );
        for (name, tokens) in identities {
            if name.is_empty() || name.starts_with('@') || tokens.is_empty() {
                eyre::bail!("AWS compatibility callers require a name and a bearer credential");
            }
            for token in tokens {
                if token.is_empty()
                    || token.bytes().any(|byte| byte.is_ascii_whitespace())
                {
                    eyre::bail!("AWS compatibility bearer credentials must be nonempty and contain no whitespace");
                }
                if !credentials.insert(token.expose()) {
                    eyre::bail!(
                        "AWS compatibility bearer credentials must be unique"
                    );
                }
            }
        }
        Ok(())
    }

    pub(crate) fn authenticate(
        &self,
        token: &str,
    ) -> Option<(&str, &CallerConfig)> {
        authenticate(&self.callers, token, |caller| &caller.bearer_tokens)
    }

    pub(crate) fn authenticate_operator(
        &self,
        token: &str,
    ) -> Option<(&str, &OperatorConfig)> {
        authenticate(&self.operators, token, |operator| &operator.bearer_tokens)
    }
}

fn authenticate<'a, T>(
    identities: &'a BTreeMap<String, T>,
    token: &str,
    tokens: impl Fn(&T) -> &[SecretString],
) -> Option<(&'a str, &'a T)> {
    let digest = Sha3_256::digest(token);
    identities.iter().find_map(|(name, identity)| {
        tokens(identity)
            .iter()
            .any(|secret| {
                bool::from(digest.ct_eq(&Sha3_256::digest(secret.expose())))
            })
            .then_some((name.as_str(), identity))
    })
}
