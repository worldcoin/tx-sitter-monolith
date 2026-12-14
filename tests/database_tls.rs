use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tx_sitter::config::DatabaseConfig;
use tx_sitter::db::Database;

#[tokio::test]
async fn verify_ca_starts_the_tls_handshake() -> eyre::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let config = DatabaseConfig::connection_string(format!(
        "postgres://postgres@{address}/postgres?sslmode=verify-ca"
    ));

    let accept_tls = async {
        let (mut socket, _) = listener.accept().await?;
        let mut request = [0; 8];
        socket.read_exact(&mut request).await?;
        assert_eq!(request, [0, 0, 0, 8, 4, 210, 22, 47]);
        socket.write_all(b"S").await?;

        // A ClientHello proves SQLx constructed the verify-ca verifier. Close
        // this fixture connection once the client reaches the TLS handshake.
        const TLS_HANDSHAKE: u8 = 22;
        assert_eq!(socket.read_u8().await?, TLS_HANDSHAKE);
        Ok::<(), std::io::Error>(())
    };

    let (database, handshake) =
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(Database::new(&config), accept_tls)
        })
        .await?;
    handshake?;
    assert!(database.is_err());

    Ok(())
}
