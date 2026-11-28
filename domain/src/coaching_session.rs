pub(crate) mod recurrence;
pub mod with_permit;

use std::future::Future;

use crate::coaching_relationship::{
    ensure_required_participants_are_members, participant_not_a_member,
};
use crate::coaching_relationships;
use crate::coaching_session_hydration::{
    run_coaching_session_hydration_tasks, CoachingSessionHydrationContext,
};
use crate::coaching_session_image;
use crate::coaching_sessions::Model;
use crate::emails::{
    self, Agenda, Calendar, Cancellation, Reminder, ReminderNotice, SessionNotice,
};
use crate::error::{reason, DomainErrorKind, Error, ExternalErrorKind, InternalErrorKind};
use crate::events::{DomainEvent, EventPublisher};
use crate::gateway::mailer;
use crate::gateway::tiptap::TiptapDocument;
use crate::meeting_provider::{MeetingProperties, Provider};
use crate::oauth_connections;
use crate::organization::ensure_not_archived;
use crate::search::visibility_for;
use crate::{users, Id};
use chrono::{DurationRound, NaiveDateTime, TimeDelta, Utc};
use entity_api::error::EntityApiErrorKind;
use entity_api::{
    coaching_relationship, coaching_session, coaching_session_notice,
    coaching_session_pending_invite,
    coaching_session_pending_reschedule::{self, Completed, Schedule},
    coaching_sessions, mutate, organization, query,
    query::{IntoQueryFilterMap, QuerySort},
};
use log::*;
use sea_orm::{
    ConnectionTrait, DatabaseConnection, DatabaseTransaction, IntoActiveModel, TransactionTrait,
};
use service::config::Config;

pub use entity_api::coaching_session::{
    claim_due_reminders, find_by_id, find_by_ids_with_coaching_relationship, find_by_series_id,
    find_counts_by_month_for_user, find_next_session, find_participant_ids, release_reminder_claim,
    CountByMonth, DueReminder, EnrichedSession, IncludeOptions, NearestWindow, SessionQueryOptions,
};
pub(crate) use entity_api::coaching_session::{
    find_by_user_with_includes, find_nearest_by_user_with_includes,
};
pub use entity_api::coaching_session_display_title::SessionWithDisplayTitle;

use crate::duration::Duration;
pub use recurrence::{expand_recurrence, Frequency, Recurrence, RecurrenceError};

/// Validate a wire-supplied `Option<i16>` duration and return `Option<Duration>`.
/// Out-of-range values propagate through `entity_api::Error` to
/// `DomainErrorKind::Validation` → 422. Lives in domain so the web layer
/// can call it without depending on `entity_api` directly.
pub fn parse_duration_minutes(minutes: Option<i16>) -> Result<Option<Duration>, Error> {
    minutes
        .map(Duration::try_from)
        .transpose()
        .map_err(|out| entity_api::error::Error::from(out).into())
}

/// The sessions `caller` takes part in, filtered and sorted by `options`, with `includes`
/// loaded and any included relationship as `caller` sees it.
pub async fn find_by_user_with_includes_for_caller(
    db: &impl ConnectionTrait,
    caller: &users::Model,
    options: SessionQueryOptions,
    includes: IncludeOptions,
) -> Result<Vec<EnrichedSession>, Error> {
    Ok(
        find_by_user_with_includes(db, &visibility_for(caller), options, includes)
            .await?
            .into_iter()
            .map(|session| session.for_caller(caller))
            .collect(),
    )
}

/// The sessions of `caller`'s relationships nearest the window's center, with `includes`
/// loaded and any included relationship as `caller` sees it.
pub async fn find_nearest_by_user_with_includes_for_caller(
    db: &impl ConnectionTrait,
    caller: &users::Model,
    window: NearestWindow,
    includes: IncludeOptions,
) -> Result<Vec<EnrichedSession>, Error> {
    Ok(
        find_nearest_by_user_with_includes(db, &visibility_for(caller), window, includes)
            .await?
            .into_iter()
            .map(|session| session.for_caller(caller))
            .collect(),
    )
}

/// Wraps the entity_api function to convert `entity_api::Error` into `domain::Error`,
/// keeping the web layer from depending on entity_api error types directly.
pub async fn find_by_id_with_coaching_relationship(
    db: &DatabaseConnection,
    id: Id,
) -> Result<(Model, coaching_relationships::Model), Error> {
    Ok(coaching_session::find_by_id_with_coaching_relationship(db, id).await?)
}

#[derive(Debug, Clone)]
struct SessionDate(NaiveDateTime);

impl SessionDate {
    fn new(date: NaiveDateTime) -> Result<Self, Error> {
        let truncated = date.duration_trunc(TimeDelta::minutes(1)).map_err(|err| {
            warn!("Failed to truncate date_time: {err:?}");
            Error {
                source: Some(Box::new(err)),
                error_kind: DomainErrorKind::Internal(InternalErrorKind::Other(
                    "Failed to truncate date_time".to_string(),
                )),
            }
        })?;
        Ok(Self(truncated))
    }

    fn into_inner(self) -> NaiveDateTime {
        self.0
    }
}

/// Creates a standalone session scheduled by `acting_user_id`. Any scheduler or link creator
/// on `coaching_session_model` is ignored.
pub(crate) async fn create(
    db: &DatabaseConnection,
    config: &Config,
    event_publisher: &EventPublisher,
    mut coaching_session_model: Model,
    acting_user_id: Id,
    requested_duration: Option<Duration>,
) -> Result<Model, Error> {
    let coaching_relationship =
        coaching_relationship::find_by_id(db, coaching_session_model.coaching_relationship_id)
            .await?;
    let organization = organization::find_by_id(db, coaching_relationship.organization_id).await?;
    ensure_not_archived(&organization)?;
    let member_ids = coaching_relationship::notify_member_ids(db, &coaching_relationship).await?;
    ensure_required_participants_are_members(&coaching_relationship, &member_ids)?;
    let owner_id = coaching_relationship.schedule_owner_id(acting_user_id);

    coaching_session_model.date = SessionDate::new(coaching_session_model.date)?.into_inner();
    // A link the request carries was set by hand; one attached below comes from a connected account.
    coaching_session_model.meeting_url_created_by_user_id = coaching_session_model
        .meeting_url
        .as_ref()
        .map(|_| acting_user_id);

    let document_name = generate_document_name(
        &organization.slug,
        &coaching_relationship.slug,
        Id::new_v4(),
    );
    info!("Attempting to create Tiptap document with name: {document_name}");
    coaching_session_model.collab_document_name = Some(document_name.clone());
    coaching_session_model.hydrated_at = Some(chrono::Utc::now().into());

    let accounts = member_meeting_account_ids(&coaching_relationship, acting_user_id, &member_ids);
    if coaching_session_model.provider.is_none() && coaching_session_model.meeting_url.is_none() {
        coaching_session_model.provider = other_account_provider(db, owner_id, &accounts).await?;
    }
    maybe_attach_meeting_url(
        db,
        config,
        &mut coaching_session_model,
        &coaching_relationship,
        acting_user_id,
        &accounts,
    )
    .await?;

    // Loaded outside the transaction: a failed read there would abort it, and the commit
    // would roll the create back while this call reported success.
    let notice = SessionNotice::scheduled(
        db,
        config,
        &coaching_relationship,
        &organization,
        &member_ids,
        &coaching_session_model,
    )
    .await;

    let tiptap = TiptapDocument::new(config).await?;
    if let Err(e) = tiptap.create(&document_name).await {
        // A create that timed out may still have made the document, and a retry names a
        // new one, so nothing else would ever remove it.
        discard_document(&tiptap, &document_name, "a failed create").await;
        return Err(e);
    }

    // Wrap all DB writes in a transaction so the session and its goal links
    // succeed or fail atomically. If the transaction fails, compensate by
    // deleting the Tiptap document we just created.
    let txn = db.begin().await.map_err(entity_api::error::Error::from)?;
    let result: Result<(Model, Vec<DomainEvent>), Error> = async {
        let session = coaching_session::create(
            &txn,
            coaching_session_model,
            owner_id,
            acting_user_id,
            requested_duration,
        )
        .await?;
        stamp_inserted_notice(&txn, &coaching_relationship, std::slice::from_ref(&session)).await?;

        let ctx = CoachingSessionHydrationContext {
            txn: &txn,
            session: &session,
            relationship: &coaching_relationship,
            member_ids: &member_ids,
        };
        let hydrated = run_coaching_session_hydration_tasks(&ctx).await?;
        if let Some(notice) = &notice {
            let agenda = Agenda::carried(&hydrated);
            let scheduled = notice.scheduled_by(&session, acting_user_id);
            notice
                .enqueue(&txn, &session, &Calendar::Invite(&agenda), scheduled)
                .await?;
        }

        txn.commit().await.map_err(entity_api::error::Error::from)?;
        Ok((session, hydrated.events))
    }
    .await;

    // Publish after commit so subscribers never refetch against goal links
    // that a rolled-back transaction never persisted.
    match result {
        Ok((session, events)) => {
            publish_events(event_publisher, events).await;
            Ok(session)
        }
        Err(e) => {
            discard_document(&tiptap, &document_name, "a DB error").await;
            Err(e)
        }
    }
}

/// Best-effort delete of a document the session it was made for will never use.
async fn discard_document(tiptap: &TiptapDocument, document_name: &str, after: &str) {
    if let Err(err) = tiptap.delete(document_name).await {
        warn!("Failed to clean up Tiptap document '{document_name}' after {after}: {err}");
    }
}

/// Bulk-creates a series of coaching sessions. Provider is intentionally not
/// captured here — every row's `provider` stays NULL until [`ensure_hydrated`]
/// fills it in on first read, using the then-current OAuth connection of the
/// session's schedule owner. A missing duration takes `owner_id`'s default.
///
/// Every materialized recurring session belongs to a parent
/// `coaching_session_series` row (`series_id`); the [`crate::coaching_session_series`]
/// orchestration module is the only call-site that should reach this helper
/// directly.
pub(crate) async fn bulk_create_recurring(
    db: &impl sea_orm::ConnectionTrait,
    coaching_relationship_id: Id,
    owner_id: Id,
    scheduled_by: Id,
    series_id: Id,
    dates: Vec<NaiveDateTime>,
    requested_duration: Option<Duration>,
) -> Result<Vec<Model>, Error> {
    Ok(coaching_session::bulk_create_recurring(
        db,
        coaching_relationship_id,
        owner_id,
        scheduled_by,
        series_id,
        truncated(dates)?,
        requested_duration,
    )
    .await?)
}

/// Stamps both participants' notice on just-inserted `sessions`, each at its own `created_at`.
pub(crate) async fn stamp_inserted_notice(
    db: &impl ConnectionTrait,
    relationship: &coaching_relationships::Model,
    sessions: &[Model],
) -> Result<(), Error> {
    let notices: Vec<_> = sessions
        .iter()
        .map(|session| (session.id, session.created_at))
        .collect();
    Ok(coaching_session_notice::stamp_many(
        db,
        &notices,
        &[relationship.coach_id, relationship.coachee_id],
    )
    .await?)
}

/// The original start of every occurrence a published series rule produces, truncated as
/// [`bulk_create_recurring`] stores them, so they compare equal to `ical_recurrence_id`.
pub(crate) fn series_slots(
    start_at: NaiveDateTime,
    recurrence: &Recurrence,
    zone: chrono_tz::Tz,
) -> Result<Vec<NaiveDateTime>, Error> {
    truncated(recurrence::expand_published(start_at, recurrence, zone)?)
}

/// The slots of a rule about to be published, validated as a new rule and truncated as
/// [`bulk_create_recurring`] stores them.
pub(crate) fn publishable_slots(
    start_at: NaiveDateTime,
    recurrence: &Recurrence,
    zone: chrono_tz::Tz,
) -> Result<Vec<NaiveDateTime>, Error> {
    truncated(expand_recurrence(start_at, recurrence, zone)?)
}

/// Session dates as they are stored: truncated to the minute.
fn truncated(dates: Vec<NaiveDateTime>) -> Result<Vec<NaiveDateTime>, Error> {
    dates
        .into_iter()
        .map(|d| SessionDate::new(d).map(SessionDate::into_inner))
        .collect()
}

/// Runs deferred side-effects (Tiptap doc, meeting URL, in-progress-goal links)
/// on first read, stamping `hydrated_at` so subsequent reads short-circuit.
///
/// Provider is resolved at hydration time from the most-recently-updated OAuth
/// connection of the first account in the relationship's meeting accounts, among
/// participants still in its organization, that has one, rather than at session-create time.
/// For recurring series created via [`bulk_create_recurring`], this means changing or reconnecting providers
/// between bulk-create and first read will change which provider the session
/// uses. This is the intended behavior: recurring sessions defer the choice
/// until someone actually opens them.
pub async fn ensure_hydrated(
    db: &DatabaseConnection,
    config: &Config,
    event_publisher: &EventPublisher,
    session: Model,
) -> Result<Model, Error> {
    if session.hydrated_at.is_some() {
        return Ok(session);
    }

    let session_id = session.id;
    let txn = db.begin().await.map_err(entity_api::error::Error::from)?;

    coaching_session::acquire_advisory_lock(&txn, session_id).await?;

    let mut session = coaching_session::find_by_id(&txn, session_id).await?;
    if session.hydrated_at.is_some() {
        txn.commit().await.map_err(entity_api::error::Error::from)?;
        return Ok(session);
    }

    // Read-only lookups on rows; running them on `db` rather than
    // `&txn` is intentional — the txn is only needed to scope the
    // advisory lock and the final UPDATE.
    let coaching_relationship =
        coaching_relationship::find_by_id(db, session.coaching_relationship_id).await?;
    let organization = organization::find_by_id(db, coaching_relationship.organization_id).await?;

    // Derive the name from the immutable session id so a retried hydration
    // (after a prior attempt failed post-create) reuses the same document
    // instead of orphaning one and minting another.
    let document_name =
        generate_document_name(&organization.slug, &coaching_relationship.slug, session_id);
    let tiptap = TiptapDocument::new(config).await?;

    // Read once on the txn: it picks the link's account and decides who is notified.
    let member_ids = coaching_relationship::notify_member_ids(&txn, &coaching_relationship).await?;
    let scheduler_id = session.scheduled_by_user_id;
    let accounts = member_meeting_account_ids(&coaching_relationship, scheduler_id, &member_ids);
    let result: Result<(Model, Vec<DomainEvent>), Error> = async {
        tiptap.create(&document_name).await?;
        session.collab_document_name = Some(document_name.clone());

        if let Some((_, provider)) = first_connected_provider(db, &accounts).await? {
            session.provider = Some(provider);
            maybe_attach_meeting_url(
                db,
                config,
                &mut session,
                &coaching_relationship,
                scheduler_id,
                &accounts,
            )
            .await?;
        }

        let ctx = CoachingSessionHydrationContext {
            txn: &txn,
            session: &session,
            relationship: &coaching_relationship,
            member_ids: &member_ids,
        };
        let events = run_coaching_session_hydration_tasks(&ctx).await?.events;

        let updated = coaching_session::mark_hydrated(&txn, &session).await?;
        txn.commit().await.map_err(entity_api::error::Error::from)?;
        Ok((updated, events))
    }
    .await;

    // No compensating delete on failure. The name is derived from the immutable
    // session id, so a failed attempt leaves the session's own (empty) document
    // for the next attempt to adopt via Tiptap's 409-as-success. Deleting here
    // would be unsafe: the advisory lock is already released, so a concurrent
    // attempt may have adopted and committed this same document.
    //
    // Publish after commit so subscribers never refetch against goal links that a
    // rolled-back transaction never persisted.
    let (updated, events) = result?;
    publish_events(event_publisher, events).await;
    Ok(updated)
}

