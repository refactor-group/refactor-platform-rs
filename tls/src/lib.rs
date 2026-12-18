//! rustls setup shared by every outbound HTTPS client.
//!
//! Installs aws-lc-rs as the process-wide rustls provider so that clients offer the
//! hybrid post-quantum key exchange X25519MLKEM768 first.

use std::fmt;
use std::sync::OnceLock;

use rustls::crypto::{aws_lc_rs, CryptoProvider};
use rustls::NamedGroup;

/// The process-wide rustls provider does not offer X25519MLKEM768 first.
///
/// Happens when another provider (such as ring) was installed before this crate's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Error {
    /// The key exchange the installed provider offers first, if any.
    pub preferred: Option<NamedGroup>,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "rustls provider offers {:?} first, not X25519MLKEM768",
            self.preferred
        )
    }
}

impl std::error::Error for Error {}

/// Installs aws-lc-rs as the process-wide rustls provider and checks that it offers
/// X25519MLKEM768 first.
///
/// Runs once per process; later calls return the first result. Binaries call this at
/// the top of `main` so a conflicting provider fails at startup.
pub fn install_crypto_provider() -> Result<(), Error> {
    static INSTALLED: OnceLock<Result<(), Error>> = OnceLock::new();

    *INSTALLED.get_or_init(|| {
        // Err means a provider was already installed; the check below decides.
        let _ = aws_lc_rs::default_provider().install_default();

        let preferred = CryptoProvider::get_default()
            .and_then(|provider| provider.kx_groups.first())
            .map(|group| group.name());

        match preferred {
            Some(NamedGroup::X25519MLKEM768) => Ok(()),
            _ => Err(Error { preferred }),
        }
    })
}

/// A rustls-backed `reqwest` builder that offers X25519MLKEM768 first.
///
/// The only sanctioned way to build a `reqwest::Client` in this workspace.
///
/// # Panics
///
/// If [`install_crypto_provider`] fails, meaning another provider was installed first.
#[expect(
    clippy::disallowed_methods,
    reason = "the one place a reqwest builder is made"
)]
pub fn http_client_builder() -> reqwest::ClientBuilder {
    if let Err(err) = install_crypto_provider() {
        panic!("{err}");
    }
    reqwest::Client::builder().use_rustls_tls()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rustls::server::Acceptor;
    use tokio::net::TcpListener;
    use tokio::time::timeout;
    use tokio_rustls::LazyConfigAcceptor;

    use super::*;

    #[tokio::test]
    async fn http_client_offers_hybrid_post_quantum_key_exchange_first() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let handshake = LazyConfigAcceptor::new(Acceptor::default(), stream)
                .await
                .unwrap();
            handshake
                .client_hello()
                .named_groups()
                .and_then(|groups| groups.first().copied())
        });

        // The server drops the connection after reading the ClientHello.
        let client = http_client_builder().build().unwrap();
        let request =
            tokio::spawn(async move { client.get(format!("https://{addr}/")).send().await });

        let preferred = timeout(Duration::from_secs(10), server)
            .await
            .expect("ClientHello arrives within 10s")
            .unwrap();
        request.abort();

        assert_eq!(preferred, Some(NamedGroup::X25519MLKEM768));
    }
}
