use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;

use ethers_core::utils::AnvilInstance;
use tx_sitter::api_key::ApiKey;
use tx_sitter::config::{
    Config, DatabaseConfig, KeysConfig, LocalKeysConfig, Predefined,
    PredefinedNetwork, PredefinedRelayer, ServerConfig, TxSitterConfig,
};
use tx_sitter::service::Service;
use tx_sitter_client::apis::configuration::Configuration;

use super::prelude::{DEFAULT_ANVIL_PRIVATE_KEY, DEFAULT_RELAYER_ID};

pub struct ServiceBuilder {
    aws_compatibility: Option<tx_sitter::config::AwsCompatibilityConfig>,
    escalation_interval: Duration,
    soft_reorg_interval: Duration,
    hard_reorg_interval: Duration,
    max_escalations: usize,
}

impl Default for ServiceBuilder {
    fn default() -> Self {
        Self {
            aws_compatibility: None,
            escalation_interval: Duration::from_secs(5),
            soft_reorg_interval: Duration::from_secs(10),
            hard_reorg_interval: Duration::from_secs(15),
            max_escalations: 100,
        }
    }
}

impl ServiceBuilder {
    pub fn aws_compatibility(
        mut self,
        config: tx_sitter::config::AwsCompatibilityConfig,
    ) -> Self {
        self.aws_compatibility = Some(config);
        self
    }

    pub fn escalation_interval(mut self, interval: Duration) -> Self {
        self.escalation_interval = interval;
        self
    }

    pub fn soft_reorg_interval(mut self, interval: Duration) -> Self {
        self.soft_reorg_interval = interval;
        self
    }

    pub fn hard_reorg_interval(mut self, interval: Duration) -> Self {
        self.hard_reorg_interval = interval;
        self
    }

    pub fn max_escalations(mut self, max: usize) -> Self {
        self.max_escalations = max;
        self
    }

    pub async fn build(
        self,
        anvil: &AnvilInstance,
        db_url: &str,
    ) -> eyre::Result<(Service, Configuration)> {
        let anvil_private_key = hex::encode(DEFAULT_ANVIL_PRIVATE_KEY);
        let chain_id = anvil.chain_id();

        let config = Config {
            service: TxSitterConfig {
                escalation_interval: self.escalation_interval,
                max_escalations: self.max_escalations,
                soft_reorg_interval: self.soft_reorg_interval,
                hard_reorg_interval: self.hard_reorg_interval,
                block_stream_timeout: Duration::from_secs(60),
                telemetry: None,
                predefined: Some(Predefined {
                    network: PredefinedNetwork {
                        chain_id,
                        name: "Anvil".to_string(),
                        http_rpc: anvil.endpoint(),
                        ws_rpc: anvil.ws_endpoint(),
                    },
                    relayer: PredefinedRelayer {
                        name: "Anvil".to_string(),
                        id: DEFAULT_RELAYER_ID.to_string(),
                        key_id: anvil_private_key,
                        chain_id,
                        // TODO: Use this key in tests
                        api_key: ApiKey::random(DEFAULT_RELAYER_ID),
                    },
                }),
            },
            server: ServerConfig {
                host: SocketAddr::V4(SocketAddrV4::new(
                    Ipv4Addr::new(127, 0, 0, 1),
                    0,
                )),
                username: Some("test-admin".to_string().into()),
                password: Some("test-password".to_string().into()),
                server_address: None,
            },
            database: DatabaseConfig::connection_string(db_url),
            keys: KeysConfig::Local(LocalKeysConfig::default()),
            aws_compatibility: self.aws_compatibility,
        };

        let service = Service::new(config).await?;

        // Awaits for estimates to be ready
        let mut are_estimates_ready = false;
        for _ in 0..30 {
            if service.are_estimates_ready_for_chain(chain_id).await {
                are_estimates_ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        if !are_estimates_ready {
            eyre::bail!("Estimates were not ready!");
        }

        let client_config =
            tx_sitter_client::apis::configuration::ConfigurationBuilder::new()
                .base_path(format!("http://{}", service.local_addr()))
                .basic_auth(
                    "test-admin".to_string(),
                    Some("test-password".to_string()),
                )
                .build();

        Ok((service, client_config))
    }
}
