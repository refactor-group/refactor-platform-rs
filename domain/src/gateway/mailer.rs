//! Chooses the email provider: the one place that knows which provider sends outbox email.

use std::sync::Arc;

use log::warn;
use service::config::Config;

use crate::email_outbox::Mailer;
use crate::error::{DomainErrorKind, Error, InternalErrorKind};
use crate::gateway::resend;

/// Whether `config` names an email provider, so email written to the outbox can leave.
fn is_configured(config: &Config) -> bool {
    config.resend_api_key().is_some()
}

/// A config error when `config` names no email provider, so email written to the outbox could
/// never leave.
pub fn ensure_configured(config: &Config) -> Result<(), Error> {
    is_configured(config).then_some(()).ok_or_else(|| {
        warn!("No email provider is configured");
        Error {
            source: None,
            error_kind: DomainErrorKind::Internal(InternalErrorKind::Config),
        }
    })
}

/// The configured email provider, `None` when none is configured, or why it failed to build.
pub async fn from_config(config: &Config) -> Result<Option<Arc<dyn Mailer>>, Error> {
    if !is_configured(config) {
        return Ok(None);
    }
    resend::Client::new(config)
        .await
        .map(|client| Some(Arc::new(client) as Arc<dyn Mailer>))
}

/// The configured email provider, or `None` when none is configured or it failed to build,
/// which is logged.
pub async fn configured(config: &Config) -> Option<Arc<dyn Mailer>> {
    from_config(config)
        .await
        .inspect_err(|e| warn!("The email provider failed to build: {e:?}"))
        .ok()
        .flatten()
}