/// Publishes each event produced by the hydration tasks after the transaction
/// commits, so subscribers never refetch against writes a rolled-back txn never
/// persisted. A no-op when no task produced events.
async fn publish_events(event_publisher: &EventPublisher, events: Vec<DomainEvent>) {
    for event in events {
        event_publisher.publish(event).await;
    }
}

pub async fn find_by<P>(db: &DatabaseConnection, params: P) -> Result<Vec<Model>, Error>
where
    P: IntoQueryFilterMap + QuerySort<coaching_sessions::Column>,
{
    let coaching_sessions =
        query::find_by::<coaching_sessions::Entity, coaching_sessions::Column, P>(db, params)
            .await?;
    Ok(coaching_sessions)
}

/// [`find_by`] plus a per-session `display_title`. Distinct from the stored
/// `title` column (a user-set name, often null): `display_title` is the
/// server-composed fallback `title -> first topic body -> first goal title`
/// (null when none), so list surfaces render a consistent name without deriving it.
pub async fn find_by_with_display_title<P>(
    db: &DatabaseConnection,
    params: P,
) -> Result<Vec<SessionWithDisplayTitle>, Error>
where
    P: IntoQueryFilterMap + QuerySort<coaching_sessions::Column>,
{
    let coaching_sessions = find_by(db, params).await?;
    let display_titles = entity_api::coaching_session_display_title::batch_load_display_titles(
        db,
        &coaching_sessions,
    )
    .await?;
    Ok(coaching_sessions
        .into_iter()
        .map(|coaching_session| {
            let display_title = display_titles.get(&coaching_session.id).cloned().flatten();
            SessionWithDisplayTitle {
                session: coaching_session,
                display_title,
            }
        })
        .collect())
}

/// Applies `params` to session `id`. A change to its start or length records
/// `acting_user_id` as its scheduler, and a change to its link as the link's creator.
pub(crate) async fn update(
    db: &DatabaseConnection,
    id: Id,
    acting_user_id: Id,
    params: impl mutate::IntoUpdateMap + std::fmt::Debug,
) -> Result<Model, Error> {
    apply_update(db, id, Some(acting_user_id), params).await
}

/// [`update`], recording `acting_user` as scheduler and link creator when one is given.
async fn apply_update(
    db: &DatabaseConnection,
    id: Id,
    acting_user: Option<Id>,
    params: impl mutate::IntoUpdateMap + std::fmt::Debug,
) -> Result<Model, Error> {
    let mut update_map = params.into_update_map();
    // Validate `duration_minutes` if it appears in the patch. The
    // IntoUpdateMap pattern erased its type, so the entity_api boundary is
    // the right place to re-check (1..=480).
    coaching_session::validate_duration_in_update_map(&update_map, "duration_minutes")?;
    coaching_session::normalize_title_in_update_map(&mut update_map);
    coaching_session::validate_title_length_in_update_map(&update_map)?;

    // The edit, its SEQUENCE bump and its pending reschedule commit together: a bump that
    // failed on its own would leave the row mutated behind a failed request, and the next
    // invite would reuse a SEQUENCE the client has already seen. The row lock orders
    // concurrent edits so each records the schedule the previous one left.
    let txn = db.begin().await.map_err(entity_api::error::Error::from)?;
    let existing = coaching_session::find_by_id_for_update(&txn, id).await?;
    debug!(
        "Domain update coaching_session id={id} relationship_id={} update_map={update_map:?}",
        existing.coaching_relationship_id
    );
    let old = existing.clone();
    let active_model = existing.into_active_model();

    // Moving a session sends the coachee a reschedule, so they must still be a member.
    let proposed = mutate::preview::<coaching_sessions::ActiveModel, coaching_sessions::Column>(
        active_model.clone(),
        &update_map,
    )?;
    if emails::affects_schedule(&old, &proposed) {
        let relationship =
            coaching_relationship::find_by_id(&txn, old.coaching_relationship_id).await?;
        let member_ids = coaching_relationship::notify_member_ids(&txn, &relationship).await?;
        ensure_required_participants_are_members(&relationship, &member_ids)?;
        if let Some(scheduler) = acting_user {
            update_map.insert("scheduled_by_user_id".to_string(), Some(scheduler.into()));
        }
    }
    if let Some(setter) = acting_user.filter(|_| proposed.meeting_url != old.meeting_url) {
        let creator = proposed.meeting_url.as_ref().map(|_| setter);
        update_map.insert(
            "meeting_url_created_by_user_id".to_string(),
            Some(creator.into()),
        );
    }

    let updated = mutate::update::<coaching_sessions::ActiveModel, coaching_sessions::Column>(
        &txn,
        active_model,
        update_map,
    )
    .await?;
    let calendar_relevant = emails::affects_invite(&old, &updated);
    let updated = match calendar_relevant {
        true => coaching_session::increment_ical_sequence(&txn, updated.id).await?,
        false => updated,
    };
    if emails::affects_schedule(&old, &updated) {
        coaching_session_pending_reschedule::record_change(
            &txn,
            id,
            Schedule::from(&old),
            Schedule::from(&updated),
            Utc::now().naive_utc(),
            coaching_session_pending_reschedule::LEASE,
        )
        .await?;
    }
    txn.commit().await.map_err(entity_api::error::Error::from)?;
    Ok(updated)
}

/// Settles a session's pending reschedule once participants were told `sent`, keeping any
/// change that landed during the send pending. Best-effort: a failure is logged.
pub(crate) async fn record_announced(db: &DatabaseConnection, sent: &Model) {
    let id = sent.id;
    let _ = announce(db, sent).await.inspect_err(|e| {
        warn!(
            "Told the participants session {id}'s schedule but could not record it, so they \
             may be told it again: {e:?}"
        )
    });
}

/// Locks the session as an edit does, so no edit lands between the read and the record.
async fn announce(db: &DatabaseConnection, sent: &Model) -> Result<(), Error> {
    let txn = db.begin().await.map_err(entity_api::error::Error::from)?;
    let current = coaching_session::find_by_id_for_update(&txn, sent.id).await?;
    coaching_session_pending_reschedule::announce(
        &txn,
        sent.id,
        Schedule::from(sent),
        Schedule::from(&current),
        Utc::now().naive_utc(),
    )
    .await?;
    txn.commit().await.map_err(entity_api::error::Error::from)?;
    Ok(())
}

/// Best-effort SSE notify that a session's own row changed (a title edit). The DB write is the
/// contract; a failed participant lookup must NOT fail the mutation, so log and continue
/// (mirrors the topics notify helper).
async fn publish_coaching_session_title_updated(
    db: &DatabaseConnection,
    event_publisher: &EventPublisher,
    coaching_session_id: Id,
) {
    let notify_user_ids = match coaching_session::find_participant_ids(db, coaching_session_id)
        .await
    {
        Ok(ids) => ids,
        Err(e) => {
            error!("CoachingSessionTitleUpdated: failed to resolve participants for session {coaching_session_id}: {e:?}");
            return;
        }
    };
    event_publisher
        .publish(DomainEvent::CoachingSessionTitleUpdated {
            coaching_session_id,
            notify_user_ids,
        })
        .await;
}

/// Updates only the session title (the participant-gated title endpoint) and emits a coarse
/// `CoachingSessionTitleUpdated` to both participants. Scheduling-field edits go through
/// [`update`], which intentionally emits no event.
pub async fn update_title(
    db: &DatabaseConnection,
    event_publisher: &EventPublisher,
    id: Id,
    params: impl mutate::IntoUpdateMap + std::fmt::Debug,
) -> Result<Model, Error> {
    // Title params never move the session or its link, so there is no actor to record.
    let coaching_session = apply_update(db, id, None, params).await?;
    publish_coaching_session_title_updated(db, event_publisher, coaching_session.id).await;
    Ok(coaching_session)
}

/// Deletes session `id`, which `actor_id` cancelled, and tells both participants in the same
/// transaction.
pub(crate) async fn delete(
    db: &DatabaseConnection,
    config: &Config,
    id: Id,
    actor_id: Id,
) -> Result<(), Error> {
    let coaching_session = find_by_id(db, id).await?;
    debug!(
        "Domain delete coaching_session id={id} relationship_id={} tiptap_doc={:?}",
        coaching_session.coaching_relationship_id, coaching_session.collab_document_name,
    );

    // Read before the delete: the image rows' FK cascades, and `storage_key` is the only
    // pointer to the bytes. Afterwards there is nothing left to find them by.
    let image_keys = coaching_session_image::storage_keys_for_sessions(db, &[id]).await?;
    // Loaded outside the transaction: a failed read there would abort it, and the commit
    // would roll the delete back while this call reported success.
    let notice = SessionNotice::cancellation(db, config, &coaching_session).await;

    // Bump the SEQUENCE and delete in one transaction, and take the number from the DB
    // rather than from the model read above. An edit committing between that read and
    // this delete would otherwise claim the same next SEQUENCE as the cancellation, and a
    // calendar client that already applied the edit drops the equal-SEQUENCE cancellation
    // as a duplicate, stranding a deleted session on both calendars. The bump takes the row
    // lock, so a competing edit either lands first with a lower SEQUENCE or blocks and
    // finds no row.
    let txn = db.begin().await.map_err(entity_api::error::Error::from)?;
    let cancelled = coaching_session::increment_ical_sequence(&txn, id).await?;
    coaching_session::delete(&txn, id).await.map_err(|err| {
        if err.is_foreign_key_violation() {
            has_content(id)
        } else {
            err.into()
        }
    })?;
    if let Some(notice) = &notice {
        notice
            .enqueue_cancellation(&txn, &cancelled, Cancellation::By(actor_id))
            .await?;
    }
    txn.commit().await.map_err(entity_api::error::Error::from)?;

    // Best effort, and only after the rows are gone: a Tiptap or storage failure must not
    // undo a delete the database has committed.
    if let Some(document_name) = coaching_session.collab_document_name.as_deref() {
        delete_notes_document(config, id, document_name).await;
    }
    coaching_session_image::destroy_objects(config, &image_keys).await;
    Ok(())
}

/// A 409 refusing to delete a session that notes, actions or agreements still reference.
fn has_content(coaching_session_id: Id) -> Error {
    Error::conflict_because(
        reason::SESSIONS_HAVE_CONTENT,
        "This session has notes, actions or agreements, so it can't be deleted.",
        serde_json::json!({ "coaching_session_id": coaching_session_id }),
    )
}

/// Deletes a deleted session's Tiptap document, logging a failure rather than returning it.
async fn delete_notes_document(config: &Config, coaching_session_id: Id, document_name: &str) {
    let deleted = match TiptapDocument::new(config).await {
        Ok(tiptap) => tiptap.delete(document_name).await,
        Err(err) => Err(err),
    };
    if let Err(err) = deleted {
        warn!(
            "Tiptap cleanup failed for doc {document_name:?} after deleting session {coaching_session_id}: {err}"
        );
    }
}

/// Resend a session's invite to both participants, under a bumped SEQUENCE so calendars
/// update the event they already hold. A member of a current series is refused: its
/// invite is the series', so it is resent from there. A legacy member never had a series
/// invite and goes out standalone. Refused when the coachee is no longer in the
/// organization.
pub(crate) async fn resend_invite(
    db: &DatabaseConnection,
    config: &Config,
    id: Id,
) -> Result<(), Error> {
    let session = find_by_id(db, id).await?;
    ensure_own_invite_upcoming(&session)?;

    let (relationship, member_ids) = relationship_and_members(db, &session).await?;
    ensure_required_participants_are_members(&relationship, &member_ids)?;

    let (bumped, delivered) =
        send_invite_again(db, config, &session, &relationship, &member_ids).await?;
    ensure_others_told(&delivered, &relationship, bumped.scheduled_by_user_id)?;
    record_announced(db, &bumped).await;
    Ok(())
}

/// Writes session `id`'s own invite for `claimed`'s participant alone, under a bumped
/// SEQUENCE, and settles `claimed`, in one transaction. A session that has passed, one whose
/// invite is its series' and a participant no longer in the organization are owed nothing,
/// so only the claim is settled. A claim another sweep has since taken writes nothing.
pub(crate) async fn enqueue_owed_invite(
    db: &DatabaseConnection,
    config: &Config,
    id: Id,
    claimed: &coaching_session_pending_invite::Claimed,
) -> Result<(), Error> {
    // Loaded outside the transaction, which then only locks, renders and writes.
    let owed = owed_invite(db, config, id, claimed.user_id).await?;
    let txn = db.begin().await.map_err(entity_api::error::Error::from)?;
    if let Some((notice, agenda)) = &owed {
        // The bump takes the session's row lock before the outbox takes its conversation's.
        let bumped = coaching_session::increment_ical_sequence(&txn, id).await?;
        let scheduled = notice.scheduled_by(&bumped, bumped.scheduled_by_user_id);
        notice
            .enqueue(&txn, &bumped, &Calendar::Invite(agenda), scheduled)
            .await?;
    }
    settle_owed_invite(txn, claimed).await
}

/// Writes `due`'s reminder to the outbox, keeping its claim, in one transaction that locks the
/// session as an edit does and then decides whether the reminder is still owed. A session that
/// moved after the claim, or a recipient no longer in the organization, has the claim released
/// for a later tick to decide afresh; a recipient their relationship does not remind keeps it
/// unsent; a claim another sweep has since taken, or a session since deleted, writes nothing.
/// A failure before the commit releases the claim to retry; a failed commit keeps it, since the
/// reminder may have been written.
pub(crate) async fn enqueue_reminder(
    db: &DatabaseConnection,
    config: &Config,
    due: &DueReminder,
) -> Result<(), Error> {
    let (id, recipient_id, claim_id) = (due.session.id, due.recipient_id, due.claim_id);
    let txn = match write_reminder(db, config, due).await {
        Ok(txn) => txn,
        Err(e) => {
            if let Err(release) = release_reminder_claim(db, id, recipient_id, claim_id).await {
                warn!("[session-reminder] could not release session {id} for user {recipient_id}; it will not be retried: {release:?}");
            }
            return Err(e);
        }
    };
    txn.commit().await.map_err(entity_api::error::Error::from)?;
    Ok(())
}

