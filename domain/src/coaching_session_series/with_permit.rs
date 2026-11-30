//! Creating, rescheduling, cancelling and re-inviting recurring series. Each function takes the
//! caller's [`SchedulingPermit`], so code outside this crate can't change a series without first
//! proving the caller may. Each refuses (403) a permit for a different relationship than the
//! series', then acts as the permit's user. Each write tells the participants' open pages once
//! it commits.

use sea_orm::DatabaseConnection;
use service::config::Config;

use super::{FollowingReschedule, Model, Rescheduled, Timing};
use crate::coaching_relationship::ensure_permits;
use crate::coaching_relationships::SchedulingPermit;
use crate::coaching_session::publish_sessions_changed;
use crate::coaching_sessions;
use crate::error::Error;
use crate::events::EventPublisher;
use crate::Id;

/// Creates a recurring series and all its sessions in `permit`'s relationship, and emails both
/// participants the series invite.
pub async fn create_with_sessions(
    db: &DatabaseConnection,
    config: &Config,
    event_publisher: &EventPublisher,
    permit: &SchedulingPermit,
    timing: Timing,
) -> Result<(Model, Vec<coaching_sessions::Model>), Error> {
    let (series, sessions) = super::create_with_sessions(
        db,
        config,
        permit.relationship().id,
        permit.user_id(),
        timing.start_at,
        timing.recurrence,
        timing.requested_duration,
    )
    .await?;
    publish_sessions_changed(
        db,
        event_publisher,
        permit.relationship(),
        sessions.iter().map(|session| session.id).collect(),
        vec![series.id],
    )
    .await;
    Ok((series, sessions))
}

/// Changes when the whole `series` recurs: replaces its future sessions with ones on the new
/// schedule and emails both participants the updated invite.
pub async fn reschedule(
    db: &DatabaseConnection,
    config: &Config,
    event_publisher: &EventPublisher,
    permit: &SchedulingPermit,
    series: &Model,
    timing: Timing,
) -> Result<Rescheduled, Error> {
    ensure_permits(permit, series.coaching_relationship_id)?;
    let rescheduled = super::reschedule(
        db,
        config,
        series.id,
        permit.user_id(),
        timing.start_at,
        timing.recurrence,
        timing.requested_duration,
    )
    .await?;
    publish_rescheduled(db, event_publisher, permit, series, &rescheduled).await;
    Ok(rescheduled)
}

/// Moves one session of `series` and every session after it ("this and following"), splitting
/// the series when earlier sessions stay where they are, and emails both participants.
pub async fn reschedule_following(
    db: &DatabaseConnection,
    config: &Config,
    event_publisher: &EventPublisher,
    permit: &SchedulingPermit,
    series: &Model,
    request: FollowingReschedule,
) -> Result<Rescheduled, Error> {
    ensure_permits(permit, series.coaching_relationship_id)?;
    let rescheduled =
        super::reschedule_following(db, config, series.id, permit.user_id(), request).await?;
    publish_rescheduled(db, event_publisher, permit, series, &rescheduled).await;
    Ok(rescheduled)
}

/// Tells the participants which sessions and series a reschedule of `series` touched, the
/// series a split creates included; one that changed nothing tells no one.
async fn publish_rescheduled(
    db: &DatabaseConnection,
    event_publisher: &EventPublisher,
    permit: &SchedulingPermit,
    series: &Model,
    rescheduled: &Rescheduled,
) {
    if !rescheduled.changed {
        return;
    }
    let session_ids: Vec<Id> = rescheduled
        .sessions
        .iter()
        .map(|session| session.id)
        .chain(rescheduled.removed_ids.iter().copied())
        .collect();
    let series_ids = std::iter::once(series.id)
        .chain((rescheduled.series.id != series.id).then_some(rescheduled.series.id))
        .collect();
    publish_sessions_changed(
        db,
        event_publisher,
        permit.relationship(),
        session_ids,
        series_ids,
    )
    .await;
}

/// Cancels `series`: deletes it and its future sessions, keeps past ones, and emails both
/// participants a cancellation.
pub async fn delete_with_future_sessions(
    db: &DatabaseConnection,
    config: &Config,
    event_publisher: &EventPublisher,
    permit: &SchedulingPermit,
    series: &Model,
) -> Result<(), Error> {
    ensure_permits(permit, series.coaching_relationship_id)?;
    let touched = super::delete_with_future_sessions(db, config, series, permit.user_id()).await?;
    publish_sessions_changed(
        db,
        event_publisher,
        permit.relationship(),
        touched,
        vec![series.id],
    )
    .await;
    Ok(())
}

/// Re-sends `series`' calendar invite to both participants.
pub async fn resend_invite(
    db: &DatabaseConnection,
    config: &Config,
    permit: &SchedulingPermit,
    series: &Model,
) -> Result<(), Error> {
    ensure_permits(permit, series.coaching_relationship_id)?;
    super::resend_invite(db, config, series.id).await
}
