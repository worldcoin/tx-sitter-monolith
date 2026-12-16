use tokio::signal::unix::{signal, SignalKind};

pub async fn await_shutdown_signal() -> eyre::Result<()> {
    let mut sigint = signal(SignalKind::interrupt())?;
    let mut sigterm = signal(SignalKind::terminate())?;

    tokio::select! {
        _ = sigint.recv() => { tracing::info!("SIGINT received, shutting down"); }
        _ = sigterm.recv() => { tracing::info!("SIGTERM received, shutting down"); }
    };

    Ok(())
}