/// The transaction that writes or settles `due`'s reminder, left for the caller to commit.
async fn write_reminder(
    db: &DatabaseConnection,
    config: &Config,
    due: &DueReminder,
) -> Result<DatabaseTransaction, Error> {
    let (id, recipient_id, claim_id) = (due.session.id, due.recipient_id, due.claim_id);
    // Loaded outside the transaction, which then only locks, checks, renders and writes.
    let notice = ReminderNotice::load(db, config, &due.session).await?;

    let txn = db.begin().await.map_err(entity_api::error::Error::from)?;
    // The edit's row lock, taken before the claim's and the outbox's conversation lock.
    let locked = match coaching_session::find_by_id_for_update(&txn, id).await {
        Err(e) if e.error_kind == EntityApiErrorKind::RecordNotFound => return Ok(txn),
        locked => locked?,
    };
    if !coaching_session::lock_reminder_claim(&txn, id, recipient_id, claim_id).await? {
        info!("[session-reminder] another claim took over session {id} for user {recipient_id}");
        return Ok(txn);
    }
    if locked.date != due.claimed_for_start {
        info!("[session-reminder] session {id} moved after its claim; leaving it to a later tick");
        release_reminder_claim(&txn, id, recipient_id, claim_id).await?;
        return Ok(txn);
    }
    match Reminder::of(&txn, locked.coaching_relationship_id, recipient_id).await? {
        Reminder::Owed(seat) => notice.enqueue(&txn, &locked, seat).await?,
        Reminder::NotReminded => {
            info!("[session-reminder] session {id} not sent: user {recipient_id} is not reminded in its relationship");
        }
        Reminder::NotAMember => {
            info!("[session-reminder] session {id} not sent: user {recipient_id} is no longer a member of its organization");
            release_reminder_claim(&txn, id, recipient_id, claim_id).await?;
        }
    }
    Ok(txn)
}

/// Settles `claimed` on `txn` and commits, or rolls back, writing nothing, when another sweep
/// has since taken it.
pub(crate) async fn settle_owed_invite(
    txn: DatabaseTransaction,
    claimed: &coaching_session_pending_invite::Claimed,
) -> Result<(), Error> {
    match coaching_session_pending_invite::complete(&txn, claimed).await? {
        true => txn.commit().await,
        false => txn.rollback().await,
    }
    .map_err(entity_api::error::Error::from)?;
    Ok(())
}

/// Writes the session-rescheduled emails `claimed` owes to the participants still in the
/// organization, stamps their notice and settles `claimed`, in one transaction. The emails
/// describe the session as the transaction locked it; a schedule participants were already
/// told writes none. A stack that composes no email settles `claimed` unsent, a deleted
/// session took its row with it, and a claim another sweep has since taken writes nothing.
/// A copy that fails to render fails the whole write, so it is retried.
pub(crate) async fn enqueue_reschedule(
    db: &DatabaseConnection,
    config: &Config,
    claimed: &coaching_session_pending_reschedule::Claimed,
) -> Result<(), Error> {
    let id = claimed.coaching_session_id;
    // Loaded outside the transaction, which then only locks, renders and writes.
    let session = match find_by_id(db, id).await {
        Err(e) if e.error_kind == EntityApiErrorKind::RecordNotFound => return Ok(()),
        loaded => loaded?,
    };
    let reschedule = Reschedule::load(db, config, claimed, &session).await?;

    let txn = db.begin().await.map_err(entity_api::error::Error::from)?;
    // The edit's row lock, taken before the outbox's conversation lock.
    let locked = coaching_session::find_by_id_for_update(&txn, id).await?;
    let current = Schedule::from(&locked);
    if current != claimed.announced {
        match &reschedule {
            Reschedule::Owed(notice, agenda) => {
                let rescheduled = notice.rescheduled(&locked, claimed.announced.date);
                let told = notice
                    .enqueue_all(&txn, &locked, &Calendar::Invite(agenda), rescheduled)
                    .await?;
                coaching_session_notice::stamp(&txn, id, &told, Utc::now().into()).await?;
            }
            Reschedule::Unsendable => {}
            Reschedule::Unchanged => return Err(changed_while_loading(id)),
        }
    }
    match coaching_session_pending_reschedule::complete(&txn, claimed, current).await? {
        Completed::Settled | Completed::StillPending => txn.commit().await,
        Completed::Superseded => txn.rollback().await,
    }
    .map_err(entity_api::error::Error::from)?;
    Ok(())
}

/// What a session's reschedule needs, loaded before the transaction that writes it.
enum Reschedule {
    /// The session was at its announced schedule, so nothing was loaded.
    Unchanged,
    /// No email can be composed, so the change settles unsent.
    Unsendable,
    /// What the emails name for the participants still in the organization, and the agenda.
    Owed(Box<SessionNotice>, Agenda),
}

impl Reschedule {
    /// Loads what `claimed`'s reschedule of `session` names, skipping the loads when the
    /// session is at its announced schedule.
    async fn load(
        db: &DatabaseConnection,
        config: &Config,
        claimed: &coaching_session_pending_reschedule::Claimed,
        session: &Model,
    ) -> Result<Self, Error> {
        if Schedule::from(session) == claimed.announced {
            return Ok(Self::Unchanged);
        }
        let (relationship, member_ids) = relationship_and_members(db, session).await?;
        match SessionNotice::invite(db, config, &relationship, member_ids, session).await {
            Err(e) if e.error_kind == DomainErrorKind::Internal(InternalErrorKind::Config) => {
                warn!(
                    "[coaching-session-pending-reschedule] session {}'s reschedule is dropped unsent: no email can be composed: {e:?}",
                    session.id
                );
                Ok(Self::Unsendable)
            }
            loaded => loaded.map(|(notice, agenda)| Self::Owed(Box::new(notice), agenda)),
        }
    }
}

/// Session `id` moved between loading its reschedule and locking it, so the write is retried.
fn changed_while_loading(id: Id) -> Error {
    Error {
        source: None,
        error_kind: DomainErrorKind::Internal(InternalErrorKind::Other(format!(
            "session {id} moved while its reschedule loaded"
        ))),
    }
}

/// `session`'s relationship and which of its participants are still in its organization.
async fn relationship_and_members(
    db: &DatabaseConnection,
    session: &Model,
) -> Result<(coaching_relationships::Model, Vec<Id>), Error> {
    let relationship =
        coaching_relationship::find_by_id(db, session.coaching_relationship_id).await?;
    let member_ids = coaching_relationship::notify_member_ids(db, &relationship).await?;
    Ok((relationship, member_ids))
}

/// What session `id`'s own invite owed to `user_id` names and lists, or `None` when none is
/// owed.
async fn owed_invite(
    db: &DatabaseConnection,
    config: &Config,
    id: Id,
    user_id: Id,
) -> Result<Option<(SessionNotice, Agenda)>, Error> {
    let session = find_by_id(db, id).await?;
    if ensure_own_invite_upcoming(&session).is_err() {
        return Ok(None);
    }
    let (relationship, member_ids) = relationship_and_members(db, &session).await?;
    if !member_ids.contains(&user_id) {
        return Ok(None);
    }
    SessionNotice::invite(db, config, &relationship, vec![user_id], &session)
        .await
        .map(Some)
}

/// Refuses a session that has passed, or whose invite is its series'. A legacy member never
/// had a series invite, so it has its own.
fn ensure_own_invite_upcoming(session: &Model) -> Result<(), Error> {
    if session.date <= chrono::Utc::now().naive_utc() {
        return Err(Error::conflict_because(
            reason::NO_UPCOMING_SESSIONS,
            "This session has already happened.",
            serde_json::json!({}),
        ));
    }
    if session.coaching_session_series_id.is_some() && session.ical_recurrence_id.is_some() {
        return Err(Error::conflict_because(
            reason::SERIES_MEMBER,
            "This session's invite is part of its series.",
            serde_json::json!({}),
        ));
    }
    Ok(())
}

/// Bumps the session's SEQUENCE and hands its invite to the email provider now for those of
/// `member_ids` who take part, reporting what each participant got. Without a provider
/// nothing is bumped and nobody is reached.
async fn send_invite_again(
    db: &DatabaseConnection,
    config: &Config,
    session: &Model,
    relationship: &coaching_relationships::Model,
    member_ids: &[Id],
) -> Result<(Model, emails::Delivered), Error> {
    let Some(mailer) = mailer::configured(config).await else {
        warn!(
            "No email provider is configured, so session {} cannot be resent",
            session.id
        );
        return Ok((session.clone(), emails::Delivered::default()));
    };
    let (notice, agenda) =
        SessionNotice::invite(db, config, relationship, member_ids.to_vec(), session).await?;
    // Committed before the send: a failed send leaves a gap in SEQUENCE, which is harmless.
    let bumped = coaching_session::increment_ical_sequence(db, session.id).await?;
    let delivered = notice
        .deliver_now(
            mailer.as_ref(),
            &bumped,
            &Calendar::Invite(&agenda),
            |recipient_id| emails::invite_resend_key(&bumped, recipient_id),
            notice.scheduled_by(&bumped, bumped.scheduled_by_user_id),
        )
        .await;
    Ok((bumped, delivered))
}

/// A resend of a session scheduled by `scheduler_id` is only done once everyone but its
/// schedule owner has it. Missing the owner is not a failure: they set the schedule. Someone
/// owed it whom the `Audience` left out of `member_ids` gets the not-a-member 409 for their seat.
pub(crate) fn ensure_others_told(
    delivered: &emails::Delivered,
    relationship: &coaching_relationships::Model,
    scheduler_id: Id,
) -> Result<(), Error> {
    delivered
        .owed(relationship, scheduler_id)
        .into_iter()
        .try_for_each(|(seat, delivery)| match delivery {
            emails::Delivery::Sent => Ok(()),
            emails::Delivery::NoLongerAMember => Err(participant_not_a_member(relationship, seat)),
            emails::Delivery::Failed => Err(Error {
                source: None,
                error_kind: DomainErrorKind::External(ExternalErrorKind::Network),
            }),
        })
}

/// The accounts a new meeting link for a session scheduled by `scheduler_id` may be made
/// with, in the order to try them, leaving out anyone not among `member_ids`.
fn member_meeting_account_ids(
    relationship: &coaching_relationships::Model,
    scheduler_id: Id,
    member_ids: &[Id],
) -> Vec<Id> {
    relationship
        .meeting_account_ids(scheduler_id)
        .into_iter()
        .filter(|id| member_ids.contains(id))
        .collect()
}

/// If a provider is specified on the session, attempt to attach a meeting URL. First checks
/// if an existing meeting URL can be reused (for providers with persistent URLs), then
/// falls back to creating a new meeting space with the first of `accounts` that is connected
/// to the provider. A session scheduled by `scheduler_id` credits a reused link with no
/// recorded creator to its schedule owner.
async fn maybe_attach_meeting_url(
    db: &DatabaseConnection,
    config: &Config,
    coaching_session_model: &mut Model,
    relationship: &coaching_relationships::Model,
    scheduler_id: Id,
    accounts: &[Id],
) -> Result<(), Error> {
    if let Some(provider) = &coaching_session_model.provider {
        if let Some(reused) = find_reusable_meeting_url(
            db,
            coaching_session_model.coaching_relationship_id,
            provider,
        )
        .await?
        {
            coaching_session_model.meeting_url = Some(reused.url);
            coaching_session_model.meeting_url_created_by_user_id = reused
                .created_by_user_id
                .or(Some(relationship.schedule_owner_id(scheduler_id)));
            return Ok(());
        }

        let credentials = first_connected(accounts, |id| {
            crate::oauth_connection::find_by_user_and_provider(db, id, *provider)
        })
        .await?;

        if let Some((account_id, credentials)) = credentials {
            let meeting_url = create_meeting_url(
                db,
                config,
                account_id,
                provider,
                &coaching_session_model.date,
                credentials.external_account_id,
            )
            .await?;
            coaching_session_model.meeting_url = Some(meeting_url);
            coaching_session_model.meeting_url_created_by_user_id = Some(account_id);
        }
    }
    Ok(())
}

/// For providers with persistent meeting URLs, look up an existing meeting URL from the
/// same coaching relationship. Returns `None` for providers with time-bound meetings.
async fn find_reusable_meeting_url(
    db: &DatabaseConnection,
    coaching_relationship_id: Id,
    provider: &crate::meeting_provider::Provider,
) -> Result<Option<coaching_session::MeetingUrl>, Error> {
    if !provider.has_persistent_meeting_urls() {
        return Ok(None);
    }

    let url = coaching_session::find_meeting_url_by_relationship_and_provider(
        db,
        coaching_relationship_id,
        *provider,
    )
    .await?;

    debug!(
        "Reusable {} meeting URL for coaching relationship {}: {:?}",
        provider, coaching_relationship_id, url
    );

    Ok(url)
}

/// The first of `accounts` connected to any meeting provider, with the provider of its most
/// recently updated connection.
async fn first_connected_provider(
    db: &DatabaseConnection,
    accounts: &[Id],
) -> Result<Option<(Id, Provider)>, Error> {
    Ok(
        first_connected(accounts, |id| crate::oauth_connection::find_by_user(db, id))
            .await?
            .map(|(id, connection)| (id, connection.provider)),
    )
}

/// The provider for a link a request did not ask for: that of the first other account in
/// `accounts` with a connection, when the schedule owner `owner_id` has none. Looks nothing
/// up when `accounts` holds no one but the owner.
async fn other_account_provider(
    db: &DatabaseConnection,
    owner_id: Id,
    accounts: &[Id],
) -> Result<Option<Provider>, Error> {
    if accounts.iter().all(|&id| id == owner_id) {
        return Ok(None);
    }
    Ok(first_connected_provider(db, accounts)
        .await?
        .filter(|&(id, _)| id != owner_id)
        .map(|(_, provider)| provider))
}

/// The first of `account_ids` that `lookup` finds an OAuth connection for, with it. Looks up
/// no further once one is found.
async fn first_connected<F, Fut, E>(
    account_ids: &[Id],
    lookup: F,
) -> Result<Option<(Id, oauth_connections::Model)>, Error>
where
    F: Fn(Id) -> Fut,
    Fut: Future<Output = Result<Option<oauth_connections::Model>, E>>,
    Error: From<E>,
{
    for &id in account_ids {
        if let Some(connection) = lookup(id).await? {
            return Ok(Some((id, connection)));
        }
    }
    Ok(None)
}

/// Create a meeting URL for the given provider using `account_id`'s OAuth connection.
async fn create_meeting_url(
    db: &DatabaseConnection,
    config: &Config,
    account_id: Id,
    provider: &crate::meeting_provider::Provider,
    start_time: &NaiveDateTime,
    external_account_id: Option<String>,
) -> Result<String, Error> {
    let access_token =
        crate::oauth_connection::get_valid_access_token(db, config, account_id, *provider).await?;

    match provider {
        crate::meeting_provider::Provider::Google => {
            let client = crate::gateway::google_meet::Client::new(
                &access_token,
                config.google_meet_api_url(),
            )?;
            let space = client.create_space().await?;

            info!(
                "Created Google Meet {} for coaching session",
                space.meeting_code,
            );

            Ok(space.meeting_uri)
        }
        crate::meeting_provider::Provider::Zoom => {
            let external_account_id = external_account_id.ok_or_else(|| {
                warn!("Zoom oauth connection for does not have an external_account_id");
                Error {
                    source: None,
                    error_kind: DomainErrorKind::Internal(InternalErrorKind::Config),
                }
            })?;

            let client = crate::gateway::zoom::Client::new(&access_token, config.zoom_api_url())?;

            let meeting = client
                .create_meeting(start_time, &external_account_id)
                .await?;

            info!(
                "Created Zoom meeting {} for coaching session",
                meeting.join_url,
            );

            Ok(meeting.join_url)
        }
    }
}

