//! A job context for jobs tests.

use std::sync::Arc;

use sea_orm::DatabaseConnection;
use service::config::Config;

use crate::jobs::coaching_session_pending_reschedule::Sweep;
use crate::jobs::{Context, Job};

/// A job context over `db` with a plain test config.
pub(crate) fn job_context(db: DatabaseConnection) -> Context {
    job_context_with(db, Config::from_args(["test"]))
}

/// A job context over `db` with `config`.
pub(crate) fn job_context_with(db: DatabaseConnection, config: Config) -> Context {
    Context {
        db: Arc::new(db),
        config,
    }
}

/// Runs one tick of the pending reschedule sweep over `db` under `config`; returns the context
/// it ran in and how many rows it handled of those it tried.
pub(crate) async fn pending_reschedule_tick(
    db: DatabaseConnection,
    config: Config,
) -> (Context, (u64, u64)) {
    let ctx = job_context_with(db, config);
    let outcome = Sweep::from_config(&ctx.config)
        .run(&ctx)
        .await
        .expect("the tick runs");
    (ctx, (outcome.processed, outcome.attempted))
}
