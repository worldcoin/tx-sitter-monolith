use std::path::PathBuf;

use clap::Parser;
use telemetry_batteries::{
    MetricsBackend, MetricsConfig, StatsdConfig, TelemetryConfig,
    TelemetryPreset,
};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tx_sitter::config::load_config;
use tx_sitter::service::Service;
use tx_sitter::shutdown::spawn_await_shutdown_task;

#[derive(Parser)]
#[command(author, version, about)]
#[clap(rename_all = "kebab-case")]
struct Args {
    #[clap(short, long)]
    #[cfg_attr(
        feature = "default-config",
        clap(default_value = "config.toml")
    )]
    config: Vec<PathBuf>,

    #[clap(short, long)]
    env_file: Vec<PathBuf>,

    /// Installs color-eyre hooks for better messages
    ///
    /// Useful for local testing and debugging
    /// Not very useful for production deployments
    #[clap(short = 'E', long, env)]
    color_eyre: bool,
}

#[tokio::main]
async fn main() -> eyre::Result<()> {
    let args = Args::parse();

    dotenvy::dotenv().ok();
    for path in &args.env_file {
        dotenvy::from_path(path)?;
    }

    // Reparse the args to account for newly loaded env vars
    let args = Args::parse();

    if args.color_eyre {
        color_eyre::install()?;
    }

    let config = load_config(args.config.iter().map(PathBuf::as_ref))?;

    let _telemetry_guard = if let Some(telemetry) = &config.service.telemetry {
        let metrics = telemetry
            .metrics
            .as_ref()
            .map(|config| MetricsConfig {
                backend: MetricsBackend::Statsd,
                statsd: StatsdConfig {
                    host: config.host.clone(),
                    port: config.port,
                    prefix: Some(config.prefix.clone()),
                    queue_size: config.queue_size,
                    buffer_size: config.buffer_size,
                    ..Default::default()
                },
                ..Default::default()
            })
            .unwrap_or_default();

        Some(telemetry_batteries::init_with_config(TelemetryConfig {
            preset: TelemetryPreset::Datadog,
            service_name: Some(telemetry.service_name.clone()),
            datadog_endpoint: telemetry.traces_endpoint.clone(),
            metrics,
            ..Default::default()
        })?)
    } else {
        tracing_subscriber::registry()
            .with(tracing_subscriber::fmt::layer().pretty().compact())
            .with(tracing_subscriber::EnvFilter::from_default_env())
            .with(tracing_error::ErrorLayer::default())
            .init();

        None
    };

    spawn_await_shutdown_task();

    tracing::info!("Starting service");
    let service = Service::new(config).await?;
    service.wait().await?;

    Ok(())
}