/// The name of `session`'s shared document in `relationship`, creating the document when the
/// session has never been opened. Opening it later records this same name, since both derive it
/// from the session id, and the create treats an existing document as created.
pub(crate) async fn document_name(
    db: &DatabaseConnection,
    config: &Config,
    session: &Model,
    relationship: &coaching_relationships::Model,
) -> Result<String, Error> {
    if let Some(name) = &session.collab_document_name {
        return Ok(name.clone());
    }
    let organization = organization::find_by_id(db, relationship.organization_id).await?;
    let name = generate_document_name(&organization.slug, &relationship.slug, session.id);
    TiptapDocument::new(config).await?.create(&name).await?;
    Ok(name)
}

/// Formats a collab-document name as `{org}.{rel}.{unique_id}-v0`. The suffix is
/// supplied by the caller, not minted here: the deferred path passes the stable
/// session id so repeated hydration attempts converge on one document, while the
/// eager create path passes a fresh id (its row id is not yet known pre-insert).
fn generate_document_name(
    organization_slug: &str,
    relationship_slug: &str,
    unique_id: Id,
) -> String {
    format!("{organization_slug}.{relationship_slug}.{unique_id}-v0")
}

#[cfg(test)]
#[cfg(feature = "mock")]
mod tests {
    use super::*;
    use crate::error::EntityErrorKind;
    use crate::test_utils::mock::{
        both_participants_are_members, members, membership_statements, recording_publisher,
        user_with_email, Mailbox,
    };
    use crate::{
        coaching_relationships, coaching_session_images, coaching_sessions, goals,
        meeting_provider::Provider, oauth_connections, organizations,
    };
    use meeting_auth::oauth::token::encryption;
    use mockito::{Matcher, Mock, Server, ServerGuard};
    use sea_orm::{DatabaseBackend, MockDatabase, Statement, Transaction};
    use service::config::Config;

    fn test_user_with_email(email: &str) -> entity_api::users::Model {
        entity_api::users::Model {
            id: Id::new_v4(),
            email: email.to_string(),
            first_name: "Test".to_string(),
            last_name: "Person".to_string(),
            display_name: None,
            password: None,
            github_username: None,
            github_profile_url: None,
            timezone: "UTC".to_string(),
            roles: vec![],
            invite_status: None,
            created_at: chrono::Utc::now().into(),
            updated_at: chrono::Utc::now().into(),
            default_coaching_session_duration_minutes: 60,
            working_hours_start: crate::working_hours::default_start(),
            working_hours_end: crate::working_hours::default_end(),
        }
    }

    fn test_organization() -> organizations::Model {
        let now = chrono::Utc::now();
        organizations::Model {
            id: Id::new_v4(),
            name: "Test Org".to_string(),
            logo: None,
            slug: "test-org".to_string(),
            created_at: now.into(),
            updated_at: now.into(),
            archived_at: None,
            archived_by: None,
        }
    }

    fn test_coaching_relationship(
        coach_id: Id,
        organization_id: Id,
    ) -> coaching_relationships::Model {
        let now = chrono::Utc::now();
        coaching_relationships::Model {
            id: Id::new_v4(),
            organization_id,
            coach_id,
            coachee_id: Id::new_v4(),
            kind: crate::coaching_relationship_kind::Kind::Coaching,
            slug: "test-slug".to_string(),
            created_at: now.into(),
            updated_at: now.into(),
        }
    }

    fn test_session(relationship_id: Id, provider: Option<Provider>) -> coaching_sessions::Model {
        let now = chrono::Utc::now();
        coaching_sessions::Model {
            id: Id::new_v4(),
            coaching_relationship_id: relationship_id,
            coaching_session_series_id: None,
            ical_sequence: 0,
            ical_recurrence_id: None,
            collab_document_name: None,
            date: chrono::Local::now().naive_utc(),
            duration_minutes: crate::duration::Duration::default_minutes(),
            title: None,
            meeting_url: None,
            provider,
            created_at: now.into(),
            updated_at: now.into(),
            hydrated_at: Some(now.into()),
            scheduled_by_user_id: Id::nil(),
            meeting_url_created_by_user_id: None,
        }
    }

    fn test_config(tiptap_url: &str) -> Config {
        Config::from_args([
            "test",
            "--tiptap-auth-key=test-auth-key",
            &format!("--tiptap-url={tiptap_url}"),
        ])
    }

    fn date_update(date: chrono::NaiveDateTime) -> mutate::UpdateMap {
        let mut map = mutate::UpdateMap::new();
        map.insert(
            "date".into(),
            Some(sea_orm::Value::ChronoDateTime(Some(date))),
        );
        map
    }

    /// Runs [`update`] against a mock stocked through the locked read, a move's membership
    /// check, the UPDATE ... RETURNING, the SEQUENCE bump and a pending reschedule's two
    /// writes, and returns the SQL it issued.
    async fn statements_for_update(
        relationship: &coaching_relationships::Model,
        session: &coaching_sessions::Model,
        updated: &coaching_sessions::Model,
        params: mutate::UpdateMap,
    ) -> Vec<String> {
        let bumped = coaching_sessions::Model {
            ical_sequence: session.ical_sequence + 1,
            ..updated.clone()
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![session.clone()]]);
        let db = match emails::affects_schedule(session, updated) {
            true => db
                .append_query_results(vec![vec![relationship.clone()]])
                .append_query_results([both_participants_are_members(relationship)]),
            false => db,
        };
        let db = db
            .append_query_results(vec![vec![updated.clone()]])
            .append_query_results(vec![vec![bumped]])
            // record_change's upsert and undo check; unused by a title edit.
            .append_exec_results(vec![exec_ok(), exec_ok()])
            .into_connection();

        let result = update(&db, session.id, Id::new_v4(), TestParams(params)).await;
        assert!(result.is_ok(), "the edit itself must succeed: {result:?}");

