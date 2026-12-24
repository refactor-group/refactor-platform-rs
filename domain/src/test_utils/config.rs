//! Configs for tests.

use mockito::{Matcher, Server, ServerGuard};
use service::config::Config;

/// Enough to compose an email, and no provider to send it.
pub(crate) fn composing() -> Config {
    composing_with(&[])
}

/// [`composing`] with the flags in `extra`.
pub(crate) fn composing_with(extra: &[&str]) -> Config {
    Config::from_args(
        ["test", "--frontend-base-url=https://app.example.com"]
            .into_iter()
            .chain(extra.iter().copied()),
    )
}

/// A Tiptap that accepts every document call, and [`composing`] sending it there.
pub(crate) async fn tiptap() -> (ServerGuard, Config) {
    let mut server = Server::new_async().await;
    for method in ["POST", "DELETE"] {
        server
            .mock(method, Matcher::Regex("^/api/documents/".to_string()))
            .with_status(200)
            .create_async()
            .await;
    }
    let config = composing_with(&[
        "--tiptap-auth-key=test-auth-key",
        &format!("--tiptap-url={}", server.url()),
    ]);
    (server, config)
}
