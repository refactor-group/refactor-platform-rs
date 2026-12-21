//! Configs for tests.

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