        // Statements are only reachable through Debug, and its output escapes the quotes
        // (the house pattern in entity_api).
        db.into_transaction_log()
            .iter()
            .map(|txn| format!("{txn:?}"))
            .collect()
    }

    fn exec_ok() -> sea_orm::MockExecResult {
        sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }
    }

    /// The notify path loads the participants, so this identifies it. The move's membership
    /// check reads only user ids, which does not match.
    const PARTICIPANTS_LOOKUP: &str = r#"\"users\".\"email\""#;

    /// Whether a logged statement writes a pending reschedule.
    fn records_a_pending_reschedule(sql: &str) -> bool {
        sql.replace('\\', "")
            .contains(r#"INSERT INTO "refactor_platform"."coaching_session_pending_reschedules""#)
    }

    /// Whether a logged statement drops a pending reschedule.
    fn clears_a_pending_reschedule(sql: &str) -> bool {
        sql.replace('\\', "")
            .contains(r#"DELETE FROM "refactor_platform"."coaching_session_pending_reschedules""#)
    }

    /// The edit only records a change; the sweep does the telling.
    #[tokio::test]
    async fn update_never_reaches_the_notify_path() {
        let relationship = test_coaching_relationship(Id::new_v4(), test_organization().id);
        let mut session = test_session(relationship.id, None);
        session.date = chrono::Utc::now().naive_utc() + chrono::Duration::days(7);

        let renamed = coaching_sessions::Model {
            title: Some("Renamed".to_string()),
            ..session.clone()
        };
        let title_sql = statements_for_update(
            &relationship,
            &session,
            &renamed,
            string_update("title", "Renamed"),
        )
        .await;
        assert!(
            !title_sql
                .iter()
                .any(|sql| sql.contains(PARTICIPANTS_LOOKUP)),
            "a title edit must not reach the notify path: {title_sql:?}"
        );
        assert!(
            !title_sql
                .iter()
                .any(|sql| records_a_pending_reschedule(sql)),
            "a title edit must not record a pending reschedule: {title_sql:?}"
        );

        let moved = coaching_sessions::Model {
            date: session.date + chrono::Duration::hours(1),
            ..session.clone()
        };
        let moved_sql =
            statements_for_update(&relationship, &session, &moved, date_update(moved.date)).await;
        assert!(
            !moved_sql
                .iter()
                .any(|sql| sql.contains(PARTICIPANTS_LOOKUP)),
            "a moved start must not reach the notify path: {moved_sql:?}"
        );
        assert!(
            moved_sql
                .iter()
                .any(|sql| records_a_pending_reschedule(sql)),
            "a moved start must record a pending reschedule: {moved_sql:?}"
        );
    }

    /// Runs [`resend_invite`] for an upcoming standalone session with Resend answering
    /// `status`, and returns its result and the SQL it issued. Each copy is sent once, under
    /// a key naming the session, its bumped SEQUENCE and the recipient.
    async fn statements_for_resend(status: usize) -> (Result<(), Error>, Vec<String>) {
        let mut server = mockito::Server::new_async().await;
        let config = Config::from_args([
            "test",
            "--resend-api-key=test_key",
            "--frontend-base-url=https://app.example.com",
            &format!("--resend-base-url={}", server.url()),
        ]);

        let organization = test_organization();
        let coach = test_user_with_email("coach@example.com");
        let coachee = test_user_with_email("coachee@example.com");
        let relationship = coaching_relationships::Model {
            coachee_id: coachee.id,
            ..test_coaching_relationship(coach.id, organization.id)
        };
        let mut session = test_session(relationship.id, None);
        session.date = chrono::Utc::now().naive_utc() + chrono::Duration::days(7);
        let bumped = coaching_sessions::Model {
            ical_sequence: session.ical_sequence + 1,
            ..session.clone()
        };
        let sends = server
            .mock("POST", "/emails")
            .match_header(
                "Idempotency-Key",
                Matcher::Regex(format!(
                    "^session-invite-resend/{}/{}/({}|{})$",
                    session.id, bumped.ical_sequence, coach.id, coachee.id
                )),
            )
            .with_status(status)
            .with_body(r#"{"id":"sent"}"#)
            .expect(2)
            .create_async()
            .await;

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![session.clone()]])
            .append_query_results(vec![vec![relationship.clone()]])
            .append_query_results(vec![both_participants_are_members(&relationship)])
            .append_query_results(vec![vec![coach]])
            .append_query_results(vec![vec![coachee]])
            .append_query_results(vec![vec![organization]])
            // The invite body's topics, goals and actions.
            .append_query_results(vec![Vec::<coaching_sessions::Model>::new()])
            .append_query_results(vec![Vec::<coaching_sessions::Model>::new()])
            .append_query_results(vec![Vec::<coaching_sessions::Model>::new()])
            .append_query_results(vec![vec![bumped.clone()]])
            // the locked re-read before the clear
            .append_query_results(vec![vec![bumped]])
            .append_exec_results(vec![exec_ok()])
            .into_connection();

        let result = resend_invite(&db, &config, session.id).await;
        sends.assert_async().await;

        let statements = db
            .into_transaction_log()
            .iter()
            .map(|txn| format!("{txn:?}"))
            .collect();
        (result, statements)
    }

    #[tokio::test]
    async fn session_resend_clears_the_pending_reschedule_once_delivered() {
        let (result, statements) = statements_for_resend(200).await;
        result.expect("the resend is delivered");
        assert!(
            statements
                .iter()
                .any(|sql| clears_a_pending_reschedule(sql)),
            "a delivered resend told participants the schedule: {statements:?}"
        );
    }

    /// A send to retry (500) or a refused one (422) is not delivered: the 502, and nobody
    /// recorded as told.
    #[tokio::test]
    async fn session_resend_keeps_the_pending_reschedule_when_not_delivered() {
        for status in [500, 422] {
            let (result, statements) = statements_for_resend(status).await;
            let err = result.expect_err("the resend is not delivered");
            assert!(
                matches!(
                    err.error_kind,
                    DomainErrorKind::External(ExternalErrorKind::Network)
                ),
                "{status}: {err:?}"
            );
            assert!(
                !statements
                    .iter()
                    .any(|sql| clears_a_pending_reschedule(sql)),
                "{status}: an undelivered resend told nobody: {statements:?}"
            );
        }
    }

    /// With no email provider a resend is not delivered, and neither bumps the SEQUENCE nor
    /// loads the invite.
    #[tokio::test]
    async fn a_resend_without_an_email_provider_bumps_nothing() {
        let organization = test_organization();
        let coach = test_user_with_email("coach@example.com");
        let coachee = test_user_with_email("coachee@example.com");
        let relationship = coaching_relationships::Model {
            coachee_id: coachee.id,
            ..test_coaching_relationship(coach.id, organization.id)
        };
        let session = coaching_sessions::Model {
            date: chrono::Utc::now().naive_utc() + chrono::Duration::days(7),
            ..test_session(relationship.id, None)
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![session.clone()]])
            .append_query_results(vec![vec![relationship.clone()]])
            .append_query_results(vec![both_participants_are_members(&relationship)])
            .into_connection();

        let err = resend_invite(
            &db,
            &Config::from_args(["test", "--frontend-base-url=https://app.example.com"]),
            session.id,
        )
        .await
        .expect_err("nothing is delivered");

        assert!(
            matches!(
                err.error_kind,
                DomainErrorKind::External(ExternalErrorKind::Network)
            ),
            "{err:?}"
        );
        let log = db.into_transaction_log();
        assert_eq!(
            log.len(),
            3,
            "only the session and its members are read: {log:?}"
        );
    }

    /// Test-only IntoUpdateMap wrapper (the web layer's TitleUpdateParams implements this).
    #[derive(Debug)]
    struct TestParams(mutate::UpdateMap);
    impl mutate::IntoUpdateMap for TestParams {
        fn into_update_map(self) -> mutate::UpdateMap {
            self.0
        }
    }

    fn string_update(column: &str, value: &str) -> mutate::UpdateMap {
        let mut map = mutate::UpdateMap::new();
        map.insert(
            column.into(),
            Some(sea_orm::Value::String(Some(value.into()))),
        );
        map
    }

    /// Editing a title via [`update_title`] publishes exactly one coarse
    /// `CoachingSessionTitleUpdated`, scoped to the relationship's coach + coachee.
    #[tokio::test]
    async fn update_title_publishes_title_updated_event() -> Result<(), Error> {
        let org = test_organization();
        let coach_id = Id::new_v4();
        let relationship = test_coaching_relationship(coach_id, org.id);
        let session = test_session(relationship.id, None);
        let updated = coaching_sessions::Model {
            title: Some("Renamed".to_string()),
            ..session.clone()
        };
        let bumped = coaching_sessions::Model {
            ical_sequence: 1,
            ..updated.clone()
        };

        let (publisher, events) = recording_publisher();

        // A title edit bumps SEQUENCE: find_by_id → UPDATE ... RETURNING →
        // increment_ical_sequence (a single self-referential UPDATE ... RETURNING). Then
        // the participant lookup (find_also_related) and the membership filter for the
        // title-updated event.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![session.clone()]])
            .append_query_results(vec![vec![updated.clone()]])
            .append_query_results(vec![vec![bumped.clone()]])
            .append_query_results(vec![vec![(session.clone(), relationship.clone())]])
            .append_query_results([both_participants_are_members(&relationship)])
            .into_connection();

        let result = update_title(
            &db,
            &publisher,
            session.id,
            TestParams(string_update("title", "Renamed")),
        )
        .await;
        assert!(result.is_ok());

        let recorded = events.lock().unwrap();
        assert_eq!(recorded.len(), 1, "expected exactly one published event");
        match &recorded[0] {
            DomainEvent::CoachingSessionTitleUpdated {
                coaching_session_id,
                notify_user_ids,
            } => {
                assert_eq!(*coaching_session_id, session.id);
                assert_eq!(notify_user_ids.len(), 2, "coach + coachee");
                assert!(notify_user_ids.contains(&relationship.coach_id));
                assert!(notify_user_ids.contains(&relationship.coachee_id));
            }
            other => panic!("expected CoachingSessionTitleUpdated, got {other:?}"),
        }
        Ok(())
    }

    /// Creating a session links the relationship's in-progress goals and
    /// publishes one `CoachingSessionGoalCreated` per newly-linked goal,
    /// scoped to the coach and coachee. This is the signal the carry-forward
    /// path previously omitted, leaving clients unaware of auto-linked goals.
    #[tokio::test]
    async fn create_publishes_link_event_for_each_carried_forward_goal() -> Result<(), Error> {
        let mut server = Server::new_async().await;
        let _tiptap_mock = server
            .mock("POST", mockito::Matcher::Any)
            .with_status(200)
            .create_async()
            .await;

        let org = test_organization();
        let coach_id = Id::new_v4();
        let relationship = test_coaching_relationship(coach_id, org.id);
        let session = test_session(relationship.id, None);

        let now = chrono::Utc::now();
        let goal = goals::Model {
            id: Id::new_v4(),
            coaching_relationship_id: relationship.id,
            created_in_session_id: None,
            user_id: Id::new_v4(),
            title: Some("Carried-forward goal".to_string()),
            body: None,
            status: entity_api::status::Status::InProgress,
            status_changed_at: None,
            completed_at: None,
            target_date: None,
            created_at: now.into(),
            updated_at: now.into(),
        };
        let link = entity_api::coaching_sessions_goals::Model {
            id: Id::new_v4(),
            coaching_session_id: session.id,
            goal_id: goal.id,
            created_at: now.into(),
            updated_at: now.into(),
        };

        // Queries: relationship, organization, coachee membership, session INSERT, in-progress
        // goals SELECT (one goal), join INSERT...RETURNING (one freshly-linked row).
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // the notice stamp
            .append_exec_results([exec_ok()])
            .append_query_results(vec![vec![relationship.clone()]])
            .append_query_results(vec![vec![org.clone()]])
            .append_query_results([both_participants_are_members(&relationship)])
            .append_query_results(vec![vec![session.clone()]])
            .append_query_results(vec![vec![goal.clone()]])
            .append_query_results(vec![vec![link.clone()]])
            // find_prior_session → None, so topics carry-over no-ops.
            .append_query_results(vec![Vec::<coaching_sessions::Model>::new()])
            .into_connection();

        let config = test_config(&server.url());
        let (publisher, recorded) = recording_publisher();
        create(
            &db,
            &config,
            &publisher,
            session.clone(),
            Id::new_v4(),
            Some(Duration::default()),
        )
        .await?;

        let events = recorded.lock().unwrap();
        assert_eq!(events.len(), 1, "expected one link event, got {events:?}");
        match &events[0] {
            DomainEvent::CoachingSessionGoalCreated {
                coaching_relationship_id,
                coaching_session_id,
                goal_id,
                notify_user_ids,
            } => {
                assert_eq!(*coaching_relationship_id, relationship.id);
                assert_eq!(*coaching_session_id, session.id);
                assert_eq!(*goal_id, goal.id);
                assert_eq!(notify_user_ids, &vec![coach_id, relationship.coachee_id]);
            }
            other => panic!("expected CoachingSessionGoalCreated, got {other:?}"),
        }

        Ok(())
    }

    /// Creating a session under an archived org fails with `OrganizationArchived`
    /// before any Tiptap/meeting side effects run.
    #[tokio::test]
    async fn create_rejects_archived_organization() {
        let now = chrono::Utc::now();
        let org = organizations::Model {
            archived_at: Some(now.into()),
            archived_by: Some(Id::new_v4()),
            ..test_organization()
        };
        let coach_id = Id::new_v4();
        let relationship = test_coaching_relationship(coach_id, org.id);
        let session = test_session(relationship.id, None);

        // Only relationship + org are queried; guard returns before any insert.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![relationship.clone()]])
            .append_query_results(vec![vec![org.clone()]])
            .into_connection();

        let config = test_config("http://unused.test");
        let (publisher, _recorded) = recording_publisher();
        let result = create(
            &db,
            &config,
            &publisher,
            session,
            Id::new_v4(),
            Some(Duration::default()),
        )
        .await;

        let err = result.expect_err("expected archived-org rejection");
        assert!(matches!(
            err.error_kind,
            DomainErrorKind::Internal(InternalErrorKind::Entity(
                EntityErrorKind::OrganizationArchived
            ))
        ));
    }

    /// A prior session with a Deferred topic carries that topic forward at create
    /// and publishes a `TopicsChanged` scoped to coach + coachee, alongside the
    /// usual (here empty) goal events.
    #[tokio::test]
    async fn create_carries_over_prior_session_deferred_topics_and_publishes_topics_changed(
    ) -> Result<(), Error> {
        let mut server = Server::new_async().await;
        let _tiptap_mock = server
            .mock("POST", mockito::Matcher::Any)
            .with_status(200)
            .create_async()
            .await;

        let org = test_organization();
        let coach_id = Id::new_v4();
        let relationship = test_coaching_relationship(coach_id, org.id);
        let session = test_session(relationship.id, None);

        let now = chrono::Utc::now();
        let prior = coaching_sessions::Model {
            id: Id::new_v4(),
            date: chrono::NaiveDate::from_ymd_opt(2025, 1, 1).unwrap().into(),
            ..session.clone()
        };
        let deferred_topic = crate::coaching_session_topics::Model {
            id: Id::new_v4(),
            coaching_session_id: prior.id,
            body: "Deferred topic".to_string(),
            user_id: Id::new_v4(),
            display_order: 0,
            status: crate::topic_status::Status::Deferred,
            moved_from_session_id: None,
            undo_snapshot: None,
            deleted_at: None,
            created_at: now.into(),
            updated_at: now.into(),
        };
        let moved_topic = crate::coaching_session_topics::Model {
            coaching_session_id: session.id,
            status: crate::topic_status::Status::Open,
            moved_from_session_id: Some(prior.id),
            display_order: 0,
            ..deferred_topic.clone()
        };

        // relationship → organization → coachee membership → session INSERT → in-progress
        // goals SELECT (empty, no goal event) → find_prior_session (returns prior) →
        // move_deferred_to_session source SELECT (one Deferred topic) → target SELECT
        // (empty, for base) → UPDATE (the moved topic).
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // the notice stamp
            .append_exec_results([exec_ok()])
            .append_query_results(vec![vec![relationship.clone()]])
            .append_query_results(vec![vec![org.clone()]])
            .append_query_results([both_participants_are_members(&relationship)])
            .append_query_results(vec![vec![session.clone()]])
            .append_query_results(vec![Vec::<goals::Model>::new()])
            .append_query_results(vec![vec![prior.clone()]])
            .append_query_results(vec![vec![deferred_topic.clone()]])
            .append_query_results(vec![Vec::<crate::coaching_session_topics::Model>::new()])
            .append_query_results(vec![vec![moved_topic.clone()]])
            .into_connection();

        let config = test_config(&server.url());
        let (publisher, recorded) = recording_publisher();
        create(
            &db,
            &config,
            &publisher,
            session.clone(),
            Id::new_v4(),
            Some(Duration::default()),
        )
        .await?;

        let events = recorded.lock().unwrap();
        // The move announces both sessions: this session (dest) then the prior (origin).
        let topics_changed: Vec<Id> = events
            .iter()
            .filter_map(|e| match e {
                DomainEvent::TopicsChanged {
                    coaching_session_id,
                    notify_user_ids,
                } => {
                    assert_eq!(notify_user_ids, &vec![coach_id, relationship.coachee_id]);
                    Some(*coaching_session_id)
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            topics_changed,
            vec![session.id, prior.id],
            "expected TopicsChanged for this session then the prior, got {events:?}"
        );

        Ok(())
    }

    /// When no provider is set, the oauth credentials lookup is skipped entirely.
    #[tokio::test]
    async fn create_without_provider_skips_oauth_lookup() -> Result<(), Error> {
        let mut server = Server::new_async().await;

        let _tiptap_mock = server
            .mock("POST", mockito::Matcher::Any)
            .with_status(200)
            .create_async()
            .await;

        let org = test_organization();
        let coach_id = Id::new_v4();
        let relationship = test_coaching_relationship(coach_id, org.id);
        let session = test_session(relationship.id, None);

        // Queries: relationship SELECT, organization SELECT, coachee membership, session
        // INSERT, in-progress goals SELECT (for link_in_progress_goals_to_session).
        // No oauth_connections query because provider is None.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // the notice stamp
            .append_exec_results([exec_ok()])
            .append_query_results(vec![vec![relationship.clone()]])
            .append_query_results(vec![vec![org.clone()]])
            .append_query_results([both_participants_are_members(&relationship)])
            .append_query_results(vec![vec![session.clone()]])
            .append_query_results(vec![Vec::<goals::Model>::new()])
            // find_prior_session → None, so topics carry-over no-ops.
            .append_query_results(vec![Vec::<coaching_sessions::Model>::new()])
            .into_connection();

        let config = test_config(&server.url());
        let result = create(
            &db,
            &config,
            &EventPublisher::new(),
            session.clone(),
            Id::new_v4(),
            Some(Duration::default()),
        )
        .await?;

        assert!(result.meeting_url.is_none());
        Ok(())
    }

    /// Create checks membership once and hands the answer to hydration and the invite.
    #[tokio::test]
    async fn m5_03_create_checks_membership_once() -> Result<(), Error> {
        let mut server = Server::new_async().await;
        let _tiptap_mock = server
            .mock("POST", mockito::Matcher::Any)
            .with_status(200)
            .create_async()
            .await;

        let org = test_organization();
        let relationship = test_coaching_relationship(Id::new_v4(), org.id);
        let session = test_session(relationship.id, None);

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // the notice stamp
            .append_exec_results([exec_ok()])
            .append_query_results(vec![vec![relationship.clone()]])
            .append_query_results(vec![vec![org.clone()]])
            .append_query_results([both_participants_are_members(&relationship)])
            .append_query_results(vec![vec![session.clone()]])
            .append_query_results(vec![Vec::<goals::Model>::new()])
            .append_query_results(vec![Vec::<coaching_sessions::Model>::new()])
            .into_connection();

        create(
            &db,
            &test_config(&server.url()),
            &EventPublisher::new(),
            session,
            Id::new_v4(),
            Some(Duration::default()),
        )
        .await?;

        let log = db.into_transaction_log();
        assert_eq!(membership_statements(&log), 1, "{log:?}");
        Ok(())
    }

    /// Creates a session between two members, its invite loads answered by `loads`, and
    /// returns the SQL of each logged transaction.
    async fn create_statements(
        loads: impl FnOnce(MockDatabase, &coaching_relationships::Model) -> MockDatabase,
    ) -> Vec<Vec<String>> {
        let mut server = Server::new_async().await;
        let _tiptap_mock = server
            .mock("POST", mockito::Matcher::Any)
            .with_status(200)
            .create_async()
            .await;
        let config = Config::from_args([
            "test",
            "--tiptap-auth-key=test-auth-key",
            &format!("--tiptap-url={}", server.url()),
            "--frontend-base-url=https://app.example.com",
        ]);
        let org = test_organization();
        let (coach, coachee) = (
            user_with_email("coach@example.com"),
            user_with_email("coachee@example.com"),
        );
        let relationship = coaching_relationships::Model {
            coach_id: coach.id,
            coachee_id: coachee.id,
            ..test_coaching_relationship(coach.id, org.id)
        };
        let session = coaching_sessions::Model {
            date: chrono::Utc::now().naive_utc() + chrono::Duration::days(7),
            ..test_session(relationship.id, None)
        };

        let reads = MockDatabase::new(DatabaseBackend::Postgres)
            // the notice stamp, a lock per conversation and the outbox write
            .append_exec_results([exec_ok(), exec_ok(), exec_ok(), exec_ok()])
            .append_query_results(vec![vec![relationship.clone()]])
            .append_query_results(vec![vec![org.clone()]])
            .append_query_results([both_participants_are_members(&relationship)]);
        // Then the insert, the goals to link and the prior session to move topics from.
        let db = loads(reads, &relationship)
            .append_query_results(vec![vec![session.clone()]])
            .append_query_results(vec![Vec::<goals::Model>::new()])
            .append_query_results(vec![Vec::<coaching_sessions::Model>::new()])
            .into_connection();

        create(
            &db,
            &config,
            &EventPublisher::new(),
            session,
            coach.id,
            Some(Duration::default()),
        )
        .await
        .expect("the session is created");

        db.into_transaction_log()
            .iter()
            .map(|txn| {
                txn.statements()
                    .iter()
                    .map(|statement| statement.sql.clone())
                    .collect()
            })
            .collect()
    }

    /// The logged transaction holding the session INSERT.
    fn create_transaction(log: &[Vec<String>]) -> &[String] {
        log.iter()
            .find(|sql| {
                sql.iter().any(|q| {
                    q.starts_with(r#"INSERT INTO "refactor_platform"."coaching_sessions""#)
                })
            })
            .unwrap_or_else(|| panic!("no session INSERT: {log:?}"))
    }

    /// Whether `sql` reads what the invite emails name.
    fn reads_email_parties(sql: &str) -> bool {
        sql.starts_with("SELECT")
            && ["users", "organizations"]
                .iter()
                .any(|table| sql.contains(&format!(r#"FROM "refactor_platform"."{table}""#)))
    }

    /// A create writes its invites last in its transaction, after hydration and before the
    /// commit, and every read they need runs before it begins: a failed read inside would
    /// abort the transaction, rolling the create back while it reported success.
    #[tokio::test]
    async fn create_writes_its_invites_inside_its_transaction_after_hydration() {
        let log = create_statements(|db, relationship| {
            let user = |id| users::Model {
                id,
                ..user_with_email(&format!("{id}@example.com"))
            };
            db.append_query_results(vec![vec![user(relationship.coach_id)]])
                .append_query_results(vec![vec![user(relationship.coachee_id)]])
        })
        .await;

        let create_txn = create_transaction(&log);
        let enqueued = create_txn
            .iter()
            .position(|q| q.contains(r#"INSERT INTO "refactor_platform"."email_outbox""#));
        let hydrated = create_txn
            .iter()
            .rposition(|q| q.contains(r#"FROM "refactor_platform"."coaching_sessions""#));
        assert!(
            enqueued.is_some() && enqueued > hydrated,
            "the outbox write follows hydration: {create_txn:?}"
        );
        assert!(
            create_txn[hydrated.map_or(0, |at| at + 1)..enqueued.unwrap_or_default()]
                .iter()
                .all(|q| q.contains("pg_advisory_xact_lock")),
            "the invite reads nothing after hydration: {create_txn:?}"
        );
        assert_eq!(
            enqueued.map(|at| &create_txn[at + 1..]),
            Some(&["COMMIT".to_string()][..]),
            "nothing follows the outbox write but the commit: {create_txn:?}"
        );
        assert!(
            !create_txn.iter().any(|q| reads_email_parties(q)),
            "the invites' reads run before the transaction: {create_txn:?}"
        );
        assert!(
            log.iter().flatten().any(|q| reads_email_parties(q)),
            "the invites' reads ran: {log:?}"
        );
    }

    /// An invite load that fails costs only the email: the session is still created, with
    /// no outbox row, and its transaction never ran the failed read.
    #[tokio::test]
    async fn a_failed_invite_load_still_creates_without_emails() {
        let log = create_statements(|db, _| {
            db.append_query_errors([sea_orm::DbErr::Custom("down".into())])
        })
        .await;

        let create_txn = create_transaction(&log);
        assert!(
            !create_txn.iter().any(|q| q.contains("email_outbox")),
            "{create_txn:?}"
        );
        assert!(
            !create_txn.iter().any(|q| reads_email_parties(q)),
            "{create_txn:?}"
        );
    }

    /// An owed invite bumps the session, which takes its row lock, before the outbox locks
    /// the conversation and writes, then settles the owed row, all in one transaction.
    #[tokio::test]
    async fn an_owed_invite_bumps_writes_and_settles_in_one_transaction() {
        let org = test_organization();
        let (coach, coachee) = (
            user_with_email("coach@example.com"),
            user_with_email("coachee@example.com"),
        );
        let relationship = coaching_relationships::Model {
            coach_id: coach.id,
            coachee_id: coachee.id,
            ..test_coaching_relationship(coach.id, org.id)
        };
        let session = coaching_sessions::Model {
            date: chrono::Utc::now().naive_utc() + chrono::Duration::days(7),
            ..test_session(relationship.id, None)
        };
        let bumped = coaching_sessions::Model {
            ical_sequence: session.ical_sequence + 1,
            ..session.clone()
        };
        let claimed = coaching_session_pending_invite::Claimed {
            id: Id::new_v4(),
            user_id: coachee.id,
            target: coaching_session_pending_invite::Target::Session(session.id),
            claim_id: Id::new_v4(),
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![session.clone()]])
            .append_query_results(vec![vec![relationship.clone()]])
            .append_query_results([both_participants_are_members(&relationship)])
            .append_query_results(vec![vec![coach]])
            .append_query_results(vec![vec![coachee]])
            .append_query_results(vec![vec![org]])
            .append_query_results(vec![Vec::<crate::coaching_session_topics::Model>::new()])
            .append_query_results(vec![Vec::<goals::Model>::new()])
            .append_query_results(vec![Vec::<entity_api::actions::Model>::new()])
            .append_query_results(vec![vec![bumped]])
            // the conversation lock, the outbox write and the settled row
            .append_exec_results([exec_ok(), exec_ok(), exec_ok()])
            .into_connection();

        enqueue_owed_invite(
            &db,
            &Config::from_args(["test", "--frontend-base-url=https://app.example.com"]),
            session.id,
            &claimed,
        )
        .await
        .expect("the invite is written");

        let log = db.into_transaction_log();
        let txn = log
            .iter()
            .map(|txn| {
                txn.statements()
                    .iter()
                    .map(|statement| statement.sql.clone())
                    .collect::<Vec<_>>()
            })
            .find(|sql| sql.iter().any(|q| q.contains("email_outbox")))
            .unwrap_or_else(|| panic!("no outbox write: {log:?}"));
        let at = |needle: &str| {
            txn.iter()
                .position(|q| q.contains(needle))
                .unwrap_or_else(|| panic!("no {needle}: {txn:?}"))
        };
        let bump = at(r#"UPDATE "refactor_platform"."coaching_sessions""#);
        let lock = at("pg_advisory_xact_lock");
        let write = at(r#"INSERT INTO "refactor_platform"."email_outbox""#);
        let settle = at(r#"DELETE FROM "refactor_platform"."coaching_session_pending_invites""#);
        assert!(bump < lock && lock < write && write < settle, "{txn:?}");
    }

    /// An in-progress goal of `relationship` and its link to `session`.
    fn carried_goal(
        relationship: &coaching_relationships::Model,
        session: &coaching_sessions::Model,
    ) -> (goals::Model, entity_api::coaching_sessions_goals::Model) {
        let now = chrono::Utc::now();
        let goal = goals::Model {
            id: Id::new_v4(),
            coaching_relationship_id: relationship.id,
            created_in_session_id: None,
            user_id: relationship.coachee_id,
            title: Some("Carried-forward goal".to_string()),
            body: None,
            status: entity_api::status::Status::InProgress,
            status_changed_at: None,
            completed_at: None,
            target_date: None,
            created_at: now.into(),
            updated_at: now.into(),
        };
        let link = entity_api::coaching_sessions_goals::Model {
            id: Id::new_v4(),
            coaching_session_id: session.id,
            goal_id: goal.id,
            created_at: now.into(),
            updated_at: now.into(),
        };
        (goal, link)
    }

    /// The `notify_user_ids` of every published event.
    fn notified(events: &[DomainEvent]) -> Vec<Vec<Id>> {
        events
            .iter()
            .map(|event| match event {
                DomainEvent::CoachingSessionGoalCreated {
                    notify_user_ids, ..
                }
                | DomainEvent::TopicsChanged {
                    notify_user_ids, ..
                } => notify_user_ids.clone(),
                other => panic!("unexpected event {other:?}"),
            })
            .collect()
    }

    /// M5-07: with the coach removed, create's events notify only the coachee.
    #[tokio::test]
    async fn m5_07_create_notifies_only_current_members() -> Result<(), Error> {
        let mailbox = Mailbox::new().await;
        let org = test_organization();
        let (coach, coachee) = (
            user_with_email("coach@example.com"),
            user_with_email("coachee@example.com"),
        );
        let relationship = coaching_relationships::Model {
            coach_id: coach.id,
            coachee_id: coachee.id,
            ..test_coaching_relationship(coach.id, org.id)
        };
        let session = coaching_sessions::Model {
            date: chrono::Utc::now().naive_utc() + chrono::Duration::days(7),
            ..test_session(relationship.id, None)
        };
        let (goal, link) = carried_goal(&relationship, &session);

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // the notice stamp, the invite's conversation lock and its outbox write
            .append_exec_results([exec_ok(), exec_ok(), exec_ok()])
            .append_query_results(vec![vec![relationship.clone()]])
            .append_query_results(vec![vec![org.clone()]])
            .append_query_results([members(&[coachee.id])])
            // the invite: both users
            .append_query_results(vec![vec![coach]])
            .append_query_results(vec![vec![coachee.clone()]])
            .append_query_results(vec![vec![session.clone()]])
            .append_query_results(vec![vec![goal]])
            .append_query_results(vec![vec![link]])
            .append_query_results(vec![Vec::<coaching_sessions::Model>::new()])
            .into_connection();

        let (publisher, recorded) = recording_publisher();
        create(
            &db,
            &mailbox.config(),
            &publisher,
            session,
            Id::new_v4(),
            Some(Duration::default()),
        )
        .await?;

        assert_eq!(
            notified(&recorded.lock().unwrap()),
            [vec![coachee.id]],
            "the carried goal's event"
        );
        Ok(())
    }

    /// M5-11: lazy hydration notifies only the members it finds.
    #[tokio::test]
    async fn m5_11_ensure_hydrated_notifies_only_current_members() -> Result<(), Error> {
        let mailbox = Mailbox::new().await;
        let org = test_organization();
        let relationship = test_coaching_relationship(Id::new_v4(), org.id);
        let session = coaching_sessions::Model {
            hydrated_at: None,
            ..test_session(relationship.id, None)
        };
        let (goal, link) = carried_goal(&relationship, &session);

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // advisory lock, then the re-read under it
            .append_exec_results(vec![exec_ok()])
            .append_query_results(vec![vec![session.clone()]])
            .append_query_results(vec![vec![relationship.clone()]])
            .append_query_results(vec![vec![org]])
            // the coach left, so no account is looked up and no meeting URL is made
            .append_query_results([members(&[relationship.coachee_id])])
            .append_query_results(vec![vec![goal]])
            .append_query_results(vec![vec![link]])
            .append_query_results(vec![Vec::<coaching_sessions::Model>::new()])
            .append_query_results(vec![vec![session.clone()]])
            .into_connection();

        let (publisher, recorded) = recording_publisher();
        ensure_hydrated(&db, &mailbox.config(), &publisher, session).await?;

        assert_eq!(
            notified(&recorded.lock().unwrap()),
            [vec![relationship.coachee_id]]
        );
        Ok(())
    }

    /// SQLite cannot take the advisory lock, so the hydrating write is checked instead: a
    /// reused link records the coach as its creator, and the scheduler is not written.
    #[tokio::test]
    async fn ensure_hydrated_reusing_a_link_records_the_coach_as_its_creator() -> Result<(), Error>
    {
        let mut server = Server::new_async().await;
        let _tiptap_mock = server
            .mock("POST", mockito::Matcher::Any)
            .with_status(200)
            .create_async()
            .await;
        let org = test_organization();
        let coach_id = Id::new_v4();
        let relationship = test_coaching_relationship(coach_id, org.id);
        let session = coaching_sessions::Model {
            hydrated_at: None,
            scheduled_by_user_id: Id::new_v4(),
            ..test_session(relationship.id, None)
        };
        let url = "https://meet.google.com/existing-url".to_string();
        let earlier = coaching_sessions::Model {
            id: Id::new_v4(),
            meeting_url: Some(url.clone()),
            ..test_session(relationship.id, Some(Provider::Google))
        };
        let now = chrono::Utc::now();
        let connection = oauth_connections::Model {
            id: Id::new_v4(),
            user_id: coach_id,
            provider: Provider::Google,
            external_account_id: None,
            external_email: None,
            access_token: "encrypted".to_string(),
            refresh_token: None,
            token_expires_at: None,
            token_type: "Bearer".to_string(),
            scopes: String::new(),
            created_at: now.into(),
            updated_at: now.into(),
        };
        let hydrated = coaching_sessions::Model {
            hydrated_at: Some(now.into()),
            meeting_url: Some(url),
            provider: Some(Provider::Google),
            meeting_url_created_by_user_id: Some(coach_id),
            ..session.clone()
        };

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // advisory lock, then the re-read under it
            .append_exec_results(vec![exec_ok()])
            .append_query_results(vec![vec![session.clone()]])
            .append_query_results(vec![vec![relationship.clone()]])
            .append_query_results(vec![vec![org]])
            .append_query_results([both_participants_are_members(&relationship)])
            .append_query_results(vec![vec![connection]])
            .append_query_results(vec![vec![earlier]])
            .append_query_results(vec![Vec::<goals::Model>::new()])
            .append_query_results(vec![Vec::<coaching_sessions::Model>::new()])
            .append_query_results(vec![vec![hydrated]])
            .into_connection();

        ensure_hydrated(
            &db,
            &test_config(&server.url()),
            &EventPublisher::new(),
            session,
        )
        .await?;

        let log = db.into_transaction_log();
        let hydration = log
            .iter()
            .flat_map(|txn| txn.statements())
            .find(|s| {
                s.sql
                    .starts_with(r#"UPDATE "refactor_platform"."coaching_sessions""#)
            })
            .expect("the session is marked hydrated");
        let set_clause = hydration
            .sql
            .split(" WHERE ")
            .next()
            .expect("an UPDATE has a SET clause");
        assert!(
            set_clause.contains(r#""meeting_url_created_by_user_id""#),
            "{set_clause}"
        );
        assert!(
            !set_clause.contains(r#""scheduled_by_user_id""#),
            "{set_clause}"
        );
        assert!(
            format!("{:?}", hydration.values).contains(&coach_id.to_string()),
            "the creator is the coach: {:?}",
            hydration.values
        );
        Ok(())
    }

    /// 32 bytes hex, the shape `encryption::encrypt` expects.
    const ENCRYPTION_KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const MEET_LINK: &str = "https://meet.google.com/new-link-abc";

    /// `user_id`'s Google connection, its access token `token`, never expiring.
    fn google_connection(user_id: Id, token: &str) -> oauth_connections::Model {
        let now = chrono::Utc::now();
        oauth_connections::Model {
            id: Id::new_v4(),
            user_id,
            provider: Provider::Google,
            external_account_id: None,
            external_email: None,
            access_token: encryption::encrypt(token, ENCRYPTION_KEY).expect("the token encrypts"),
            refresh_token: None,
            token_expires_at: None,
            token_type: "Bearer".to_string(),
            scopes: String::new(),
            created_at: now.into(),
            updated_at: now.into(),
        }
    }

    /// A Tiptap and Google Meet stand-in, where a space is made only with the access token
    /// `token` and `spaces` times, and the config that points at it.
    async fn documents_and_meet(token: &str, spaces: usize) -> (ServerGuard, Mock, Config) {
        let mut server = Server::new_async().await;
        server
            .mock("POST", Matcher::Regex("^/api/documents/".to_string()))
            .with_status(200)
            .create_async()
            .await;
        let meet = server
            .mock("POST", "/spaces")
            .match_header("authorization", format!("Bearer {token}").as_str())
            .with_status(200)
            .with_body(format!(
                r#"{{"name":"spaces/abc","meetingUri":"{MEET_LINK}","meetingCode":"new-link-abc"}}"#
            ))
            .expect(spaces)
            .create_async()
            .await;
        let config = Config::from_args([
            "test".to_string(),
            "--tiptap-auth-key=test-auth-key".to_string(),
            format!("--tiptap-url={}", server.url()),
            format!("--google-meet-api-url={}", server.url()),
            format!("--encryption-key={ENCRYPTION_KEY}"),
            "--google-client-id=client-id".to_string(),
            "--google-client-secret=client-secret".to_string(),
            "--google-redirect-uri=https://app.example.com/oauth/google/callback".to_string(),
        ]);
        (server, meet, config)
    }

    /// An unhydrated session on `relationship` scheduled by `scheduler_id`, and the row the
    /// hydrating UPDATE returns.
    fn unhydrated_session(
        relationship: &coaching_relationships::Model,
        scheduler_id: Id,
    ) -> (coaching_sessions::Model, coaching_sessions::Model) {
        let session = coaching_sessions::Model {
            hydrated_at: None,
            scheduled_by_user_id: scheduler_id,
            ..test_session(relationship.id, None)
        };
        let hydrated = coaching_sessions::Model {
            hydrated_at: Some(chrono::Utc::now().into()),
            ..session.clone()
        };
        (session, hydrated)
    }

    /// Every statement the mock database saw.
    fn statements(log: &[Transaction]) -> Vec<&Statement> {
        log.iter().flat_map(|txn| txn.statements()).collect()
    }

    /// The UPDATE that marks the session hydrated.
    fn hydrating_update(log: &[Transaction]) -> String {
        statements(log)
            .into_iter()
            .find(|s| {
                s.sql
                    .starts_with(r#"UPDATE "refactor_platform"."coaching_sessions""#)
            })
            .map(|s| format!("{:?}", s.values))
            .expect("the session is marked hydrated")
    }

    /// Whether any OAuth connection lookup named `user_id`.
    fn looked_up_connection_of(log: &[Transaction], user_id: Id) -> bool {
        statements(log).into_iter().any(|s| {
            s.sql.contains(r#""oauth_connections""#)
                && format!("{:?}", s.values).contains(&user_id.to_string())
        })
    }

    /// A colleague relationship between `a` and `b`.
    fn colleagues(a: Id, b: Id, organization_id: Id) -> coaching_relationships::Model {
        coaching_relationships::Model {
            coachee_id: b,
            kind: crate::coaching_relationship_kind::Kind::Colleague,
            ..test_coaching_relationship(a, organization_id)
        }
    }

    /// SCHED-21: B scheduled the series and has since left the organization, so first-read
    /// hydration makes the link with A's account and never reads B's connection.
    #[tokio::test]
    async fn hydration_links_with_the_remaining_colleagues_account_when_the_scheduler_left(
    ) -> Result<(), Error> {
        let (a, b) = (Id::new_v4(), Id::new_v4());
        let org = test_organization();
        let relationship = colleagues(a, b, org.id);
        let (session, hydrated) = unhydrated_session(&relationship, b);
        let a_connection = google_connection(a, "a-token");
        let (_server, meet, config) = documents_and_meet("a-token", 1).await;

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // advisory lock, then the re-read under it
            .append_exec_results(vec![exec_ok()])
            .append_query_results(vec![vec![session.clone()]])
            .append_query_results(vec![vec![relationship.clone()]])
            .append_query_results(vec![vec![org]])
            .append_query_results([members(&[a])])
            // A's connection picks the provider, then no reusable link, then A's credentials
            .append_query_results(vec![vec![a_connection.clone()]])
            .append_query_results(vec![Vec::<coaching_sessions::Model>::new()])
            .append_query_results(vec![vec![a_connection.clone()]])
            .append_query_results(vec![vec![a_connection]])
            .append_query_results(vec![Vec::<goals::Model>::new()])
            .append_query_results(vec![Vec::<coaching_sessions::Model>::new()])
            .append_query_results(vec![vec![hydrated]])
            .into_connection();

        ensure_hydrated(&db, &config, &EventPublisher::new(), session).await?;

        meet.assert_async().await;
        let log = db.into_transaction_log();
        let update = hydrating_update(&log);
        assert!(update.contains(MEET_LINK), "{update}");
        assert!(
            update.contains(&a.to_string()),
            "A is the creator: {update}"
        );
        assert!(!looked_up_connection_of(&log, b), "B's connection is read");
        Ok(())
    }

    /// SCHED-21: with the scheduler gone and the remaining colleague unconnected, hydration
    /// still succeeds, with no link.
    #[tokio::test]
    async fn hydration_makes_no_link_when_no_remaining_colleague_is_connected() -> Result<(), Error>
    {
        let (a, b) = (Id::new_v4(), Id::new_v4());
        let org = test_organization();
        let relationship = colleagues(a, b, org.id);
        let (session, hydrated) = unhydrated_session(&relationship, b);
        let (_server, meet, config) = documents_and_meet("b-token", 0).await;

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // advisory lock, then the re-read under it
            .append_exec_results(vec![exec_ok()])
            .append_query_results(vec![vec![session.clone()]])
            .append_query_results(vec![vec![relationship.clone()]])
            .append_query_results(vec![vec![org]])
            .append_query_results([members(&[a])])
            // A has no connection
            .append_query_results(vec![Vec::<oauth_connections::Model>::new()])
            .append_query_results(vec![Vec::<goals::Model>::new()])
            .append_query_results(vec![Vec::<coaching_sessions::Model>::new()])
            .append_query_results(vec![vec![hydrated]])
            .into_connection();

        ensure_hydrated(&db, &config, &EventPublisher::new(), session).await?;

        meet.assert_async().await;
        let log = db.into_transaction_log();
        let update = hydrating_update(&log);
        assert!(!update.contains(MEET_LINK), "{update}");
        assert!(!looked_up_connection_of(&log, b), "B's connection is read");
        Ok(())
    }

    /// SCHED-21: a coach who left gets no link made with their account on hydration; a
    /// coach still in the organization gets one, as before.
    #[tokio::test]
    async fn hydration_links_with_the_coachs_account_only_while_the_coach_is_a_member(
    ) -> Result<(), Error> {
        for coach_is_member in [false, true] {
            let org = test_organization();
            let coach_id = Id::new_v4();
            let relationship = test_coaching_relationship(coach_id, org.id);
            let (session, hydrated) = unhydrated_session(&relationship, coach_id);
            let connection = google_connection(coach_id, "coach-token");
            let (_server, meet, config) =
                documents_and_meet("coach-token", usize::from(coach_is_member)).await;

            let locked = MockDatabase::new(DatabaseBackend::Postgres)
                // advisory lock, then the re-read under it
                .append_exec_results(vec![exec_ok()])
                .append_query_results(vec![vec![session.clone()]])
                .append_query_results(vec![vec![relationship.clone()]])
                .append_query_results(vec![vec![org]]);
            let db = match coach_is_member {
                true => locked
                    .append_query_results([both_participants_are_members(&relationship)])
                    .append_query_results(vec![vec![connection.clone()]])
                    .append_query_results(vec![Vec::<coaching_sessions::Model>::new()])
                    .append_query_results(vec![vec![connection.clone()]])
                    .append_query_results(vec![vec![connection]]),
                false => locked.append_query_results([members(&[relationship.coachee_id])]),
            }
            .append_query_results(vec![Vec::<goals::Model>::new()])
            .append_query_results(vec![Vec::<coaching_sessions::Model>::new()])
            .append_query_results(vec![vec![hydrated]])
            .into_connection();

            ensure_hydrated(&db, &config, &EventPublisher::new(), session).await?;

            meet.assert_async().await;
            let log = db.into_transaction_log();
            let update = hydrating_update(&log);
            assert_eq!(update.contains(MEET_LINK), coach_is_member, "{update}");
            assert_eq!(
                update.contains(&coach_id.to_string()),
                coach_is_member,
                "the coach is the creator only while a member: {update}"
            );
            assert_eq!(looked_up_connection_of(&log, coach_id), coach_is_member);
        }
        Ok(())
    }

    /// When provider is set, credentials exist, and a previous session in the same
    /// relationship already has a meeting URL for that provider, the existing URL is
    /// reused instead of creating a new Google Meet space.
    #[tokio::test]
    async fn create_with_provider_reuses_existing_meeting_url() -> Result<(), Error> {
        let mut server = Server::new_async().await;

        let _tiptap_mock = server
            .mock("POST", mockito::Matcher::Any)
            .with_status(200)
            .create_async()
            .await;

        let org = test_organization();
        let coach_id = Id::new_v4();
        let relationship = test_coaching_relationship(coach_id, org.id);
        let session = test_session(relationship.id, Some(Provider::Google));

        // An older session in the same relationship that already has a Google Meet URL
        let existing_session_with_url = coaching_sessions::Model {
            id: Id::new_v4(),
            coaching_relationship_id: relationship.id,
            coaching_session_series_id: None,
            ical_sequence: 0,
            ical_recurrence_id: None,
            collab_document_name: Some("old-doc".to_string()),
            date: chrono::NaiveDate::from_ymd_opt(2025, 1, 1).unwrap().into(),
            duration_minutes: crate::duration::Duration::default_minutes(),
            title: None,
            meeting_url: Some("https://meet.google.com/existing-url".to_string()),
            provider: Some(Provider::Google),
            created_at: chrono::DateTime::parse_from_rfc3339("2025-01-01T00:00:00Z").unwrap(),
            updated_at: chrono::DateTime::parse_from_rfc3339("2025-01-01T00:00:00Z").unwrap(),
            hydrated_at: Some(
                chrono::DateTime::parse_from_rfc3339("2025-01-01T00:00:00Z").unwrap(),
            ),
            scheduled_by_user_id: Id::nil(),
            meeting_url_created_by_user_id: None,
        };

        // The session as the DB would return it after INSERT (with the reused meeting URL)
        let saved_session = coaching_sessions::Model {
            meeting_url: Some("https://meet.google.com/existing-url".to_string()),
            ..session.clone()
        };

        // Query sequence:
        // 1. relationship SELECT
        // 2. organization SELECT
        // 3. coachee membership
        // 4. find_meeting_url_by_relationship_and_provider → returns existing session
        //    (no oauth lookup or Meet API call needed!)
        // 5. session INSERT → returns saved_session with the reused meeting_url
        // 6. in-progress goals SELECT
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // the notice stamp
            .append_exec_results([exec_ok()])
            .append_query_results(vec![vec![relationship.clone()]])
            .append_query_results(vec![vec![org.clone()]])
            .append_query_results([both_participants_are_members(&relationship)])
            .append_query_results(vec![vec![existing_session_with_url]])
            .append_query_results(vec![vec![saved_session]])
            .append_query_results(vec![Vec::<goals::Model>::new()])
            // find_prior_session → None, so topics carry-over no-ops.
            .append_query_results(vec![Vec::<coaching_sessions::Model>::new()])
            .into_connection();

        let config = test_config(&server.url());
        let result = create(
            &db,
            &config,
            &EventPublisher::new(),
            session,
            Id::new_v4(),
            Some(Duration::default()),
        )
        .await?;

        assert_eq!(
            result.meeting_url,
            Some("https://meet.google.com/existing-url".to_string())
        );
        Ok(())
    }

    /// When provider is set but the coach has no OAuth credentials, meeting creation
    /// is skipped and the session is created successfully without a meeting URL.
    #[tokio::test]
    async fn create_with_provider_but_no_credentials_skips_meeting_creation() -> Result<(), Error> {
        let mut server = Server::new_async().await;

        let _tiptap_mock = server
            .mock("POST", mockito::Matcher::Any)
            .with_status(200)
            .create_async()
            .await;

        let org = test_organization();
        let coach_id = Id::new_v4();
        let relationship = test_coaching_relationship(coach_id, org.id);
        let session = test_session(relationship.id, Some(Provider::Google));

        // 7 queries: relationship, organization, coachee membership,
        // find_meeting_url (empty = no reusable URL),
        // oauth_connection (empty = no credentials),
        // session INSERT, in-progress goals SELECT.
        // No Google Meet API call should occur.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // the notice stamp
            .append_exec_results([exec_ok()])
            .append_query_results(vec![vec![relationship.clone()]])
            .append_query_results(vec![vec![org.clone()]])
            .append_query_results([both_participants_are_members(&relationship)])
            .append_query_results::<coaching_sessions::Model, Vec<coaching_sessions::Model>, _>(
                vec![vec![]],
            )
            .append_query_results::<oauth_connections::Model, Vec<oauth_connections::Model>, _>(
                vec![vec![]],
            )
            .append_query_results(vec![vec![session.clone()]])
            .append_query_results(vec![Vec::<goals::Model>::new()])
            // find_prior_session → None, so topics carry-over no-ops.
            .append_query_results(vec![Vec::<coaching_sessions::Model>::new()])
            .into_connection();

        let config = test_config(&server.url());
        let result = create(
            &db,
            &config,
            &EventPublisher::new(),
            session.clone(),
            Id::new_v4(),
            Some(Duration::default()),
        )
        .await?;

        assert!(result.meeting_url.is_none());
        Ok(())
    }

    /// Covers the post-lock re-check branch: when the re-fetch under the lock
    /// returns an already-hydrated row, hydration commits and returns without
    /// touching Tiptap. Does not exercise lock contention itself (MockDatabase
    /// has no advisory-lock semantics); true concurrency is an integration test.
    #[tokio::test]
    async fn ensure_hydrated_short_circuits_when_refetch_under_lock_finds_row_hydrated(
    ) -> Result<(), Error> {
        let mut server = Server::new_async().await;
        let config = test_config(&server.url());
        let _tiptap_mock = server
            .mock("POST", mockito::Matcher::Any)
            .with_status(500)
            .expect(0)
            .create_async()
            .await;

        let input = coaching_sessions::Model {
            hydrated_at: None,
            ..test_session(Id::new_v4(), None)
        };
        let hydrated_row = coaching_sessions::Model {
            hydrated_at: Some(chrono::Utc::now().into()),
            ..input.clone()
        };

        // Sequence under the lock: pg_advisory_xact_lock exec → SELECT
        // (re-fetch returns the already-hydrated row) → COMMIT. No further
        // DB calls and no Tiptap traffic.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_exec_results(vec![sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .append_query_results(vec![vec![hydrated_row.clone()]])
            .into_connection();

        let result = ensure_hydrated(&db, &config, &EventPublisher::new(), input.clone()).await?;
        assert_eq!(result.id, input.id);
        assert!(result.hydrated_at.is_some());
        Ok(())
    }

    /// A post-create failure surfaces the error but must NOT delete the document.
    /// The name is the session's permanent id-derived name, so the doc is left for
    /// the next attempt to adopt (409-as-success). Deleting it would be unsafe: a
    /// concurrent attempt may have already adopted and committed the same doc.
    #[tokio::test]
    async fn ensure_hydrated_keeps_tiptap_doc_when_post_create_step_fails() {
        let mut server = Server::new_async().await;
        let config = test_config(&server.url());

        let doc_path = mockito::Matcher::Regex(r"^/api/documents/.+".to_string());
        let _create_mock = server
            .mock("POST", doc_path.clone())
            .with_status(200)
            .expect(1)
            .create_async()
            .await;
        let delete_mock = server
            .mock("DELETE", doc_path)
            .with_status(204)
            .expect(0)
            .create_async()
            .await;

        let org = test_organization();
        let relationship = test_coaching_relationship(Id::new_v4(), org.id);
        let input = coaching_sessions::Model {
            hydrated_at: None,
            ..test_session(relationship.id, None)
        };
        let refetched = input.clone();

        // Sequence: advisory_lock exec → re-fetch (not yet hydrated) → relationship
        // → organization → membership → tiptap POST (200) → oauth_connection::find_by_user
        // returns an error → error surfaced, NO cleanup DELETE.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_exec_results(vec![sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .append_query_results(vec![vec![refetched]])
            .append_query_results(vec![vec![relationship.clone()]])
            .append_query_results(vec![vec![org]])
            .append_query_results([both_participants_are_members(&relationship)])
            .append_query_errors(vec![sea_orm::DbErr::Custom(
                "simulated oauth lookup failure".to_string(),
            )])
            .into_connection();

        let result = ensure_hydrated(&db, &config, &EventPublisher::new(), input).await;
        assert!(
            result.is_err(),
            "expected ensure_hydrated to surface the error"
        );

        delete_mock.assert_async().await;
    }

    /// Already-hydrated input short-circuits before any DB or HTTP call: the
    /// MockDatabase has no appended results and the function still returns the
    /// input model unchanged.
    #[tokio::test]
    async fn ensure_hydrated_short_circuits_for_already_hydrated_session() -> Result<(), Error> {
        let mut server = Server::new_async().await;
        let config = test_config(&server.url());
        // Asserts Tiptap is never hit — any HTTP call to mockito server would 404.
        let _tiptap_mock = server
            .mock("POST", mockito::Matcher::Any)
            .with_status(500)
            .expect(0)
            .create_async()
            .await;

        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let session = test_session(Id::new_v4(), None);
        assert!(session.hydrated_at.is_some());

        let result = ensure_hydrated(&db, &config, &EventPublisher::new(), session.clone()).await?;
        assert_eq!(result.id, session.id);
        Ok(())
    }

    #[tokio::test]
    async fn bulk_create_recurring_inserts_rows_with_all_lazy_fields_null() -> Result<(), Error> {
        let relationship_id = Id::new_v4();
        let dates = vec![
            chrono::NaiveDate::from_ymd_opt(2026, 6, 1)
                .unwrap()
                .and_hms_opt(10, 0, 0)
                .unwrap(),
            chrono::NaiveDate::from_ymd_opt(2026, 6, 8)
                .unwrap()
                .and_hms_opt(10, 0, 0)
                .unwrap(),
        ];

        let row_template = coaching_sessions::Model {
            hydrated_at: None,
            ..test_session(relationship_id, None)
        };
        let row1 = coaching_sessions::Model {
            id: Id::new_v4(),
            date: dates[0],
            ..row_template.clone()
        };
        let row2 = coaching_sessions::Model {
            id: Id::new_v4(),
            date: dates[1],
            ..row_template
        };

        // Query sequence: 1 bulk INSERT...RETURNING. Existence of the
        // relationship is the caller's (web layer's) responsibility now.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![row1.clone(), row2.clone()]])
            .into_connection();

        let inserted = bulk_create_recurring(
            &db,
            relationship_id,
            Id::new_v4(),
            Id::new_v4(),
            Id::new_v4(),
            dates,
            Some(Duration::default()),
        )
        .await?;
        assert_eq!(inserted.len(), 2);
        assert!(inserted.iter().all(|s| s.provider.is_none()));
        assert!(inserted.iter().all(|s| s.collab_document_name.is_none()));
        assert!(inserted.iter().all(|s| s.meeting_url.is_none()));
        assert!(inserted.iter().all(|s| s.hydrated_at.is_none()));
        Ok(())
    }

    #[tokio::test]
    async fn delete_unhydrated_session_skips_tiptap_and_succeeds() -> Result<(), Error> {
        let mut server = Server::new_async().await;
        let config = test_config(&server.url());

        let tiptap_mock = server
            .mock("DELETE", mockito::Matcher::Any)
            .with_status(204)
            .expect(0)
            .create_async()
            .await;

        let session = coaching_sessions::Model {
            collab_document_name: None,
            hydrated_at: None,
            ..test_session(Id::new_v4(), None)
        };

        let bumped = coaching_sessions::Model {
            ical_sequence: session.ical_sequence + 1,
            ..session.clone()
        };

        // find_by_id, the image-key read, BEGIN, the SEQUENCE bump
        // (UPDATE ... RETURNING), DELETE, COMMIT.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![session.clone()]])
            .append_query_results(vec![Vec::<coaching_session_images::Model>::new()])
            .append_exec_results(vec![sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .append_query_results(vec![vec![bumped.clone()]])
            .append_exec_results(vec![sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .append_exec_results(vec![sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection();

        delete(&db, &config, session.id, Id::new_v4()).await?;

        tiptap_mock.assert_async().await;
        Ok(())
    }

    /// A cancellation must outrank the invite it supersedes, or a calendar client drops it
    /// as a duplicate and the deleted session stays on both participants' calendars. The
    /// bump therefore has to come from the DB inside the delete transaction, not from
    /// `model.ical_sequence + 1` computed off a read taken before it: an edit committing in
    /// that window would claim the same number. Asserting on SQL rather than on a returned
    /// model, since MockDatabase echoes whatever the test appends.
    #[tokio::test]
    async fn delete_bumps_ical_sequence_in_sql_before_deleting() -> Result<(), Error> {
        let mut server = Server::new_async().await;
        let config = test_config(&server.url());
        let _tiptap = server
            .mock("DELETE", mockito::Matcher::Any)
            .with_status(204)
            .expect(0)
            .create_async()
            .await;

        let session = coaching_sessions::Model {
            collab_document_name: None,
            hydrated_at: None,
            ..test_session(Id::new_v4(), None)
        };
        let bumped = coaching_sessions::Model {
            ical_sequence: session.ical_sequence + 1,
            ..session.clone()
        };

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![session.clone()]])
            .append_query_results(vec![Vec::<coaching_session_images::Model>::new()])
            .append_exec_results(vec![sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .append_query_results(vec![vec![bumped]])
            .append_exec_results(vec![sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .append_exec_results(vec![sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection();

        delete(&db, &config, session.id, Id::new_v4()).await?;

        let sql: Vec<String> = db
            .into_transaction_log()
            .iter()
            .flat_map(|txn| txn.statements())
            .map(|stmt| stmt.sql.clone())
            .collect();

        let bump = sql
            .iter()
            .position(|q| q.contains(r#""ical_sequence" = "ical_sequence" + "#))
            .unwrap_or_else(|| panic!("no self-referential SEQUENCE bump: {sql:?}"));
        let del = sql
            .iter()
            .position(|q| q.contains("DELETE"))
            .unwrap_or_else(|| panic!("no DELETE: {sql:?}"));
        assert!(bump < del, "the bump must precede the delete: {sql:?}");
        Ok(())
    }

    /// The image rows' FK cascades on the session delete, and `storage_key` is the only
    /// pointer to the stored bytes. Reading the keys after the delete finds nothing, so
    /// every object would be stranded in the bucket with no row and no way back.
    #[tokio::test]
    async fn delete_reads_the_image_storage_keys_before_deleting_the_session() -> Result<(), Error>
    {
        let mut server = Server::new_async().await;
        let config = test_config(&server.url());
        let _tiptap = server
            .mock("DELETE", mockito::Matcher::Any)
            .with_status(204)
            .expect(0)
            .create_async()
            .await;

        let session = coaching_sessions::Model {
            collab_document_name: None,
            hydrated_at: None,
            ..test_session(Id::new_v4(), None)
        };
        let bumped = coaching_sessions::Model {
            ical_sequence: session.ical_sequence + 1,
            ..session.clone()
        };

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![session.clone()]])
            .append_query_results(vec![Vec::<coaching_session_images::Model>::new()])
            .append_exec_results(vec![sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .append_query_results(vec![vec![bumped]])
            .append_exec_results(vec![sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .append_exec_results(vec![sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection();

        delete(&db, &config, session.id, Id::new_v4()).await?;

        let sql: Vec<String> = db
            .into_transaction_log()
            .iter()
            .flat_map(|txn| txn.statements())
            .map(|stmt| stmt.sql.clone())
            .collect();

        let keys = sql
            .iter()
            .position(|q| q.contains("coaching_session_images"))
            .unwrap_or_else(|| panic!("no read of the image storage keys: {sql:?}"));
        let del = sql
            .iter()
            .position(|q| q.contains("DELETE"))
            .unwrap_or_else(|| panic!("no DELETE: {sql:?}"));
        assert!(
            keys < del,
            "the keys must be read before the cascade destroys them: {sql:?}"
        );
        Ok(())
    }

    /// An upcoming session holding a Tiptap document, and its bumped SEQUENCE.
    fn session_with_document() -> (coaching_sessions::Model, coaching_sessions::Model) {
        let session = coaching_sessions::Model {
            collab_document_name: Some("org.rel.doc-v0".to_string()),
            date: (chrono::Utc::now() + chrono::Duration::days(7)).naive_utc(),
            ..test_session(Id::new_v4(), None)
        };
        let bumped = coaching_sessions::Model {
            ical_sequence: session.ical_sequence + 1,
            ..session.clone()
        };
        (session, bumped)
    }

    #[tokio::test]
    async fn sd_04_a_refused_delete_never_loads_the_recipients() {
        let server = Server::new_async().await;
        let config = test_config(&server.url());

        let (session, bumped) = session_with_document();
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![session.clone()]])
            .append_query_results([Vec::<coaching_session_images::Model>::new()])
            .append_query_results([vec![bumped]])
            .append_exec_errors([crate::test_utils::sqlite::foreign_key_violation().await])
            .into_connection();

        delete(&db, &config, session.id, Id::new_v4())
            .await
            .expect_err("the foreign key refuses the delete");

        let sql: Vec<String> = db
            .into_transaction_log()
            .iter()
            .flat_map(|txn| txn.statements())
            .map(|stmt| stmt.sql.clone())
            .collect();
        assert!(
            !sql.iter().any(|q| q.contains("coaching_relationships")),
            "a refusal must not load the cancellation's recipients: {sql:?}"
        );
    }

    #[tokio::test]
    async fn sd_05_a_failed_document_delete_does_not_fail_a_committed_delete() -> Result<(), Error>
    {
        let mut server = Server::new_async().await;
        let config = test_config(&server.url());
        let tiptap = server
            .mock("DELETE", mockito::Matcher::Any)
            .with_status(500)
            .expect(1)
            .create_async()
            .await;

        let (session, bumped) = session_with_document();
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![session.clone()]])
            .append_query_results([Vec::<coaching_session_images::Model>::new()])
            .append_query_results([vec![bumped]])
            .append_exec_results([sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection();

        delete(&db, &config, session.id, Id::new_v4()).await?;

        tiptap.assert_async().await;
        let sql: Vec<String> = db
            .into_transaction_log()
            .iter()
            .flat_map(|txn| txn.statements())
            .map(|stmt| stmt.sql.clone())
            .collect();
        assert!(
            sql.iter().any(|q| q.contains("DELETE")),
            "the row delete ran: {sql:?}"
        );
        Ok(())
    }

    /// The deferred-doc formatter is a pure function of its inputs: identical
    /// inputs yield an identical name and distinct ids never collide. The
    /// id-bearing suffix carries no '.', so the collab-token scope split
    /// (`{org}.{rel}.*`) still recovers the prefix intact.
    #[test]
    fn generate_document_name_is_pure_shaped_and_jwt_compatible() {
        let id = Id::new_v4();
        let name = generate_document_name("test-org", "test-slug", id);

        assert_eq!(name, format!("test-org.test-slug.{id}-v0"));
        assert_eq!(name, generate_document_name("test-org", "test-slug", id));
        assert_ne!(
            name,
            generate_document_name("test-org", "test-slug", Id::new_v4())
        );

        let parts: Vec<&str> = name.rsplitn(2, '.').collect();
        assert_eq!(parts[1], "test-org.test-slug");
    }

    /// Regression: two hydration attempts on the same still-unhydrated row must
    /// target the SAME Tiptap document. The deferred path derives the doc name
    /// from the immutable session id, so a first attempt that fails after
    /// creating the doc cannot strand an orphan and mint a fresh random doc on
    /// retry. Asserts the exact document URL is POSTed twice.
    #[tokio::test]
    async fn ensure_hydrated_reuses_same_doc_name_when_retried_after_failure() {
        let mut server = Server::new_async().await;
        let config = test_config(&server.url());

        let org = test_organization();
        let relationship = test_coaching_relationship(Id::new_v4(), org.id);
        let session = coaching_sessions::Model {
            collab_document_name: None,
            hydrated_at: None,
            ..test_session(relationship.id, None)
        };

        let expected_doc = format!("test-org.test-slug.{}-v0", session.id);
        let post_mock = server
            .mock(
                "POST",
                mockito::Matcher::Exact(format!("/api/documents/{expected_doc}")),
            )
            .match_query(mockito::Matcher::Any)
            .with_status(200)
            .expect(2)
            .create_async()
            .await;
        // Cleanup DELETE fires after each failed attempt; count not constrained.
        let _delete_mock = server
            .mock("DELETE", mockito::Matcher::Any)
            .with_status(204)
            .create_async()
            .await;

        // Per attempt: lock exec -> refetch (unhydrated) -> relationship -> org
        // -> membership -> POST 200 -> oauth lookup errors -> rollback + cleanup. Twice.
        let mut builder = MockDatabase::new(DatabaseBackend::Postgres);
        for _ in 0..2 {
            builder = builder
                .append_exec_results(vec![sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .append_query_results(vec![vec![session.clone()]])
                .append_query_results(vec![vec![relationship.clone()]])
                .append_query_results(vec![vec![org.clone()]])
                .append_query_results([both_participants_are_members(&relationship)])
                .append_query_errors(vec![sea_orm::DbErr::Custom(
                    "simulated oauth lookup failure".to_string(),
                )]);
        }
        let db = builder.into_connection();

        let first = ensure_hydrated(&db, &config, &EventPublisher::new(), session.clone()).await;
        let second = ensure_hydrated(&db, &config, &EventPublisher::new(), session.clone()).await;

        assert!(first.is_err(), "first attempt should surface the failure");
        assert!(second.is_err(), "second attempt should surface the failure");
        post_mock.assert_async().await;
    }

    fn coachee_delivery(coachee: emails::Delivery) -> emails::Delivered {
        emails::Delivered {
            coachee,
            coach: emails::Delivery::Sent,
        }
    }

    /// M7-06: a coachee the `Audience` skips as not a member gets the same 409 as the check.
    #[test]
    fn m7_06_a_coachee_skipped_as_not_a_member_is_the_resend_409() {
        let relationship = test_coaching_relationship(Id::new_v4(), Id::new_v4());

        let err = ensure_others_told(
            &coachee_delivery(emails::Delivery::NoLongerAMember),
            &relationship,
            relationship.coach_id,
        )
        .unwrap_err();

        let DomainErrorKind::Internal(InternalErrorKind::Entity(EntityErrorKind::Conflict {
            details: Some(details),
            ..
        })) = err.error_kind
        else {
            panic!("expected a conflict, got {err:?}");
        };
        assert_eq!(details["reason"], "participant_not_a_member");
        assert_eq!(
            details["organization_id"],
            serde_json::json!(relationship.organization_id)
        );
        assert_eq!(
            details["user_id"],
            serde_json::json!(relationship.coachee_id)
        );
    }

    /// M7-07: a failed send to the coachee is still a network error.
    #[test]
    fn m7_07_a_failed_send_to_the_coachee_is_a_network_error() {
        let relationship = test_coaching_relationship(Id::new_v4(), Id::new_v4());

        let err = ensure_others_told(
            &coachee_delivery(emails::Delivery::Failed),
            &relationship,
            relationship.coach_id,
        )
        .unwrap_err();

        assert!(
            matches!(
                err.error_kind,
                DomainErrorKind::External(ExternalErrorKind::Network)
            ),
            "{err:?}"
        );
    }
}

#[cfg(test)]
#[path = "coaching_session_sqlite_tests.rs"]
mod sqlite_tests;

#[cfg(test)]
#[path = "coaching_session_delete_sqlite_tests.rs"]
mod delete_sqlite_tests;

#[cfg(test)]
#[path = "coaching_session_notice_sqlite_tests.rs"]
mod notice_sqlite_tests;

#[cfg(test)]
#[path = "coaching_session_pending_reschedule_sqlite_tests.rs"]
mod pending_reschedule_sqlite_tests;

#[cfg(test)]
#[path = "coaching_session_update_sqlite_tests.rs"]
mod update_sqlite_tests;

#[cfg(test)]
#[path = "coaching_session_lookup_sqlite_tests.rs"]
mod lookup_sqlite_tests;
