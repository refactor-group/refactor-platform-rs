//! Configs for tests.

use mockito::{Matcher, Server, ServerGuard};
use service::config::Config;

/// The flag that lets a config compose an email.
pub(crate) const COMPOSING: &str = "--frontend-base-url=https://app.example.com";

/// Enough to compose an email, and no provider to send it.
pub(crate) fn composing() -> Config {
    composing_with(&[])
}

/// [`composing`] with the flags in `extra`.
pub(crate) fn composing_with(extra: &[&str]) -> Config {
    Config::from_args(["test", COMPOSING].into_iter().chain(extra.iter().copied()))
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
    let config = pointing_at_tiptap_with(&server.url(), &[COMPOSING]);
    (server, config)
}

/// A config with Tiptap at `url`, and nothing else.
pub(crate) fn pointing_at_tiptap(url: &str) -> Config {
    pointing_at_tiptap_with(url, &[])
}

/// [`pointing_at_tiptap`] with the flags in `extra`.
pub(crate) fn pointing_at_tiptap_with(url: &str, extra: &[&str]) -> Config {
    let tiptap_url = format!("--tiptap-url={url}");
    Config::from_args(
        ["test", "--tiptap-auth-key=test-auth-key", &tiptap_url]
            .into_iter()
            .chain(extra.iter().copied()),
    )
}

/// [`composing`], sending email through Resend and reaching Tiptap, both at `url`.
pub(crate) fn sending_to(url: &str) -> Config {
    pointing_at_tiptap_with(
        url,
        &[
            COMPOSING,
            "--resend-api-key=test_api_key",
            &format!("--resend-base-url={url}"),
        ],
    )
}

/// The key a test config encrypts stored meeting tokens with: 32 bytes hex, the shape
/// `encryption::encrypt` expects.
pub(crate) const ENCRYPTION_KEY: &str =
    "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// [`pointing_at_tiptap`] with Google Meet also at `url`, and Google sign-in configured.
pub(crate) fn pointing_at_tiptap_and_meet(url: &str) -> Config {
    pointing_at_tiptap_with(
        url,
        &[
            &format!("--google-meet-api-url={url}"),
            &format!("--encryption-key={ENCRYPTION_KEY}"),
            "--google-client-id=client-id",
            "--google-client-secret=client-secret",
            "--google-redirect-uri=https://app.example.com/oauth/google/callback",
        ],
    )
}
