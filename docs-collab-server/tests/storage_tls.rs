//! PostgresStorage database TLS: the pool offers post-quantum key exchange first.

use std::time::Duration;

use docs_collab_server::storage::PostgresStorage;
use rustls::server::Acceptor;
use rustls::NamedGroup;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_rustls::LazyConfigAcceptor;

/// Postgres SSLRequest: length 8, request code 80877103.
const SSL_REQUEST: [u8; 8] = [0, 0, 0, 8, 4, 210, 22, 47];

#[tokio::test]
async fn postgres_storage_offers_hybrid_post_quantum_key_exchange_first() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    // Accepts the SSLRequest, then reads the ClientHello and drops the connection.
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = [0u8; 8];
        stream.read_exact(&mut request).await.unwrap();
        assert_eq!(request, SSL_REQUEST);
        stream.write_all(b"S").await.unwrap();
        let handshake = LazyConfigAcceptor::new(Acceptor::default(), stream)
            .await
            .unwrap();
        handshake
            .client_hello()
            .named_groups()
            .and_then(|groups| groups.first().copied())
    });

    let url = format!("postgres://collab:collab@{addr}/collab?sslmode=require");
    let client =
        tokio::spawn(async move { PostgresStorage::connect(&url, "refactor_platform").await });

    let preferred = timeout(Duration::from_secs(10), server)
        .await
        .expect("ClientHello arrives within 10s")
        .unwrap();
    client.abort();

    assert_eq!(preferred, Some(NamedGroup::X25519MLKEM768));
}
