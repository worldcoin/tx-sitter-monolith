use ethers_core::types::{Address, H256, U256};
use serde::{Deserialize, Serialize};

use crate::types::TransactionPriority;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Network {
    Ethereum,
    Optimism,
    Worldchain,
}

impl Network {
    pub fn from_chain_id(chain_id: u64) -> Option<Self> {
        match chain_id {
            1 | 11155111 => Some(Self::Ethereum),
            10 | 11155420 => Some(Self::Optimism),
            480 | 4801 => Some(Self::Worldchain),
            _ => None,
        }
    }

    pub(crate) fn from_group_id(group_id: &str) -> Option<Self> {
        let (prefix, name) = group_id.split_once(':')?;
        if name.is_empty() {
            return None;
        }
        match prefix {
            "eth" => Some(Self::Ethereum),
            "op" => Some(Self::Optimism),
            "wc" => Some(Self::Worldchain),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Ethereum => "ethereum",
            Self::Optimism => "optimism",
            Self::Worldchain => "worldchain",
        }
    }
}

#[derive(
    Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize,
)]
#[serde(rename_all = "camelCase")]
pub enum TransactionType {
    #[default]
    All,
    Swap,
    Transfer,
    Drop,
    Grant,
    Funding,
    WalletDeployment,
    RootPropagation,
    Noop,
    Bundle,
    InvitePayout,
    WelcomeGrantTopOff,
    WelcomeGrant,
    OperatorPayout,
    MerchantPayout,
    #[serde(rename = "USDCE_USDC")]
    UsdceUsdc,
    #[serde(rename = "USDCE_SDAI")]
    UsdceSdai,
    #[serde(rename = "USDC_SDAI")]
    UsdcSdai,
    #[serde(rename = "SDAI_USDC")]
    SdaiUsdc,
    #[serde(rename = "SDAI_USDCE")]
    SdaiUsdce,
    MiniappPayment,
    MiniappAction,
    AutomaticRelayerFunding,
    Refund,
    #[serde(rename = "WLD_SWLD")]
    WldSwld,
    #[serde(rename = "SWLD_WLD")]
    SwldWld,
    WalletAddressVerification,
    Grants4First,
    VestingV2,
    ClaimToVault,
    WalletUpgrade,
    MigrationSource,
    MigrationTarget,
    WithdrawFromBridge,
    BankAccountOfframp,
    CrossChainTransfer,
    ChangeWalletOwner,
    EnableSafe4337Module,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Status {
    Queued,
    Pending,
    Mined,
    Finalized,
    Dropped,
}

impl Status {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Pending => "pending",
            Self::Mined => "mined",
            Self::Finalized => "finalized",
            Self::Dropped => "dropped",
        }
    }
}

#[derive(Serialize)]
pub(crate) enum Target {
    Relayer(String),
    Group(String),
}

/// Canonical inputs for the idempotency fingerprint. Keep requested gas and
/// priority overrides here, independently of the defaults applied at admission.
#[derive(Serialize)]
pub(crate) struct Submission {
    pub target: Target,
    pub to: Address,
    pub data: Vec<u8>,
    pub value: U256,
    pub gas_limit: U256,
    pub priority: Option<TransactionPriority>,
    pub transaction_type: TransactionType,
    pub metadata: String,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum SubmitError {
    #[error("The transaction ID is already in use")]
    Conflict,
    #[error("No eligible relayer is available")]
    Unavailable,
    #[error("The relayer queue is full")]
    QueueFull,
    #[error("Transaction storage failed")]
    Storage(#[from] sqlx::Error),
    #[error("The submission could not be encoded")]
    Encoding(#[from] serde_json::Error),
}

#[derive(Serialize)]
pub(crate) struct TransactionRecord {
    pub to: Address,
    pub data: String,
    pub value: U256,
    pub gas_limit: U256,
    pub id: String,
    pub nonce: i64,
    pub tx_hash: H256,
    pub block_mined_at: i64,
    pub pending_tx_hashes: Vec<H256>,
    pub status_network: String,
    pub relayer_id: String,
    pub relayer_name: String,
    pub relayer_address: Address,
    pub initial_max_fee_per_gas: U256,
    pub initial_max_priority_fee_per_gas: U256,
    pub current_max_fee_per_gas: U256,
    pub current_max_priority_fee_per_gas: U256,
    pub created_at: i64,
    pub updated_at: i64,
    pub first_submitted_at: i64,
    pub mined_at: i64,
    pub escalation_count: i64,
    pub reorg: bool,
    pub ttl: i64,
    pub tx_priority: TransactionPriority,
    pub transaction_type: TransactionType,
    pub metadata: String,
}
