//! Configs for tests.

use service::config::Config;

/// Enough to compose an email, and no provider to send it.
pub(crate) fn composing() -> Config {
    Config::from_args(["test", "--frontend-base-url=https://app.example.com"])
}
