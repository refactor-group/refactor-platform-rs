//! Binary entrypoint. Initializes logging and hands off to `serve`.

use tracing_subscriber::EnvFilter;

use docs_collab_server::{serve, Config};

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    if let Err(e) = serve(Config::new()).await {
        tracing::error!(error = %e, "docs-collab-server exited with error");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use rustls::crypto::aws_lc_rs::default_provider;
    use rustls::NamedGroup;

    #[test]
    fn default_provider_prefers_hybrid_post_quantum_key_exchange() {
        let preferred = default_provider().kx_groups.first().map(|g| g.name());

        assert_eq!(preferred, Some(NamedGroup::X25519MLKEM768));
    }
}
