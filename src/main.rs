use std::path::PathBuf;

use clap::Parser;
use eyre::WrapErr;
use telemetry_batteries::{
    MetricsBackend, MetricsConfig, StatsdConfig, TelemetryConfig,
};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tx_sitter::config::load_config;
use tx_sitter::service::Service;
use tx_sitter::shutdown::await_shutdown_signal;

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
            .map(|config| {
                let statsd = StatsdConfig::builder()
                    .host(config.host.clone())
                    .port(config.port)
                    .prefix(config.prefix.clone())
                    .queue_size(config.queue_size)
                    .buffer_size(config.buffer_size)
                    .build();

                MetricsConfig::builder()
                    .backend(MetricsBackend::Statsd)
                    .statsd(statsd)
                    .build()
            })
            .unwrap_or_default();

        let telemetry_config = TelemetryConfig::builder()
            .service_name(telemetry.service_name.clone())
            .maybe_datadog_endpoint(telemetry.traces_endpoint.clone())
            .metrics(metrics)
            .build();

        Some(
            telemetry_batteries::try_init_with_config(telemetry_config)
                .wrap_err("Initializing telemetry")?,
        )
    } else {
        tracing_subscriber::registry()
            .with(tracing_subscriber::fmt::layer().pretty().compact())
            .with(tracing_subscriber::EnvFilter::from_default_env())
            .with(tracing_error::ErrorLayer::default())
            .init();

        None
    };

    tracing::info!("Starting service");
    tokio::select! {
        result = await_shutdown_signal() => result.wrap_err("Waiting for shutdown signal"),
        result = async { Service::new(config).await?.wait().await } => result,
    }
}
