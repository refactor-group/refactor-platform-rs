use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Range;

use chrono::{NaiveDateTime, NaiveTime};
use entity::cancelled_coaching_sessions::Reason;
use entity::coaching_relationship_kind::{Kind, Seat};
use entity::{
    actions, agreements, coaching_relationships,
    coaching_relationships::Visibility,
    coaching_session_move_requests, coaching_session_reminders, coaching_session_topics,
    coaching_session_views,
    coaching_sessions::{self, ActiveModel, Column, Entity, Model, Relation},
    goals,
    meeting_provider::Provider,
    organizations, transcript_analysis, transcription, users, Id,
};
use log::debug;
use sea_orm::{
    entity::prelude::*,
    sea_query::{
        Expr, Func, IntoCondition, LockType, OnConflict, Query, SelectStatement, SimpleExpr,
        UnionType,
    },
    ActiveValue::Unchanged,
    ConnectionTrait, DatabaseBackend, DatabaseConnection, ExprTrait, FromQueryResult, Iterable,
    JoinType, Order, QueryOrder, QuerySelect, QueryTrait, Select, Set, Statement, TryIntoModel,
    Value,
};
use serde::Serialize;
use utoipa::ToSchema;

use super::error::{check_text_length, only_updated, EntityApiErrorKind, Error};
use crate::cancelled_coaching_session;
use crate::coaching_relationship::{
    self, accessible_to, select_membership, Participant, WithMembership,
};
use crate::duration::Duration;
use crate::mutate::UpdateMap;

/// Resolve the duration for a new coaching session via the defaulting cascade.
///
/// - `Some(d)` returns `d` directly (already validated by the type).
/// - `None` loads `owner_id`, the session's schedule owner, and uses their
///   `default_coaching_session_duration_minutes` (valid by DB invariant — the
///   column is `NOT NULL DEFAULT 60` and the only writes go through
///   `Duration::new`).
pub async fn resolve_duration(
    db: &impl ConnectionTrait,
    owner_id: Id,
    requested: Option<Duration>,
) -> Result<Duration, Error> {
    if let Some(d) = requested {
        return Ok(d);
    }
    let owner = crate::user::find_by_id(db, owner_id).await?;
    Ok(Duration::from_minutes_unchecked(
        owner.default_coaching_session_duration_minutes,
    ))
}

/// Validate a duration-bearing entry of an update map if present.
///
/// - `Ok(Some(dur))` — key is present and in range.
/// - `Ok(None)` — key is absent, or the `Value` variant is not `SmallInt`
///   (an upstream `IntoUpdateMap` bug; the SQL layer catches it).
/// - `Err(_)` — key present but outside `1..=480`. The entity-level
///   `OutOfRange` is wrapped in `EntityApiError` here (rather than
///   returned bare) so domain callers propagate via the standard
///   `From<EntityApiError> for domain::Error` boundary, which short-
///   circuits `EntityApiErrorKind::OutOfRange` to
///   `DomainErrorKind::Validation` → 422.
///
/// `key` is the update-map key holding the duration. Reused for both
/// `coaching_sessions.duration_minutes` and
/// `users.default_coaching_session_duration_minutes`.
pub fn validate_duration_in_update_map(
    update_map: &UpdateMap,
    key: &str,
) -> Result<Option<Duration>, Error> {
    update_map.check_small_int(key, Duration::try_from)
}

/// Maximum length of a human-authored session title, in characters. Mirrors the
/// `coaching_sessions.title VARCHAR(500)` column bound so over-long input fails
/// as a 422 validation error rather than a Postgres 22001 at write time.
pub const MAX_TITLE_LEN: usize = 500;

/// Reject a title longer than `MAX_TITLE_LEN` characters. `None` and shorter
/// titles pass. Counts characters (not bytes) to match the `VARCHAR(n)` bound.
pub fn validate_title_length(title: Option<&str>) -> Result<(), Error> {
    title.map_or(Ok(()), |title| {
        check_text_length("title", title, MAX_TITLE_LEN)
    })
}

/// Validate the update-map `title` length when a non-null value is present.
/// Absent key and explicit-null (clear) pass. Run after normalization so the
/// bound applies to the trimmed value.
pub fn validate_title_length_in_update_map(update_map: &UpdateMap) -> Result<(), Error> {
    validate_title_length(update_map.get("title").ok().map(String::as_str))
}

/// Reject a meeting link that is not an https URL. `None` passes. A URL parser drops tabs and
/// line breaks, but the link is stored as sent, so any whitespace or control character is refused.
pub fn validate_meeting_url(meeting_url: Option<&str>) -> Result<(), Error> {
    let is_https = |s: &str| url::Url::parse(s).is_ok_and(|u| u.scheme() == "https");
    let is_plain = |s: &str| !s.chars().any(|c| c.is_whitespace() || c.is_control());
    match meeting_url {
        Some(s) if !(is_plain(s) && is_https(s)) => Err(Error {
            source: None,
            error_kind: EntityApiErrorKind::MeetingUrlNotHttps,
        }),
        _ => Ok(()),
    }
}

/// Validate the update-map `meeting_url` when a value is present.
pub fn validate_meeting_url_in_update_map(update_map: &UpdateMap) -> Result<(), Error> {
    validate_meeting_url(update_map.get("meeting_url").ok().map(String::as_str))
}

/// Empty or whitespace-only title normalizes to `None` (no empty titles stored).
pub fn normalize_title(title: Option<String>) -> Option<String> {
    title
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Normalize an update-map `title` to NULL when empty/whitespace. Explicit
/// null (clear) and an absent key are left unchanged.
pub fn normalize_title_in_update_map(update_map: &mut UpdateMap) {
    if let Some(Value::String(Some(s))) = update_map.get_value("title") {
        let trimmed = s.trim();
        let value = (!trimmed.is_empty()).then(|| trimmed.to_string());
        update_map.insert("title".to_string(), Some(Value::String(value)));
    }
}

/// Insert a new coaching session.
///
/// `requested_duration` resolves via the defaulting cascade (see
/// `resolve_duration`). Any value already on `coaching_session_model.duration_minutes`
/// is ignored — the resolved `Duration` wins. `scheduled_by` is recorded as the scheduler.
pub async fn create(
    db: &impl ConnectionTrait,
    coaching_session_model: Model,
    owner_id: Id,
    scheduled_by: Id,
    requested_duration: Option<Duration>,
) -> Result<Model, Error> {
    debug!("New Coaching Session Model to be inserted: {coaching_session_model:?}");

    let duration = resolve_duration(db, owner_id, requested_duration).await?;
    let title = normalize_title(coaching_session_model.title);
    validate_title_length(title.as_deref())?;
    validate_meeting_url(coaching_session_model.meeting_url.as_deref())?;
    let now = chrono::Utc::now();

    let coaching_session_active_model: ActiveModel = ActiveModel {
        coaching_relationship_id: Set(coaching_session_model.coaching_relationship_id),
        date: Set(coaching_session_model.date),
        duration_minutes: Set(duration.minutes()),
        title: Set(title),
        collab_document_name: Set(coaching_session_model.collab_document_name),
        meeting_url: Set(coaching_session_model.meeting_url),
        provider: Set(coaching_session_model.provider),
        created_at: Set(now.into()),
        updated_at: Set(now.into()),
        hydrated_at: Set(coaching_session_model.hydrated_at),
        scheduled_by_user_id: Set(scheduled_by),
        meeting_url_created_by_user_id: Set(coaching_session_model.meeting_url_created_by_user_id),
        ..Default::default()
    };

    Ok(coaching_session_active_model
        .save(db)
        .await?
        .try_into_model()?)
}

/// Bulk-insert a recurring series of coaching sessions in a single round-trip.
/// Every materialized recurring session belongs to a parent
/// `coaching_session_series` row (`series_id`). All lazy fields (`provider`,
/// `collab_document_name`, `meeting_url`, `hydrated_at`) are NULL; population
/// happens on first read.
///
/// `requested_duration` resolves once via the cascade and applies to every
/// materialized session. `scheduled_by` is recorded as every session's scheduler.
pub async fn bulk_create_recurring(
    db: &impl ConnectionTrait,
    coaching_relationship_id: Id,
    owner_id: Id,
    scheduled_by: Id,
    series_id: Id,
    dates: Vec<chrono::NaiveDateTime>,
    requested_duration: Option<Duration>,
) -> Result<Vec<Model>, Error> {
    debug!(
        "Bulk-creating {} recurring sessions on relationship {} for series {}",
        dates.len(),
        coaching_relationship_id,
        series_id,
    );

    if dates.is_empty() {
        return Ok(Vec::new());
    }

    let duration = resolve_duration(db, owner_id, requested_duration).await?;
    let duration_minutes_i16 = duration.minutes();
    let now = chrono::Utc::now();
    let active_models: Vec<ActiveModel> = dates
        .into_iter()
        .map(|date| ActiveModel {
            coaching_relationship_id: Set(coaching_relationship_id),
            coaching_session_series_id: Set(Some(series_id)),
            // Stable address of this occurrence within the recurring event.
            ical_recurrence_id: Set(Some(date)),
            date: Set(date),
            duration_minutes: Set(duration_minutes_i16),
            title: Set(None),
            collab_document_name: Set(None),
            meeting_url: Set(None),
            provider: Set(None),
            hydrated_at: Set(None),
            scheduled_by_user_id: Set(scheduled_by),
            created_at: Set(now.into()),
            updated_at: Set(now.into()),
            ..Default::default()
        })
        .collect();

    Ok(Entity::insert_many(active_models)
        .exec_with_returning(db)
        .await?)
}

pub async fn find_by_id(db: &impl ConnectionTrait, id: Id) -> Result<Model, Error> {
    crate::query::find_by_id::<Entity>(db, id).await
}

/// The session transcript analysis `id` read, or `None` when either is gone.
pub async fn find_by_transcript_analysis_id(
    db: &impl ConnectionTrait,
    id: Id,
) -> Result<Option<Model>, Error> {
    let analysed = Query::select()
        .column((
            transcription::Entity,
            transcription::Column::CoachingSessionId,
        ))
        .from(transcription::Entity)
        .inner_join(
            transcript_analysis::Entity,
            Expr::col((
                transcript_analysis::Entity,
                transcript_analysis::Column::TranscriptionId,
            ))
            .equals((transcription::Entity, transcription::Column::Id)),
        )
        .and_where(Expr::col((transcript_analysis::Entity, transcript_analysis::Column::Id)).eq(id))
        .to_owned();
    Ok(Entity::find()
        .filter(Column::Id.in_subquery(analysed))
        .one(db)
        .await?)
}

/// Reads a session and locks its row until the transaction ends.
pub async fn find_by_id_for_update(db: &impl ConnectionTrait, id: Id) -> Result<Model, Error> {
    crate::query::find_by_id_for_update::<Entity>(db, id).await
}

/// Returns every coaching session linked to the given series, ordered by date ascending,
/// ties by id so the order is the same on every read.
pub async fn find_by_series_id(
    db: &impl ConnectionTrait,
    series_id: Id,
) -> Result<Vec<Model>, Error> {
    Ok(in_series_by_start(series_id).all(db).await?)
}

/// [`find_by_series_id`], each row locked `FOR NO KEY UPDATE` until the transaction ends. Rows
/// are locked in id order, so two callers locking overlapping sessions cannot deadlock. The
/// lock waits for a session's own row lock but not for a row added under it, whose foreign key
/// check only shares the session's key.
pub async fn find_by_series_id_for_no_key_update(
    db: &impl ConnectionTrait,
    series_id: Id,
) -> Result<Vec<Model>, Error> {
    let sessions = in_id_order_locked(in_series(series_id), LockType::NoKeyUpdate)
        .all(db)
        .await?;
    Ok(by_start(sessions))
}

/// Locks the session rows `ids` `FOR UPDATE`, in id order, until the transaction ends. An
/// action, agreement or topic added meanwhile takes a key lock on its session, so it waits
/// for the transaction instead of landing between a check of the rows' content and their
/// deletion.
pub async fn lock_for_update(db: &impl ConnectionTrait, ids: &[Id]) -> Result<(), Error> {
    if ids.is_empty() {
        return Ok(());
    }
    in_id_order_locked(
        Entity::find().filter(Column::Id.is_in(ids.iter().copied())),
        LockType::Update,
    )
    .select_only()
    .column(Column::Id)
    .into_tuple::<Id>()
    .all(db)
    .await?;
    Ok(())
}

/// Returns sessions for the given series whose `date` is greater than or
/// equal to `boundary`, ordered ascending. Used by reschedule and delete
/// flows to identify the rows that still represent future work.
pub async fn find_future_sessions_by_series_id(
    db: &impl ConnectionTrait,
    series_id: Id,
    boundary: chrono::NaiveDateTime,
) -> Result<Vec<Model>, Error> {
    Ok(in_series_by_start(series_id)
        .filter(Column::Date.gte(boundary))
        .all(db)
        .await?)
}

/// Sessions that haven't started by `now`, naive UTC: the query form of
/// [`Model::has_started`].
pub(crate) fn not_started(now: NaiveDateTime) -> SimpleExpr {
    Column::Date.gt(now)
}

/// The sessions of series `series_id`.
fn in_series(series_id: Id) -> Select<Entity> {
    Entity::find().filter(Column::CoachingSessionSeriesId.eq(series_id))
}

/// The sessions of series `series_id`, by start, ties by id, as [`by_start`] orders them.
fn in_series_by_start(series_id: Id) -> Select<Entity> {
    in_series(series_id)
        .order_by_asc(Column::Date)
        .order_by_asc(Column::Id)
}

/// The rows `sessions` selects, each locked with `lock` in id order, so two callers locking
/// overlapping rows cannot deadlock.
fn in_id_order_locked(sessions: Select<Entity>, lock: LockType) -> Select<Entity> {
    sessions.order_by_asc(Column::Id).lock(lock)
}

/// `sessions` in the order series reads list them: by start, ties by id.
pub fn by_start(sessions: impl IntoIterator<Item = Model>) -> Vec<Model> {
    let mut sessions: Vec<_> = sessions.into_iter().collect();
    sessions.sort_by_key(|session| (session.date, session.id));
    sessions
}

/// Bulk-deletes coaching sessions by id and records each one deleted as gone for `reason`.
/// Returns the rows removed. FK cascades on dependent rows (goals, recordings,
/// transcriptions) handle child cleanup.
pub async fn bulk_delete_by_ids(
    db: &impl ConnectionTrait,
    ids: &[Id],
    reason: Reason,
) -> Result<Vec<Model>, Error> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let deleted = Entity::delete_many()
        .filter(Column::Id.is_in(ids.iter().copied()))
        .exec_with_returning(db)
        .await?;
    cancelled_coaching_session::record(db, &deleted, reason).await?;
    Ok(deleted)
}

/// Where [`move_to_slot`] puts a series session.
#[derive(Debug, Clone, Copy)]
pub struct Landing {
    /// The series it now belongs to.
    pub series_id: Id,
    /// The occurrence of that series' rule it takes, which becomes its `ical_recurrence_id`.
    pub slot: NaiveDateTime,
    /// Its start: the slot, or a date of its own that overrides that occurrence.
    pub date: NaiveDateTime,
    /// The session's final length, which may differ from the series rule.
    pub duration: Duration,
}

/// Moves a series session onto `landing`, keeping the row and everything hung off it.
/// `ical_recurrence_id` follows the slot, since the move republishes the occurrence under
/// the rule that produced it. `ical_sequence` advances as a column expression, so a
/// concurrent edit cannot land on the same value. `scheduled_by`, when given, becomes its
/// scheduler; `None` keeps the one it has.
pub async fn move_to_slot(
    db: &impl ConnectionTrait,
    id: Id,
    landing: Landing,
    scheduled_by: Option<Id>,
) -> Result<Model, Error> {
    let update = Entity::update_many()
        .col_expr(
            Column::CoachingSessionSeriesId,
            Expr::value(landing.series_id),
        )
        .col_expr(Column::Date, Expr::value(landing.date))
        .col_expr(Column::IcalRecurrenceId, Expr::value(landing.slot))
        .col_expr(
            Column::DurationMinutes,
            Expr::value(landing.duration.minutes()),
        )
        .col_expr(Column::IcalSequence, Expr::col(Column::IcalSequence).add(1))
        .col_expr(
            Column::UpdatedAt,
            Expr::value::<DateTimeWithTimeZone>(chrono::Utc::now().into()),
        )
        .filter(Column::Id.eq(id));
    let update = match scheduled_by {
        Some(user_id) => update.col_expr(Column::ScheduledByUserId, Expr::value(user_id)),
        None => update,
    };
    update
        .exec_with_returning(db)
        .await
        .map_err(Error::from)
        .and_then(only_updated)
}

/// The sessions among `ids` holding something a delete would lose: an action, agreement,
/// live topic, or a shared notes document. Actions and agreements also block the delete
/// by FK.
///
/// The document is created when a session is first opened, and its content can't be read
/// from here, so a session with one counts as holding notes unless it is among
/// `empty_documents`, the sessions whose document the caller confirmed is empty. One `UNION`
/// query, so a caller holding locks makes a single round trip.
pub async fn find_ids_with_content(
    db: &impl ConnectionTrait,
    ids: &[Id],
    empty_documents: &HashSet<Id>,
) -> Result<HashSet<Id>, Error> {
    if ids.is_empty() {
        return Ok(HashSet::new());
    }

    let statement = session_ids_in::<actions::Entity>(actions::Column::CoachingSessionId, ids)
        .into_query()
        .union(
            UnionType::Distinct,
            session_ids_in::<agreements::Entity>(agreements::Column::CoachingSessionId, ids)
                .into_query(),
        )
        .union(
            UnionType::Distinct,
            session_ids_in::<coaching_session_topics::Entity>(
                coaching_session_topics::Column::CoachingSessionId,
                ids,
            )
            .filter(coaching_session_topics::Column::DeletedAt.is_null())
            .into_query(),
        )
        .union(
            UnionType::Distinct,
            session_ids_in::<Entity>(Column::Id, ids)
                .filter(Column::CollabDocumentName.is_not_null())
                .filter(Column::Id.is_not_in(empty_documents.iter().copied()))
                .into_query(),
        )
        .to_owned();

    db.query_all(&statement)
        .await?
        .iter()
        .map(|row| row.try_get_by_index::<Id>(0).map_err(Into::into))
        .collect()
}

/// The values of `column` (a session id) for `E`'s rows where it is one of `ids`.
fn session_ids_in<E: EntityTrait>(column: E::Column, ids: &[Id]) -> Select<E> {
    E::find()
        .select_only()
        .column(column)
        .filter(column.is_in(ids.iter().copied()))
}

/// One claimed reminder: the session it is about, and who it goes to.
#[derive(Debug, Clone)]
pub struct DueReminder {
    pub session: Model,
    pub recipient_id: Id,
    /// The start this caller stamped, used to tell whether the session moved between the
    /// claim and the write.
    pub claimed_for_start: NaiveDateTime,
    /// Proves ownership of the claim to [`lock_reminder_claim`] and
    /// [`release_reminder_claim`], so a replica that has since reclaimed the pair is not
    /// overwritten. Regenerated per claim, so unlike the start it never repeats.
    pub claim_id: Id,
}

/// The `(session, recipient)` pairs an upsert actually claimed.
#[derive(Debug, FromQueryResult)]
struct ClaimedPair {
    coaching_session_id: Id,
    user_id: Id,
    sent_for_start: NaiveDateTime,
    claim_id: Id,
}

/// The participant column for `seat`, as the reminder claim's raw SQL names it.
fn reminder_seat_column(seat: Seat) -> String {
    format!("cr.{}", seat.column().as_str())
}

/// Each due `(session, user, date)` for every participant [`entity::coaching_relationship_kind::Rules::is_reminded`] names.
///
/// One `SELECT` per seat, limited to the kinds whose rules remind that seat, so the SQL
/// follows the rules rather than restating them. `UNION` drops the second row when one
/// person holds both seats. Each candidate's claim, notice and membership are their own.
fn due_reminder_candidates() -> String {
    [Seat::CoacheeId, Seat::CoachId]
        .into_iter()
        .filter_map(|seat| {
            let kinds = Kind::iter()
                .filter(|kind| kind.rules().is_reminded(seat))
                .map(|kind| format!("'{}'", kind.to_value()))
                .collect::<Vec<_>>();
            (!kinds.is_empty()).then(|| due_reminders_for(&reminder_seat_column(seat), &kinds))
        })
        .collect::<Vec<_>>()
        .join("\n               UNION\n")
}

/// The due reminders for the participant in `user_column`, on relationships of `kinds`.
fn due_reminders_for(user_column: &str, kinds: &[String]) -> String {
    format!(
        r#"
               SELECT cs.id AS coaching_session_id, {user_column} AS user_id, cs.date
               FROM refactor_platform.coaching_sessions cs
               JOIN refactor_platform.coaching_relationships cr
                 ON cr.id = cs.coaching_relationship_id
               LEFT JOIN refactor_platform.coaching_session_reminders csr
                 ON csr.coaching_session_id = cs.id
                AND csr.user_id = {user_column}
               LEFT JOIN refactor_platform.coaching_session_notices n
                 ON n.coaching_session_id = cs.id
                AND n.user_id = {user_column}
               WHERE cs.date > $1
                 AND cs.date <= $2
                 -- Notice already given: skip a session starting less than a lead after
                 -- the recipient was last told its time, since the email that told them
                 -- said the same thing a reminder would. No row for them means remind.
                 -- `$2 - $1` is the lead, so this cannot drift from the window above.
                 AND (n.notice_given_at IS NULL OR cs.date > (n.notice_given_at AT TIME ZONE 'UTC')
                      + ($2::timestamp - $1::timestamp))
                 AND csr.sent_for_start IS DISTINCT FROM cs.date
                 -- A reminder must not announce a time participants haven't been told.
                 AND NOT EXISTS (
                     SELECT 1 FROM refactor_platform.coaching_session_pending_reschedules p
                     WHERE p.coaching_session_id = cs.id
                 )
                 AND EXISTS (
                     SELECT 1
                     FROM refactor_platform.user_roles ur
                     WHERE ur.user_id = {user_column}
                       AND (
                           ur.organization_id = cr.organization_id
                           OR (ur.organization_id IS NULL AND ur.role = 'super_admin')
                       )
                 )
                 AND cr.kind IN ({kinds})"#,
        kinds = kinds.join(", ")
    )
}

/// Atomically claims the reminders that are now due and returns them.
///
/// Each due session yields one claim per participant its relationship's rules remind
/// ([`due_reminder_candidates`]). Due means: the session starts in `(now, now + lead]`, it
/// gave that recipient more than `lead` notice, the recipient still holds a role in its
/// organization, and no claim row of theirs already holds the session's current `date`.
///
/// A session with a pending reschedule is skipped until participants are told its time.
///
/// Notice is `date` minus when the reminder's recipient was last told its
/// time, at booking and again on every reschedule that reached them: their own row in
/// `coaching_session_notices`. A session with no row for them is reminded, erring toward a
/// reminder over silence. The row is joined on its unique key, so it adds no rows to the
/// upsert. A session starting less than a lead after
/// that is skipped, because the email that told them just said what a reminder would.
/// Moving it further out restamps nothing, so the original notice stands; moving it to a
/// time more than a lead away earns a reminder for the new start.
///
/// The membership test only ever removes people. Removal leaves relationships and
/// sessions in place, so without it a former member is mailed session details forever. A
/// global SuperAdmin holds no per-organization row and counts as a member everywhere.
/// The clause mirrors [`crate::user_role::is_member`], hand-written because this statement
/// is raw SQL. It is a semi-join because a join would yield a row per role, and the upsert
/// cannot touch one row twice.
///
/// The upsert is the claim: the unique index arbitrates between replicas, and `RETURNING`
/// yields only the pairs this caller won. The `WHERE` on the `DO UPDATE` is what keeps it
/// idempotent, since rewriting an already-current row would return it as freshly claimed
/// and resend every tick. Storing the start rather than a "sent at" timestamp is what
/// re-arms a reschedule, with no reschedule-path code involved.
///
/// `limit` bounds one tick's batch; the rest stay due for the next one. Callers that fail
/// to write the reminder should hand the claim back via [`release_reminder_claim`].
pub async fn claim_due_reminders(
    db: &impl ConnectionTrait,
    now: NaiveDateTime,
    lead: chrono::Duration,
    limit: u64,
) -> Result<Vec<DueReminder>, Error> {
    let cutoff = now + lead;

    let claimed = ClaimedPair::find_by_statement(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        format!(
            r#"WITH due AS (
               SELECT coaching_session_id, user_id, date
               FROM ({candidates}) candidates
               ORDER BY date
               LIMIT $3
           )
           INSERT INTO refactor_platform.coaching_session_reminders
               (coaching_session_id, user_id, sent_for_start)
           SELECT coaching_session_id, user_id, date FROM due
           ON CONFLICT (coaching_session_id, user_id) DO UPDATE
               SET sent_for_start = EXCLUDED.sent_for_start,
                   claim_id = gen_random_uuid(),
                   updated_at = NOW()
               WHERE coaching_session_reminders.sent_for_start
                     IS DISTINCT FROM EXCLUDED.sent_for_start
           RETURNING coaching_session_id, user_id, sent_for_start, claim_id"#,
            candidates = due_reminder_candidates()
        ),
        [now.into(), cutoff.into(), (limit as i64).into()],
    ))
    .all(db)
    .await?;

    if claimed.is_empty() {
        return Ok(Vec::new());
    }

    // Load the sessions in one query rather than per claim: the same session can be
    // claimed once per recipient, and the sweep needs the full model to build an email.
    let sessions: HashMap<Id, Model> = Entity::find()
        .filter(Column::Id.is_in(claimed.iter().map(|c| c.coaching_session_id)))
        .all(db)
        .await?
        .into_iter()
        .map(|session| (session.id, session))
        .collect();

    Ok(claimed
        .into_iter()
        .filter_map(|claim| {
            sessions
                .get(&claim.coaching_session_id)
                .map(|session| DueReminder {
                    session: session.clone(),
                    recipient_id: claim.user_id,
                    claimed_for_start: claim.sent_for_start,
                    claim_id: claim.claim_id,
                })
        })
        .collect())
}

/// Whether `claim_id` still holds `recipient_id`'s reminder of the session, locking the claim
/// until the transaction ends so it cannot be taken over before the reminder is written.
pub async fn lock_reminder_claim(
    db: &impl ConnectionTrait,
    coaching_session_id: Id,
    recipient_id: Id,
    claim_id: Id,
) -> Result<bool, Error> {
    Ok(coaching_session_reminders::Entity::find()
        .filter(coaching_session_reminders::Column::CoachingSessionId.eq(coaching_session_id))
        .filter(coaching_session_reminders::Column::UserId.eq(recipient_id))
        .filter(coaching_session_reminders::Column::ClaimId.eq(claim_id))
        .lock_exclusive()
        .one(db)
        .await?
        .is_some())
}

/// Hands a claimed reminder back so a later tick decides it afresh.
///
/// Deleting the row rather than leaving it stamped is what lets a failed write cost a tick,
/// not the whole reminder.
///
/// Scoped to `claim_id` so a slow failing write cannot delete a claim another replica has
/// since made and already written.
pub async fn release_reminder_claim(
    db: &impl ConnectionTrait,
    coaching_session_id: Id,
    recipient_id: Id,
    claim_id: Id,
) -> Result<(), Error> {
    coaching_session_reminders::Entity::delete_many()
        .filter(coaching_session_reminders::Column::CoachingSessionId.eq(coaching_session_id))
        .filter(coaching_session_reminders::Column::UserId.eq(recipient_id))
        .filter(coaching_session_reminders::Column::ClaimId.eq(claim_id))
        .exec(db)
        .await?;

    Ok(())
}

/// Marks the reminders of `user_ids` for the relationship's sessions starting in `(from, to]`
/// as already sent, the row a claim leaves, so the sweep sends none of them.
///
/// Holds each session's current start, so a later reschedule re-arms the reminder as usual.
pub async fn mark_reminders_sent(
    db: &impl ConnectionTrait,
    coaching_relationship_id: Id,
    user_ids: &[Id],
    (from, to): (NaiveDateTime, NaiveDateTime),
) -> Result<(), Error> {
    if user_ids.is_empty() {
        return Ok(());
    }
    let sessions = Entity::find()
        .filter(Column::CoachingRelationshipId.eq(coaching_relationship_id))
        .filter(Column::Date.gt(from))
        .filter(Column::Date.lte(to))
        .all(db)
        .await?;
    let now: DateTimeWithTimeZone = chrono::Utc::now().into();
    let rows: Vec<coaching_session_reminders::ActiveModel> = sessions
        .iter()
        .flat_map(|session| {
            user_ids
                .iter()
                .map(move |&user_id| coaching_session_reminders::ActiveModel {
                    id: Set(Id::new_v4()),
                    user_id: Set(user_id),
                    coaching_session_id: Set(session.id),
                    sent_for_start: Set(session.date),
                    claim_id: Set(Id::new_v4()),
                    created_at: Set(now),
                    updated_at: Set(now),
                })
        })
        .collect();
    if rows.is_empty() {
        return Ok(());
    }

    coaching_session_reminders::Entity::insert_many(rows)
        .on_conflict(
            OnConflict::columns([
                coaching_session_reminders::Column::CoachingSessionId,
                coaching_session_reminders::Column::UserId,
            ])
            .update_columns([
                coaching_session_reminders::Column::SentForStart,
                coaching_session_reminders::Column::ClaimId,
                coaching_session_reminders::Column::UpdatedAt,
            ])
            .to_owned(),
        )
        .exec_without_returning(db)
        .await?;

    Ok(())
}

/// The relationship's sessions starting after `after`.
pub async fn find_by_relationship_after(
    db: &impl ConnectionTrait,
    coaching_relationship_id: Id,
    after: NaiveDateTime,
) -> Result<Vec<Model>, Error> {
    Ok(Entity::find()
        .filter(Column::CoachingRelationshipId.eq(coaching_relationship_id))
        .filter(Column::Date.gt(after))
        .all(db)
        .await?)
}

/// Most recent session in the relationship strictly before `before`. Sources
/// topics for carry-over at the next session's hydration; `None` for the first
/// session in a relationship.
pub async fn find_prior_session(
    db: &impl ConnectionTrait,
    coaching_relationship_id: Id,
    before: NaiveDateTime,
) -> Result<Option<Model>, Error> {
    Ok(
        find_latest(db, coaching_relationship_id, Column::Date.lt(before), 1)
            .await?
            .pop(),
    )
}

/// The date of each of `relationship_ids`' most recent session strictly before `before`;
/// a relationship with none is absent.
pub async fn find_prior_dates(
    db: &impl ConnectionTrait,
    relationship_ids: &[Id],
    before: NaiveDateTime,
) -> Result<Vec<(Id, NaiveDateTime)>, Error> {
    Ok(dates_by_relationship(
        relationship_ids,
        Column::Date.max(),
        Column::Date.lt(before),
    )
    .into_tuple()
    .all(db)
    .await?)
}

/// The date of each of `relationship_ids`' earliest session strictly after `after`; a
/// relationship with none is absent.
pub async fn find_next_dates(
    db: &impl ConnectionTrait,
    relationship_ids: &[Id],
    after: NaiveDateTime,
) -> Result<Vec<(Id, NaiveDateTime)>, Error> {
    Ok(
        dates_by_relationship(relationship_ids, Column::Date.min(), Column::Date.gt(after))
            .into_tuple()
            .all(db)
            .await?,
    )
}

/// `pick` of the session dates matching `filter`, one per relationship in `relationship_ids`.
fn dates_by_relationship(
    relationship_ids: &[Id],
    pick: Expr,
    filter: impl IntoCondition,
) -> Select<Entity> {
    Entity::find()
        .select_only()
        .column(Column::CoachingRelationshipId)
        .column_as(pick, "date")
        .filter(Column::CoachingRelationshipId.is_in(relationship_ids.iter().copied()))
        .filter(filter)
        .group_by(Column::CoachingRelationshipId)
}

/// Earliest session in the relationship strictly after `after`. Used to eagerly
/// carry a just-deferred topic into the already-existing next session.
pub async fn find_next_session(
    db: &impl ConnectionTrait,
    coaching_relationship_id: Id,
    after: NaiveDateTime,
) -> Result<Option<Model>, Error> {
    Ok(
        find_earliest(db, coaching_relationship_id, Column::Date.gt(after), 1)
            .await?
            .pop(),
    )
}

async fn find_latest(
    db: &impl ConnectionTrait,
    coaching_relationship_id: Id,
    date_filter: impl IntoCondition,
    limit: u64,
) -> Result<Vec<Model>, Error> {
    Ok(latest(coaching_relationship_id, date_filter, limit)
        .all(db)
        .await?)
}

async fn find_earliest(
    db: &impl ConnectionTrait,
    coaching_relationship_id: Id,
    date_filter: impl IntoCondition,
    limit: u64,
) -> Result<Vec<Model>, Error> {
    Ok(earliest(coaching_relationship_id, date_filter, limit)
        .all(db)
        .await?)
}

/// Up to `limit` of the relationship's sessions matching `date_filter`, latest
/// first. Equal dates fall back to `id` so the order is stable. The
/// `(coaching_relationship_id, date)` index lets the read stop at `limit`.
fn latest(
    coaching_relationship_id: Id,
    date_filter: impl IntoCondition,
    limit: u64,
) -> Select<Entity> {
    Entity::find()
        .filter(Column::CoachingRelationshipId.eq(coaching_relationship_id))
        .filter(date_filter)
        .order_by_desc(Column::Date)
        .order_by_desc(Column::Id)
        .limit(limit)
}

/// Up to `limit` of the relationship's sessions matching `date_filter`, earliest
/// first. Equal dates fall back to `id` so the order is stable. The
/// `(coaching_relationship_id, date)` index lets the read stop at `limit`.
fn earliest(
    coaching_relationship_id: Id,
    date_filter: impl IntoCondition,
    limit: u64,
) -> Select<Entity> {
    Entity::find()
        .filter(Column::CoachingRelationshipId.eq(coaching_relationship_id))
        .filter(date_filter)
        .order_by_asc(Column::Date)
        .order_by_asc(Column::Id)
        .limit(limit)
}

/// Returns the coach and coachee user IDs for a coaching session, excluding any
/// participant no longer a member of the relationship's organization.
///
/// Used by webhook handlers to determine which users to notify via SSE when
/// recording or transcription state changes.
pub async fn find_participant_ids(
    db: &DatabaseConnection,
    coaching_session_id: Id,
) -> Result<Vec<Id>, Error> {
    let (_, relationship) = find_by_id_with_coaching_relationship(db, coaching_session_id).await?;
    crate::coaching_relationship::notify_member_ids(db, &relationship).await
}

pub async fn find_by_id_with_coaching_relationship(
    db: &DatabaseConnection,
    id: Id,
) -> Result<(Model, coaching_relationships::Model), Error> {
    if let Some(results) = Entity::find_by_id(id)
        .find_also_related(coaching_relationships::Entity)
        .one(db)
        .await?
    {
        if let Some(coaching_relationship) = results.1 {
            return Ok((results.0, coaching_relationship));
        }
    }
    Err(Error {
        source: None,
        error_kind: EntityApiErrorKind::RecordNotFound,
    })
}

/// The sessions among `ids`, each with its coaching relationship, in one query. Unknown ids
/// are left out.
pub async fn find_by_ids_with_coaching_relationship(
    db: &DatabaseConnection,
    ids: &[Id],
) -> Result<Vec<(Model, coaching_relationships::Model)>, Error> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    Ok(Entity::find()
        .filter(Column::Id.is_in(ids.iter().copied()))
        .find_also_related(coaching_relationships::Entity)
        .all(db)
        .await?
        .into_iter()
        .filter_map(|(session, relationship)| relationship.map(|r| (session, r)))
        .collect())
}

/// Deletes a coaching session and records it as cancelled.
pub async fn delete(db: &impl ConnectionTrait, coaching_session_id: Id) -> Result<(), Error> {
    bulk_delete_by_ids(db, &[coaching_session_id], Reason::Cancelled)
        .await
        .map(|_| ())
}

/// Acquires a transaction-scoped Postgres advisory lock keyed on the session
/// id. Other callers requesting the same lock block until this transaction
/// commits or rolls back. Used by the lazy-hydration path to serialize
/// concurrent first-load requests for the same session. Does nothing on SQLite, the test
/// tier, which has no advisory locks and runs on one connection.
pub async fn acquire_advisory_lock(
    txn: &impl ConnectionTrait,
    session_id: Id,
) -> Result<(), Error> {
    if txn.get_database_backend() != DatabaseBackend::Postgres {
        return Ok(());
    }
    let key = advisory_lock_key(session_id);
    txn.execute_raw(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "SELECT pg_advisory_xact_lock($1)",
        [key.into()],
    ))
    .await?;
    Ok(())
}

/// Acquires the advisory lock of each of `session_ids` in id order, so two transactions
/// locking overlapping sessions cannot deadlock.
pub async fn acquire_advisory_locks(
    txn: &impl ConnectionTrait,
    session_ids: impl IntoIterator<Item = Id>,
) -> Result<(), Error> {
    for id in session_ids.into_iter().collect::<BTreeSet<_>>() {
        acquire_advisory_lock(txn, id).await?;
    }
    Ok(())
}

fn advisory_lock_key(session_id: Id) -> i64 {
    let bytes = session_id.as_bytes();
    let upper = u64::from_be_bytes(bytes[..8].try_into().unwrap());
    let lower = u64::from_be_bytes(bytes[8..].try_into().unwrap());
    (upper ^ lower) as i64
}

/// Persists the resolved deferred fields and stamps `hydrated_at = NOW()`.
/// Called at the end of the lazy-hydration sequence to commit the row's
/// hydrated state. `target` carries the desired final values for the lazy
/// fields; immutable columns are preserved.
pub async fn mark_hydrated(txn: &impl ConnectionTrait, target: &Model) -> Result<Model, Error> {
    let now = chrono::Utc::now();
    let active_model = ActiveModel {
        id: Unchanged(target.id),
        coaching_relationship_id: Unchanged(target.coaching_relationship_id),
        coaching_session_series_id: Unchanged(target.coaching_session_series_id),
        ical_sequence: Unchanged(target.ical_sequence),
        ical_recurrence_id: Unchanged(target.ical_recurrence_id),
        date: Unchanged(target.date),
        duration_minutes: Unchanged(target.duration_minutes),
        title: Unchanged(target.title.clone()),
        collab_document_name: Set(target.collab_document_name.clone()),
        meeting_url: Set(target.meeting_url.clone()),
        provider: Set(target.provider),
        created_at: Unchanged(target.created_at),
        updated_at: Set(now.into()),
        hydrated_at: Set(Some(now.into())),
        scheduled_by_user_id: Unchanged(target.scheduled_by_user_id),
        meeting_url_created_by_user_id: Set(target.meeting_url_created_by_user_id),
    };
    Ok(active_model.update(txn).await?.try_into_model()?)
}

/// Bump a session's `ical_sequence` by 1 (RFC 5545 SEQUENCE for calendar updates).
///
/// The increment is a column expression, not a read-then-write, so concurrent
/// edits cannot both land on the same next value. A repeated SEQUENCE reads to a
/// calendar client as a duplicate of the previous invite and is silently dropped.
pub async fn increment_ical_sequence(db: &impl ConnectionTrait, id: Id) -> Result<Model, Error> {
    Entity::update_many()
        .col_expr(Column::IcalSequence, Expr::col(Column::IcalSequence).add(1))
        .filter(Column::Id.eq(id))
        .exec_with_returning(db)
        .await
        .map_err(Error::from)
        .and_then(only_updated)
}

/// Raise every session in a series to at least `floor`.
///
/// Google drops an override whose SEQUENCE trails its master, so a series bump
/// must lift its members with it.
pub async fn raise_series_ical_sequence(
    db: &impl ConnectionTrait,
    series_id: Id,
    floor: i32,
) -> Result<Vec<Model>, Error> {
    Ok(Entity::update_many()
        .col_expr(
            Column::IcalSequence,
            Func::greatest([Expr::col(Column::IcalSequence), Expr::val(floor)]).into(),
        )
        .filter(Column::CoachingSessionSeriesId.eq(series_id))
        .exec_with_returning(db)
        .await?)
}

/// Raise the session of series `series_id` at occurrence `slot` to at least `floor`.
///
/// An invite that replaces another session's override at that occurrence outranks it, and
/// the occupant's next edit sends its own `ical_sequence` + 1, so the row has to hold it.
pub async fn raise_ical_sequence_at(
    db: &impl ConnectionTrait,
    series_id: Id,
    slot: NaiveDateTime,
    floor: i32,
) -> Result<(), Error> {
    Entity::update_many()
        .col_expr(
            Column::IcalSequence,
            Func::greatest([Expr::col(Column::IcalSequence), Expr::val(floor)]).into(),
        )
        .filter(Column::CoachingSessionSeriesId.eq(series_id))
        .filter(Column::IcalRecurrenceId.eq(slot))
        .exec(db)
        .await?;
    Ok(())
}

/// A session's meeting link and the user whose account made it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeetingUrl {
    pub url: String,
    pub created_by_user_id: Option<Id>,
}

/// Find the most recent meeting URL for a coaching relationship and provider.
///
/// Searches all sessions in the given relationship for one that has a `meeting_url`
/// with the specified `provider`, returning the URL and its creator from the most recently
/// created match. Returns `None` if no session in the relationship has a meeting URL for
/// that provider.
pub async fn find_meeting_url_by_relationship_and_provider(
    db: &impl ConnectionTrait,
    coaching_relationship_id: Id,
    provider: Provider,
) -> Result<Option<MeetingUrl>, Error> {
    Ok(Entity::find()
        .filter(Column::CoachingRelationshipId.eq(coaching_relationship_id))
        .filter(Column::Provider.eq(provider))
        .filter(Column::MeetingUrl.is_not_null())
        .order_by_desc(Column::CreatedAt)
        .one(db)
        .await?
        .and_then(|session| {
            session.meeting_url.map(|url| MeetingUrl {
                url,
                created_by_user_id: session.meeting_url_created_by_user_id,
            })
        }))
}

/// All of `viewer`'s coaching sessions in relationships they may access (see
/// [`accessible_to`]), unfiltered and unsorted.
/// Thin convenience over [`find_by_user_filtered`] with default options.
pub async fn find_by_user(
    db: &impl ConnectionTrait,
    viewer: &Visibility,
) -> Result<Vec<Model>, Error> {
    find_by_user_filtered(db, viewer, SessionQueryOptions::default()).await
}

/// `viewer`'s sessions in relationships they may access (see [`accessible_to`]) that start
/// within `window`, earliest first.
pub async fn find_by_user_starting_in(
    db: &impl ConnectionTrait,
    viewer: &Visibility,
    window: Range<NaiveDateTime>,
) -> Result<Vec<Model>, Error> {
    find_by_user_filtered(
        db,
        viewer,
        SessionQueryOptions {
            starts_at_or_after: Some(window.start),
            starts_before: Some(window.end),
            sort_column: Some(Column::Date),
            sort_order: Some(Order::Asc),
            ..Default::default()
        },
    )
    .await
}

/// Whether session `session_id` belongs to a relationship `a` and `b` share while both are
/// still members of its organization (see [`coaching_relationship::members_between`]).
pub async fn is_between_members(
    db: &impl ConnectionTrait,
    session_id: Id,
    a: Id,
    b: Id,
) -> Result<bool, Error> {
    let session = Entity::find_by_id(session_id)
        .join(JoinType::InnerJoin, Relation::CoachingRelationships.def())
        .filter(coaching_relationship::members_between(a, b))
        .one(db)
        .await?;

    Ok(session.is_some())
}

/// One row of the monthly count aggregation for the user's coaching sessions.
///
/// `month` is `"YYYY-MM"` in the caller-supplied timezone's local calendar; a
/// session at `2026-06-01T02:00:00Z` falls in `"2026-05"` under
/// `America/Los_Angeles` and `"2026-06"` under `Europe/Berlin`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, FromQueryResult, ToSchema)]
pub struct CountByMonth {
    pub month: String,
    pub count: i64,
}

/// Counts coaching sessions per calendar month for relationships `viewer` may
/// access (see [`accessible_to`]), grouped by `date_trunc('month', date AT
/// TIME ZONE tz_name)`. Months with zero sessions are absent from the result.
///
/// `tz_name` must be a canonical IANA identifier; Postgres `AT TIME ZONE`
/// accepts it directly. Validate upstream (web layer) before calling.
///
/// Date bounds are half-open: `from_date` inclusive, `to_date` inclusive at
/// calendar-day precision (rows up through 23:59:59.999 on `to_date` count).
/// Mirrors the pattern in [`find_by_user_with_includes`].
pub async fn find_counts_by_month_for_user(
    db: &impl ConnectionTrait,
    viewer: &Visibility,
    from_date: chrono::NaiveDate,
    to_date: chrono::NaiveDate,
    tz_name: &str,
    coaching_relationship_id: Option<Id>,
    organization_id: Option<Id>,
) -> Result<Vec<CountByMonth>, Error> {
    let to_exclusive = to_date.succ_opt().ok_or_else(|| Error {
        source: None,
        error_kind: EntityApiErrorKind::Other("to_date is out of range".to_string()),
    })?;

    // Timezone-shifted month bucket. Postgres accepts canonical IANA names
    // directly via `AT TIME ZONE`; the upstream parse to `chrono_tz::Tz`
    // guarantees the value here is valid.
    //
    // GROUP BY and ORDER BY reference the SELECT alias `"month"` rather than
    // cloning the expression. Cloning would allocate a fresh `$N` placeholder
    // per appearance, and Postgres's grouped-column check compares expression
    // text before bind substitution -- so `$1::text` in SELECT and `$6::text`
    // in GROUP BY are treated as different expressions and the query fails
    // with SQLSTATE 42803. The alias keeps the binding to a single `$1`.
    let month_expr = Expr::cust_with_values(
        r#"to_char(date_trunc('month', "coaching_sessions"."date" AT TIME ZONE $1::text), 'YYYY-MM')"#,
        [tz_name.to_string()],
    );

    let rows = Entity::find()
        .select_only()
        .column_as(month_expr, "month")
        .column_as(Expr::cust("COUNT(*)::bigint"), "count")
        .join(JoinType::InnerJoin, Relation::CoachingRelationships.def())
        .filter(Column::Date.gte(from_date))
        .filter(Column::Date.lt(to_exclusive))
        .filter(accessible_to(viewer))
        .apply_if(coaching_relationship_id, |q: Select<Entity>, rel_id| {
            q.filter(Column::CoachingRelationshipId.eq(rel_id))
        })
        .apply_if(organization_id, |q: Select<Entity>, org_id| {
            q.filter(coaching_relationships::Column::OrganizationId.eq(org_id))
        })
        .group_by(Expr::cust(r#""month""#))
        .order_by(Expr::cust(r#""month""#), Order::Asc)
        .into_model::<CountByMonth>()
        .all(db)
        .await?;
    Ok(rows)
}

// One session per element of a user-session read. Related data is batch loaded for
// every session at once (`RelatedData`, `IN` queries) to avoid N+1 queries, then
// looked up per session here; `session` is flattened into the JSON root.

/// A coaching session with the related resources the request asked for.
///
/// The session's own fields sit at the top level. `viewer_last_viewed_at`,
/// `display_title` and `move_request` are always present (null when empty). The rest appear only when
/// requested via `include`: `relationship` adds `relationship` and its two
/// `participants`; `organization` adds `organization`; `goal` adds `goals`;
/// `agreements` adds `agreement`; `topics` adds `topics`; `series` adds `series`.
///
/// ```json
/// {
///   "id": "8d627d48-a4e2-49ef-9c49-4ddd98b38672",
///   "coaching_relationship_id": "aa26cf35-e07a-4e9b-9ef6-efa5724eaef2",
///   "date": "2026-07-29T15:53:39.165720",
///   "duration_minutes": 60,
///   "title": null,
///   "viewer_last_viewed_at": null,
///   "display_title": "Quarterly review",
///   "move_request": null,
///   "relationship": { "id": "aa26cf35-e07a-4e9b-9ef6-efa5724eaef2", "...": "..." },
///   "participants": [
///     { "id": "fa81f04e-fb59-4524-a4e2-ee1addb12d24", "role": "coach", "...": "..." },
///     { "id": "64f2aa5c-7146-4c3c-9476-48f65f6c9cec", "role": "coachee", "...": "..." }
///   ]
/// }
/// ```
#[derive(Debug, Clone, serde::Serialize, ToSchema)]
#[schema(as = domain::coaching_session::EnrichedSession)]
pub struct EnrichedSession {
    #[serde(flatten)]
    pub session: Model,
    /// The session's relationship.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relationship: Option<WithMembership>,
    /// The relationship's two people, the coach seat then the coachee seat.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<Vec<Participant>>, min_items = 2, max_items = 2)]
    pub participants: Option<[Participant; 2]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub organization: Option<organizations::Model>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub goals: Option<Vec<goals::Model>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agreement: Option<agreements::Model>,
    /// When the requesting user last viewed this session; null if never.
    pub viewer_last_viewed_at: Option<DateTimeWithTimeZone>,
    /// The session's title, else its first topic, else its first goal's title; null if none.
    pub display_title: Option<String>,
    /// The request to move this session that the requesting user should see; null if none.
    /// A `pending` request shows to both participants until the session starts. Otherwise the
    /// user's own latest request shows, to them only, until they mark it seen, even after the
    /// session starts: when it was `accepted` or `declined`, or `lapsed` because the session was
    /// moved elsewhere (not when it was moved back, nor when the relationship changed kind).
    pub move_request: Option<coaching_session_move_requests::Model>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topics: Option<Vec<coaching_session_topics::Model>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub series: Option<SeriesSummary>,
}

impl EnrichedSession {
    /// This session with its included relationship as `caller` sees it.
    pub fn for_caller(self, caller: &users::Model) -> Self {
        Self {
            relationship: self
                .relationship
                .map(|relationship| relationship.for_caller(caller)),
            ..self
        }
    }
}

/// The parts of a session's series the list view needs, without loading the series row.
#[derive(Debug, Clone, serde::Serialize, ToSchema)]
#[schema(as = domain::coaching_session::SeriesSummary)]
pub struct SeriesSummary {
    pub id: Id,
    /// Latest `date` across every session linked to the series.
    pub last_session_date: NaiveDateTime,
}

/// Configuration for which related resources to include when fetching coaching sessions.
///
/// # Purpose
/// This struct acts as a feature flag configuration for batch loading related resources.
/// It controls which additional database queries are executed beyond fetching the base
/// coaching sessions, enabling clients to request only the data they need.
///
/// # Design Rationale
/// Using boolean flags instead of an enum allows for:
/// - Multiple resources to be requested simultaneously
/// - Fine-grained control over query execution
/// - Easy addition of new optional resources without breaking changes
/// - Zero-cost abstraction (Copy trait) for passing options around
///
/// # Relationship Dependencies
/// Some resources have dependencies on others due to database foreign key relationships:
/// - `organization` requires `relationship` because organizations are linked via coaching_relationships
/// - The `validate()` method enforces these constraints at the API boundary
///
/// # Usage Example
/// ```rust
/// use entity_api::coaching_session::IncludeOptions;
///
/// // Create options requesting relationship and organization data
/// let mut options = IncludeOptions::none();
/// options.relationship = true;
/// options.organization = true;
/// options.validate().unwrap(); // Passes: organization depends on relationship
///
/// // This would fail validation:
/// let mut invalid = IncludeOptions::none();
/// invalid.organization = true;  // Without relationship: true
/// assert!(invalid.validate().is_err()); // Error: organization requires relationship
/// ```
#[derive(Debug, Clone, Copy, Default)]
pub struct IncludeOptions {
    pub relationship: bool,
    pub organization: bool,
    pub goal: bool,
    pub agreements: bool,
    pub topics: bool,
    pub series: bool,
}

impl IncludeOptions {
    /// Creates an `IncludeOptions` with all resources disabled.
    ///
    /// This is the baseline configuration - only the base coaching session data
    /// will be fetched without any related resources.
    pub fn none() -> Self {
        Self {
            relationship: false,
            organization: false,
            goal: false,
            agreements: false,
            topics: false,
            series: false,
        }
    }

    /// Returns true if any option requires loading coaching_relationships data.
    ///
    /// This helper method determines whether we need to execute the batch query
    /// for coaching_relationships. Currently, both the `relationship` and `organization`
    /// options require this data (organization is accessed via relationship.organization_id).
    pub fn needs_relationships(&self) -> bool {
        self.relationship || self.organization
    }

    /// Validates that the include options form a valid dependency graph.
    ///
    /// # Validation Rules
    /// - `organization = true` requires `relationship = true`
    ///   (organizations are accessed through coaching_relationships)
    ///
    /// # Errors
    /// Returns `EntityApiErrorKind::InvalidQueryTerm` if validation fails.
    ///
    /// # Why This Matters
    /// Early validation at the entity_api layer prevents invalid database queries
    /// and provides clear error messages to clients about invalid include combinations.
    pub fn validate(&self) -> Result<(), Error> {
        // organization requires relationship (can't get org without relationship)
        if self.organization && !self.relationship {
            return Err(Error {
                source: None,
                error_kind: EntityApiErrorKind::InvalidQueryTerm,
            });
        }
        Ok(())
    }
}
/// Filtering and sorting options for a user's coaching-session query. Excludes
/// related-data includes, which the enriching wrapper takes as a separate argument
/// (see [`find_by_user_with_includes`]).
#[derive(Debug, Default)]
pub struct SessionQueryOptions {
    /// Filter sessions to only those in this coaching relationship
    pub coaching_relationship_id: Option<Id>,
    /// Filter sessions to only those whose relationship belongs to this organization
    pub organization_id: Option<Id>,
    /// Filter sessions starting from this date (inclusive). Interpreted in
    /// `tz` when present; otherwise UTC.
    pub from_date: Option<chrono::NaiveDate>,
    /// Filter sessions up to this date (inclusive at calendar-day precision).
    /// Interpreted in `tz` when present; otherwise UTC.
    pub to_date: Option<chrono::NaiveDate>,
    /// Optional canonical IANA timezone name for evaluating `from_date` and
    /// `to_date` as calendar-day boundaries in that zone. `None` = UTC-naive.
    /// Validate upstream (web layer); this layer trusts the value.
    pub tz: Option<String>,
    /// Filter sessions starting at or after this UTC instant.
    pub starts_at_or_after: Option<NaiveDateTime>,
    /// Filter sessions starting strictly before this UTC instant.
    pub starts_before: Option<NaiveDateTime>,
    /// Column to sort results by
    pub sort_column: Option<coaching_sessions::Column>,
    /// Sort direction (ascending or descending)
    pub sort_order: Option<sea_orm::Order>,
}

/// Base query for a user's coaching sessions: the optional tz-aware date window,
/// relationship, and sort filters applied to the sessions of relationships `viewer`
/// may access. Returns plain models (no enrichment). The shared base for
/// [`find_by_user`] (no filters) and the enriching [`find_by_user_with_includes`].
async fn find_by_user_filtered(
    db: &impl ConnectionTrait,
    viewer: &Visibility,
    options: SessionQueryOptions,
) -> Result<Vec<Model>, Error> {
    // With `tz`, each calendar-day bound is shifted via `AT TIME ZONE`, mirroring the
    // expression used by `find_counts_by_month_for_user`. Without it, a day bound is the
    // instant at its UTC midnight, combined with any explicit instant bound.
    let tz = options.tz.as_deref();
    let day_after = |to: chrono::NaiveDate| to.succ_opt().unwrap_or(to);
    let lower_bound_filter = tz.zip(options.from_date).map(|(tz_name, from)| {
        Expr::cust_with_values(
            r#""coaching_sessions"."date" >= ($1::timestamp AT TIME ZONE $2::text) AT TIME ZONE 'UTC'"#,
            [
                sea_orm::Value::from(from),
                sea_orm::Value::from(tz_name.to_string()),
            ],
        )
    });
    let upper_bound_filter = tz.zip(options.to_date).map(|(tz_name, to)| {
        Expr::cust_with_values(
            r#""coaching_sessions"."date" < ($1::timestamp AT TIME ZONE $2::text) AT TIME ZONE 'UTC'"#,
            [
                sea_orm::Value::from(day_after(to)),
                sea_orm::Value::from(tz_name.to_string()),
            ],
        )
    });
    let utc_midnight = |day: chrono::NaiveDate| day.and_time(NaiveTime::MIN);
    let utc_days = tz.is_none();
    let starts_at_or_after = [
        options.starts_at_or_after,
        options.from_date.filter(|_| utc_days).map(utc_midnight),
    ]
    .into_iter()
    .flatten()
    .max();
    let starts_before = [
        options.starts_before,
        options
            .to_date
            .filter(|_| utc_days)
            .map(|to| utc_midnight(day_after(to))),
    ]
    .into_iter()
    .flatten()
    .min();

    // Single fluent builder chain. Each optional knob lands as an `apply_if`
    // so the "is the knob present" branch never escapes into the surrounding
    // function body.
    let query = Entity::find()
        .join(JoinType::InnerJoin, Relation::CoachingRelationships.def())
        .filter(accessible_to(viewer))
        .apply_if(
            options.coaching_relationship_id,
            |q: Select<Entity>, rel_id| {
                q.filter(coaching_sessions::Column::CoachingRelationshipId.eq(rel_id))
            },
        )
        .apply_if(options.organization_id, |q: Select<Entity>, org_id| {
            q.filter(coaching_relationships::Column::OrganizationId.eq(org_id))
        })
        .apply_if(lower_bound_filter, |q: Select<Entity>, expr| q.filter(expr))
        .apply_if(upper_bound_filter, |q: Select<Entity>, expr| q.filter(expr))
        .apply_if(starts_at_or_after, |q: Select<Entity>, start| {
            q.filter(coaching_sessions::Column::Date.gte(start))
        })
        .apply_if(starts_before, |q: Select<Entity>, end| {
            q.filter(coaching_sessions::Column::Date.lt(end))
        })
        .apply_if(
            options.sort_column.zip(options.sort_order),
            |q: Select<Entity>, (col, ord)| q.order_by(col, ord),
        );

    Ok(query.all(db).await?)
}

/// Find a user's sessions, then enrich with view markers and any requested related
/// data (relationship, organization, goals, agreements, topics). Filtering and
/// sorting are delegated to [`find_by_user_filtered`]; this wrapper layers
/// enrichment on top.
pub async fn find_by_user_with_includes(
    db: &impl ConnectionTrait,
    viewer: &Visibility,
    options: SessionQueryOptions,
    includes: IncludeOptions,
) -> Result<Vec<EnrichedSession>, Error> {
    includes.validate()?;

    let sessions = find_by_user_filtered(db, viewer, options).await?;
    enrich(db, sessions, viewer.user_id, includes).await
}

/// Sessions nearest a point in time, for each of several relationships: per relationship,
/// up to `before` strictly earlier and up to `after` at or later.
/// See [`find_nearest_by_user_with_includes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NearestWindow {
    pub coaching_relationship_ids: Vec<Id>,
    /// UTC instant the window is centered on; a session exactly here counts as after.
    pub around: NaiveDateTime,
    pub before: u64,
    pub after: u64,
}

/// The window's sessions across its relationships, latest first (ties by id), enriched
/// like [`find_by_user_with_includes`].
///
/// A relationship `viewer` may not access (see [`accessible_to`]) contributes nothing,
/// matching how the list read's relationship filter behaves. One statement, however many
/// relationships.
pub async fn find_nearest_by_user_with_includes(
    db: &impl ConnectionTrait,
    viewer: &Visibility,
    window: NearestWindow,
    includes: IncludeOptions,
) -> Result<Vec<EnrichedSession>, Error> {
    includes.validate()?;

    let Some(ids) = nearest_ids(&window) else {
        return Ok(Vec::new());
    };
    let sessions = Entity::find()
        .join(JoinType::InnerJoin, Relation::CoachingRelationships.def())
        .filter(accessible_to(viewer))
        .filter(Column::Id.in_subquery(ids))
        .order_by_desc(Column::Date)
        .order_by_desc(Column::Id)
        .all(db)
        .await?;
    enrich(db, sessions, viewer.user_id, includes).await
}

/// The ids of the window's sessions: for each relationship, the [`latest`] `before` sessions
/// before `around` and the [`earliest`] `after` at or after it, as one `UNION ALL`. Each part
/// is an index read that stops at its count, so a long history costs nothing extra. `None`
/// for a window with no relationships.
fn nearest_ids(window: &NearestWindow) -> Option<SelectStatement> {
    window
        .coaching_relationship_ids
        .iter()
        .flat_map(|&relationship_id| {
            [
                latest(
                    relationship_id,
                    Column::Date.lt(window.around),
                    window.before,
                ),
                earliest(
                    relationship_id,
                    Column::Date.gte(window.around),
                    window.after,
                ),
            ]
        })
        .map(ids_of)
        .reduce(|mut all, side| {
            all.union(UnionType::All, side);
            all
        })
}

/// The ids `side` selects, wrapped so its `ORDER BY` and `LIMIT` stay inside one part of a
/// `UNION`.
fn ids_of(side: Select<Entity>) -> SelectStatement {
    Query::select()
        .column(Column::Id)
        .from_subquery(side.select_only().column(Column::Id).into_query(), SIDE)
        .to_owned()
}

const SIDE: &str = "side";

/// Adds view markers, display titles, move requests and the requested related data to
/// `sessions`, keeping their order. `viewer_id` is whose view markers and requests to load.
async fn enrich(
    db: &impl ConnectionTrait,
    sessions: Vec<Model>,
    viewer_id: Id,
    includes: IncludeOptions,
) -> Result<Vec<EnrichedSession>, Error> {
    // View markers load unconditionally so `viewer_last_viewed_at` is present on
    // every response (null when never viewed).
    let session_ids: Vec<Id> = sessions.iter().map(|s| s.id).collect();
    let views = batch_load_views(db, &session_ids, viewer_id).await?;

    // `load_related_data` runs no queries for an unset include, so one assembly
    // pass covers both the bare and fully-included cases.
    let related_data = load_related_data(db, &sessions, includes).await?;

    // Compose `display_title` unconditionally (like the view markers) so every
    // response carries one canonical title (null when nothing derives).
    let display_titles =
        super::coaching_session_display_title::batch_load_display_titles(db, &sessions).await?;

    // Like the view markers, so `move_request` is present on every response.
    let move_requests =
        crate::coaching_session_move_request::find_shown_to(db, viewer_id, &sessions).await?;

    Ok(sessions
        .into_iter()
        .map(|session| {
            assemble_enriched_session(
                session,
                &related_data,
                includes,
                &views,
                &display_titles,
                &move_requests,
            )
        })
        .collect())
}

/// Internal lookup tables for batch-loaded related data (not serialized).
///
/// This struct stores ALL related resources in HashMaps for O(1) lookup during assembly.
/// Contrast with `EnrichedSession`, which holds the specific related data for a single session.
///
/// **Usage:** Temporary container used only within `find_by_user_with_includes`:
/// 1. Load phase: Execute bulk queries, populate these HashMaps
/// 2. Assembly phase: For each session, lookup its specific related data by ID
/// 3. Discard: This struct is not returned to clients
#[derive(Debug, Default)]
struct RelatedData {
    relationships: HashMap<Id, WithMembership>,
    users: HashMap<Id, users::Model>,
    organizations: HashMap<Id, organizations::Model>,
    goals: HashMap<Id, Vec<goals::Model>>,
    agreements: HashMap<Id, agreements::Model>,
    topics: HashMap<Id, Vec<coaching_session_topics::Model>>,
    series_last_dates: HashMap<Id, NaiveDateTime>,
}

/// Load all requested related data in efficient batches
async fn load_related_data(
    db: &impl ConnectionTrait,
    sessions: &[Model],
    includes: IncludeOptions,
) -> Result<RelatedData, Error> {
    let mut data = RelatedData::default();

    // Extract IDs for batch loading
    let relationship_ids: Vec<Id> = sessions
        .iter()
        .map(|s| s.coaching_relationship_id)
        .collect();
    let session_ids: Vec<Id> = sessions.iter().map(|s| s.id).collect();

    // Load relationships (needed for both relationship and organization includes)
    if includes.needs_relationships() {
        data.relationships = batch_load_relationships(db, &relationship_ids).await?;
    }

    // Load both participants of each relationship if relationship is included
    if includes.relationship {
        let user_ids: Vec<Id> = data
            .relationships
            .values()
            .flat_map(|r| [r.relationship.coach_id, r.relationship.coachee_id])
            .collect();
        data.users = batch_load_users(db, &user_ids).await?;
    }

    // Load organizations if requested
    if includes.organization {
        let org_ids: Vec<Id> = data
            .relationships
            .values()
            .map(|r| r.relationship.organization_id)
            .collect();
        data.organizations = batch_load_organizations(db, &org_ids).await?;
    }

    // Load goals by session_id
    if includes.goal {
        data.goals = batch_load_goals(db, &session_ids).await?;
    }

    // Load agreements by session_id
    if includes.agreements {
        data.agreements = batch_load_agreements(db, &session_ids).await?;
    }

    // Load topics by session_id
    if includes.topics {
        data.topics = batch_load_topics(db, &session_ids).await?;
    }

    // Load each series' latest session date by series_id
    if includes.series {
        let mut series_ids: Vec<Id> = sessions
            .iter()
            .filter_map(|s| s.coaching_session_series_id)
            .collect();
        series_ids.sort_unstable();
        series_ids.dedup();
        data.series_last_dates = batch_load_series_summaries(db, &series_ids).await?;
    }

    Ok(data)
}

/// Batch load coaching relationships by IDs, with their participants' membership, in one query
async fn batch_load_relationships(
    db: &impl ConnectionTrait,
    ids: &[Id],
) -> Result<HashMap<Id, WithMembership>, Error> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }

    let query = coaching_relationships::Entity::find()
        .filter(coaching_relationships::Column::Id.is_in(ids.iter().copied()));
    Ok(select_membership(query)
        .into_model::<WithMembership>()
        .all(db)
        .await?
        .into_iter()
        .map(|r| (r.relationship.id, r))
        .collect())
}

/// Batch load users by IDs
async fn batch_load_users(
    db: &impl ConnectionTrait,
    ids: &[Id],
) -> Result<HashMap<Id, users::Model>, Error> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }

    Ok(users::Entity::find()
        .filter(users::Column::Id.is_in(ids.iter().copied()))
        .all(db)
        .await?
        .into_iter()
        .map(|u| (u.id, u))
        .collect())
}

/// Batch load organizations by IDs
async fn batch_load_organizations(
    db: &impl ConnectionTrait,
    ids: &[Id],
) -> Result<HashMap<Id, organizations::Model>, Error> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }

    Ok(organizations::Entity::find()
        .filter(organizations::Column::Id.is_in(ids.iter().copied()))
        .all(db)
        .await?
        .into_iter()
        .map(|o| (o.id, o))
        .collect())
}

/// Batch load goals by session IDs via the coaching_sessions_goals join table.
///
/// Delegates to [`super::coaching_session_goal::find_goals_grouped_by_session_ids`] for
/// the DB query and grouping, then caps at [`super::goal::max_in_progress_goals`] per session.
async fn batch_load_goals(
    db: &impl ConnectionTrait,
    session_ids: &[Id],
) -> Result<HashMap<Id, Vec<goals::Model>>, Error> {
    let all_goals =
        super::coaching_session_goal::find_goals_grouped_by_session_ids(db, session_ids).await?;

    let max_goals = super::goal::max_in_progress_goals();

    let map: HashMap<Id, Vec<goals::Model>> = all_goals
        .into_iter()
        .map(|(session_id, goals)| {
            let capped: Vec<_> = goals.into_iter().take(max_goals).collect();
            (session_id, capped)
        })
        .collect();

    debug!(
        "batch_load_goals: loaded goals for {} of {} sessions",
        map.len(),
        session_ids.len()
    );

    Ok(map)
}

/// Batch load agreements by session IDs
async fn batch_load_agreements(
    db: &impl ConnectionTrait,
    session_ids: &[Id],
) -> Result<HashMap<Id, agreements::Model>, Error> {
    if session_ids.is_empty() {
        return Ok(HashMap::new());
    }

    Ok(agreements::Entity::find()
        .filter(agreements::Column::CoachingSessionId.is_in(session_ids.iter().copied()))
        .all(db)
        .await?
        .into_iter()
        .map(|a| (a.coaching_session_id, a))
        .collect())
}

/// Batch load this viewer's view markers by session id (session_id -> last_viewed_at).
async fn batch_load_views(
    db: &impl ConnectionTrait,
    session_ids: &[Id],
    viewer_id: Id,
) -> Result<HashMap<Id, DateTimeWithTimeZone>, Error> {
    if session_ids.is_empty() {
        return Ok(HashMap::new());
    }

    Ok(coaching_session_views::Entity::find()
        .filter(
            coaching_session_views::Column::CoachingSessionId.is_in(session_ids.iter().copied()),
        )
        .filter(coaching_session_views::Column::UserId.eq(viewer_id))
        .all(db)
        .await?
        .into_iter()
        .map(|v| (v.coaching_session_id, v.last_viewed_at))
        .collect())
}

/// Batch load topics by session IDs, pre-sorted by display_order then created_at.
async fn batch_load_topics(
    db: &impl ConnectionTrait,
    session_ids: &[Id],
) -> Result<HashMap<Id, Vec<coaching_session_topics::Model>>, Error> {
    if session_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut map: HashMap<Id, Vec<coaching_session_topics::Model>> = HashMap::new();
    for topic in coaching_session_topics::Entity::find()
        .filter(
            coaching_session_topics::Column::CoachingSessionId.is_in(session_ids.iter().copied()),
        )
        .filter(coaching_session_topics::Column::DeletedAt.is_null())
        .order_by_asc(coaching_session_topics::Column::DisplayOrder)
        .order_by_asc(coaching_session_topics::Column::CreatedAt)
        .all(db)
        .await?
    {
        map.entry(topic.coaching_session_id)
            .or_default()
            .push(topic);
    }
    Ok(map)
}

#[derive(Debug, FromQueryResult)]
struct SeriesLastDate {
    coaching_session_series_id: Id,
    last_session_date: NaiveDateTime,
}

/// Batch load the latest session date of each series (series_id -> MAX(date)).
async fn batch_load_series_summaries(
    db: &impl ConnectionTrait,
    series_ids: &[Id],
) -> Result<HashMap<Id, NaiveDateTime>, Error> {
    if series_ids.is_empty() {
        return Ok(HashMap::new());
    }

    Ok(Entity::find()
        .select_only()
        .column(Column::CoachingSessionSeriesId)
        .column_as(Column::Date.max(), "last_session_date")
        .filter(Column::CoachingSessionSeriesId.is_in(series_ids.iter().copied()))
        .group_by(Column::CoachingSessionSeriesId)
        .into_model::<SeriesLastDate>()
        .all(db)
        .await?
        .into_iter()
        .map(|r| (r.coaching_session_series_id, r.last_session_date))
        .collect())
}

/// `rel`'s two people, the coach seat first; `None` if either is missing from `users`.
fn participants(
    rel: &WithMembership,
    users: &HashMap<Id, users::Model>,
) -> Option<[Participant; 2]> {
    let participant = |seat: Seat, is_member: bool| {
        users
            .get(&rel.relationship.participant(seat))
            .map(|user| Participant::new(&rel.relationship, seat, user, is_member))
    };
    Some([
        participant(Seat::CoachId, rel.membership.coach_is_member)?,
        participant(Seat::CoacheeId, rel.membership.coachee_is_member)?,
    ])
}

/// Assemble an enriched session from base session and related data.
///
/// `includes` is needed to distinguish "not requested" (`None`) from
/// "requested but empty" (`Some(vec![])`) so the frontend can tell
/// the difference instead of getting stuck in a loading state.
fn assemble_enriched_session(
    session: Model,
    related: &RelatedData,
    includes: IncludeOptions,
    views: &HashMap<Id, DateTimeWithTimeZone>,
    display_titles: &HashMap<Id, Option<String>>,
    move_requests: &HashMap<Id, coaching_session_move_requests::Model>,
) -> EnrichedSession {
    let relationship = related
        .relationships
        .get(&session.coaching_relationship_id)
        .cloned();

    let participants = relationship
        .as_ref()
        .and_then(|rel| participants(rel, &related.users));

    let organization = relationship.as_ref().and_then(|rel| {
        related
            .organizations
            .get(&rel.relationship.organization_id)
            .cloned()
    });

    let goals = if includes.goal {
        Some(related.goals.get(&session.id).cloned().unwrap_or(vec![]))
    } else {
        None
    };

    let agreement = related.agreements.get(&session.id).cloned();

    let viewer_last_viewed_at = views.get(&session.id).copied();

    let display_title = display_titles.get(&session.id).cloned().flatten();

    let move_request = move_requests.get(&session.id).cloned();

    let topics = if includes.topics {
        Some(related.topics.get(&session.id).cloned().unwrap_or_default())
    } else {
        None
    };

    let series = session
        .coaching_session_series_id
        .filter(|_| includes.series)
        .and_then(|id| {
            related
                .series_last_dates
                .get(&id)
                .map(|&last_session_date| SeriesSummary {
                    id,
                    last_session_date,
                })
        });

    EnrichedSession {
        session,
        relationship,
        participants,
        organization,
        goals,
        agreement,
        viewer_last_viewed_at,
        display_title,
        move_request,
        topics,
        series,
    }
}

#[cfg(test)]
#[path = "coaching_session_normalize_tests.rs"]
mod normalize_tests;

#[cfg(test)]
#[cfg(feature = "mock")]
#[path = "coaching_session_org_scope_tests.rs"]
mod org_scope_tests;

#[cfg(test)]
#[cfg(feature = "mock")]
#[path = "coaching_session_nearest_tests.rs"]
mod nearest_tests;

#[cfg(test)]
#[cfg(feature = "mock")]
mod tests {
    use super::*;
    use entity::meeting_provider::Provider;
    use entity::Id;
    use sea_orm::sea_query::{Alias, PostgresQueryBuilder};
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult, Statement, Transaction, Value};

    /// `user_id` as a SuperAdmin, whose reads carry no organization predicate.
    fn viewer(user_id: Id) -> Visibility {
        Visibility {
            is_super_admin: true,
            ..member(user_id, Id::new_v4())
        }
    }

    /// A non-SuperAdmin `user_id` holding a role in `organization_id` only.
    fn member(user_id: Id, organization_id: Id) -> Visibility {
        Visibility {
            user_id,
            is_super_admin: false,
            admin_org_ids: vec![],
            member_org_ids: vec![organization_id],
        }
    }

    /// Sessions lock in id order whatever order they are given in.
    #[tokio::test]
    async fn acquire_advisory_locks_locks_in_id_order() -> Result<(), Error> {
        let (low, high) = (Id::from_u128(1), Id::from_u128(2));
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_exec_results([MockExecResult::default(), MockExecResult::default()])
            .into_connection();

        acquire_advisory_locks(&db, [high, low]).await?;

        let keys = db
            .into_transaction_log()
            .iter()
            .flat_map(|txn| txn.statements())
            .map(|stmt| stmt.values.clone())
            .collect::<Vec<_>>();
        assert_eq!(
            keys,
            [low, high]
                .map(|id| Some(sea_orm::Values(vec![advisory_lock_key(id).into()])))
                .to_vec()
        );
        Ok(())
    }

    /// The claim has to select and write in one statement, and the conflict clause has
    /// to skip rows already current. If a refactor split it into a SELECT followed by an
    /// INSERT, or dropped the `WHERE` on the `DO UPDATE`, two replicas would double-send
    /// or every tick would resend an already-sent reminder. None of that is visible in
    /// the returned rows, so assert on the SQL itself.
    #[tokio::test]
    async fn claim_due_reminders_upserts_and_skips_already_current_pairs() -> Result<(), Error> {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<Model>::new()])
            .into_connection();

        let now = chrono::NaiveDate::from_ymd_opt(2026, 6, 1)
            .unwrap()
            .and_hms_opt(9, 0, 0)
            .unwrap();

        claim_due_reminders(&db, now, chrono::Duration::hours(24), 200).await?;

        let sql = format!("{:?}", db.into_transaction_log()[0]);

        assert!(
            sql.contains("INSERT INTO refactor_platform.coaching_session_reminders"),
            "the claim must be the write itself, got: {sql}"
        );
        assert!(
            sql.contains("ON CONFLICT (coaching_session_id, user_id) DO UPDATE"),
            "the unique index must arbitrate between replicas, got: {sql}"
        );
        assert!(
            sql.contains("WHERE coaching_session_reminders.sent_for_start")
                && sql.contains("IS DISTINCT FROM EXCLUDED.sent_for_start"),
            "an already-current pair must not be reclaimed and resent, got: {sql}"
        );
        assert!(
            sql.contains("csr.sent_for_start IS DISTINCT FROM cs.date"),
            "a rescheduled session must fall back in scope, got: {sql}"
        );
        assert!(
            sql.contains("RETURNING coaching_session_id, user_id"),
            "the claimed pairs are the work list, got: {sql}"
        );
        assert!(
            sql.contains("claim_id = gen_random_uuid()"),
            "each claim needs a fresh token, or a session moved away and back lets a \
             stale caller confirm or release someone else's claim, got: {sql}"
        );

        Ok(())
    }

    /// A session booked on shorter notice than the lead already had its scheduled-session
    /// email, which said the same thing a reminder would. Without this the coachee gets
    /// two near-identical emails minutes apart.
    #[tokio::test]
    async fn claim_due_reminders_skips_sessions_booked_on_short_notice() -> Result<(), Error> {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<Model>::new()])
            .into_connection();

        let now = chrono::NaiveDate::from_ymd_opt(2026, 6, 1)
            .unwrap()
            .and_hms_opt(9, 0, 0)
            .unwrap();

        claim_due_reminders(&db, now, chrono::Duration::hours(24), 200).await?;

        let sql = format!("{:?}", db.into_transaction_log()[0]);

        let (_, filter) = sql
            .split_once("WHERE cs.date > $1")
            .expect("the due filter follows the joins");
        let (filter, _) = filter
            .split_once("csr.sent_for_start")
            .expect("the notice test precedes the claim test");
        assert!(
            filter.contains(
                "n.notice_given_at IS NULL OR cs.date > (n.notice_given_at AT TIME ZONE 'UTC')"
            ),
            "notice must be measured from when the coachee was last told the time, by their \
             own row, and a session with no row must still be reminded, got: {filter}"
        );
        assert!(
            !sql.contains("cs.notice_given_at"),
            "the session no longer carries a notice of its own, got: {sql}"
        );
        let (_, join) = sql
            .split_once("LEFT JOIN refactor_platform.coaching_session_notices n")
            .expect("the coachee's notice row is joined");
        let (join, _) = join
            .split_once("WHERE")
            .expect("the join ends at the filter");
        assert!(
            join.contains("n.coaching_session_id = cs.id")
                && join.contains("n.user_id = cr.coachee_id"),
            "the notice must be the reminder recipient's own, keyed to the coachee, got: {join}"
        );
        assert!(
            sql.contains("($2::timestamp - $1::timestamp)"),
            "the notice test must reuse the window's own bounds, or a lead change moves \
             one and not the other, got: {sql}"
        );

        Ok(())
    }

    /// Removing someone from an organization leaves their relationships and sessions in
    /// place, so without a membership test the sweep would keep mailing a former member
    /// session, coach, and meeting details indefinitely.
    #[tokio::test]
    async fn claim_due_reminders_skips_former_organization_members() -> Result<(), Error> {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<Model>::new()])
            .into_connection();

        let now = chrono::NaiveDate::from_ymd_opt(2026, 6, 1)
            .unwrap()
            .and_hms_opt(9, 0, 0)
            .unwrap();

        claim_due_reminders(&db, now, chrono::Duration::hours(24), 200).await?;

        let sql = format!("{:?}", db.into_transaction_log()[0]);

        assert!(
            sql.contains("FROM refactor_platform.user_roles ur"),
            "eligibility must be checked against current membership, got: {sql}"
        );
        assert!(
            sql.contains("ur.user_id = cr.coachee_id")
                && sql.contains("ur.organization_id = cr.organization_id"),
            "membership must be scoped to this session's organization, got: {sql}"
        );
        assert!(
            sql.contains("AND EXISTS ("),
            "membership must be a semi-join: joining user_roles would duplicate a row per \
             role and the upsert cannot touch one twice, got: {sql}"
        );
        assert!(
            sql.contains("ur.organization_id IS NULL AND ur.role = 'super_admin'"),
            "a global SuperAdmin holds no organization row and must still count, \
             matching user_role::is_member, got: {sql}"
        );

        Ok(())
    }

    /// `is_member`'s conditions, spelled the way the reminder's raw SQL spells them.
    fn is_member_conditions() -> Vec<String> {
        let sql = Query::select()
            .expr(crate::user_role::is_member(
                Expr::col((Alias::new("cr"), Alias::new("coachee_id"))),
                Expr::col((Alias::new("cr"), Alias::new("organization_id"))),
            ))
            .to_string(PostgresQueryBuilder)
            .replace('"', "")
            .replace("(CAST('super_admin' AS role))", "'super_admin'")
            .replace("user_roles.", "ur.");
        let (_, filter) = sql.split_once(" WHERE ").expect("is_member filters");
        filter
            .split(" AND ")
            .flat_map(|part| part.split(" OR "))
            .map(|condition| condition.trim_matches(['(', ')']).to_string())
            .collect()
    }

    /// `is_unannounced` rendered for session `cs`, as `(table, condition)` spelled the way the
    /// reminder's raw SQL spells them.
    fn is_unannounced_parts() -> (String, String) {
        let sql = Query::select()
            .expr(crate::coaching_session_pending_reschedule::is_unannounced(
                Expr::col((Alias::new("cs"), Alias::new("id"))),
            ))
            .to_string(PostgresQueryBuilder)
            .replace('"', "")
            .replace("coaching_session_pending_reschedules.", "p.");
        let (_, from) = sql
            .split_once("SELECT 1 FROM ")
            .expect("is_unannounced selects");
        let (table, condition) = from.split_once(" WHERE ").expect("is_unannounced filters");
        (
            table.to_string(),
            condition.trim_end_matches(')').to_string(),
        )
    }

    /// The reminder claim hand-writes `is_member` in raw SQL; this keeps the two in step.
    #[tokio::test]
    async fn claim_due_reminders_membership_mirrors_is_member() -> Result<(), Error> {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<Model>::new()])
            .into_connection();
        let now = chrono::NaiveDate::from_ymd_opt(2026, 6, 1)
            .unwrap()
            .and_hms_opt(9, 0, 0)
            .unwrap();

        claim_due_reminders(&db, now, chrono::Duration::hours(24), 200).await?;

        let log = db.into_transaction_log();
        let sql = &log[0].statements()[0].sql;
        let conditions = is_member_conditions();
        assert_eq!(conditions.len(), 4, "{conditions:?}");
        for condition in &conditions {
            assert!(sql.contains(condition.as_str()), "{condition}: {sql}");
        }
        Ok(())
    }

    /// A reminder for a session with an unannounced change would state a time participants
    /// were never told.
    #[tokio::test]
    async fn claim_due_reminders_skips_sessions_with_a_pending_reschedule() -> Result<(), Error> {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<Model>::new()])
            .into_connection();

        let now = chrono::NaiveDate::from_ymd_opt(2026, 6, 1)
            .unwrap()
            .and_hms_opt(9, 0, 0)
            .unwrap();

        claim_due_reminders(&db, now, chrono::Duration::hours(24), 200).await?;

        let log = db.into_transaction_log();
        let sql = &log[0].statements()[0].sql;
        let not_exists = sql
            .find("NOT EXISTS")
            .expect("the claim must exclude sessions with a pending reschedule");

        let (table, condition) = is_unannounced_parts();
        for part in [
            format!("SELECT 1 FROM {table} p"),
            format!("WHERE {condition}"),
        ] {
            assert!(
                sql[not_exists..].contains(&part),
                "the exclusion must mirror is_unannounced: {part}: {sql}"
            );
        }

        Ok(())
    }

    /// The claim is per recipient, not per session, so the pair a later phase adds
    /// cannot be starved by a session-level lock or dropped by a session-level key.
    #[tokio::test]
    async fn claim_due_reminders_keys_the_claim_by_recipient() -> Result<(), Error> {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<Model>::new()])
            .into_connection();

        let now = chrono::NaiveDate::from_ymd_opt(2026, 6, 1)
            .unwrap()
            .and_hms_opt(9, 0, 0)
            .unwrap();

        claim_due_reminders(&db, now, chrono::Duration::hours(24), 200).await?;

        let sql = format!("{:?}", db.into_transaction_log()[0]);

        assert!(
            sql.contains("csr.user_id = cr.coachee_id"),
            "due-ness must be evaluated per recipient, got: {sql}"
        );
        assert!(
            !sql.contains("FOR UPDATE"),
            "locking the session row would make two recipients contend, got: {sql}"
        );

        Ok(())
    }

    /// The SQL text of one claim, read back from the mock.
    async fn claim_sql() -> Result<String, Error> {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<Model>::new()])
            .into_connection();
        let now = chrono::NaiveDate::from_ymd_opt(2026, 6, 1)
            .unwrap()
            .and_hms_opt(9, 0, 0)
            .unwrap();

        claim_due_reminders(&db, now, chrono::Duration::hours(24), 200).await?;

        Ok(db.into_transaction_log()[0].statements()[0].sql.clone())
    }

    /// The candidate `SELECT` for the participant in `column`, if the claim has one.
    fn candidate_for<'a>(sql: &'a str, column: &str) -> Option<&'a str> {
        sql.split("UNION")
            .find(|branch| branch.contains(&format!("{column} AS user_id")))
    }

    /// The kinds a candidate `SELECT` is limited to.
    fn kinds_of(candidate: &str) -> Vec<String> {
        let (_, kinds) = candidate
            .split_once("cr.kind IN (")
            .expect("each candidate is limited by kind");
        let (kinds, _) = kinds.split_once(')').expect("the kind list closes");
        kinds
            .split(", ")
            .map(|kind| kind.trim_matches('\'').to_string())
            .collect()
    }

    /// JOB-06: both colleagues are reminded, each on their own claim, notice and membership,
    /// while coaching still reminds only the coachee.
    #[tokio::test]
    async fn claim_due_reminders_also_reminds_the_coach_seat_of_a_colleague_relationship(
    ) -> Result<(), Error> {
        let sql = claim_sql().await?;

        let coachee = candidate_for(&sql, "cr.coachee_id").expect("the coachee is reminded");
        assert_eq!(kinds_of(coachee), ["coaching", "colleague"], "{coachee}");

        let coach = candidate_for(&sql, "cr.coach_id").expect("a colleague is reminded");
        assert_eq!(kinds_of(coach), ["colleague"], "{coach}");
        for key in [
            "csr.user_id = cr.coach_id",
            "n.user_id = cr.coach_id",
            "ur.user_id = cr.coach_id",
        ] {
            assert!(coach.contains(key), "{key}: {coach}");
        }
        assert!(
            !coach.contains("cr.coachee_id"),
            "the coach's candidate must not read the coachee's rows, got: {coach}"
        );
        assert!(
            sql.contains(") candidates\n               ORDER BY date\n               LIMIT $3"),
            "one limit spans every candidate, got: {sql}"
        );

        Ok(())
    }

    /// The claim's candidates are what `Rules::is_reminded` says for every kind and seat.
    #[tokio::test]
    async fn claim_due_reminders_candidates_mirror_is_reminded() -> Result<(), Error> {
        let sql = claim_sql().await?;

        for seat in [Seat::CoachId, Seat::CoacheeId] {
            let listed = candidate_for(&sql, &reminder_seat_column(seat))
                .map(kinds_of)
                .unwrap_or_default();
            for kind in Kind::iter() {
                assert_eq!(
                    listed.contains(&kind.to_value()),
                    kind.rules().is_reminded(seat),
                    "{kind:?} {seat:?}: {sql}"
                );
            }
        }

        Ok(())
    }

    /// A failed send must hand back only that recipient's claim. Scoping the delete to
    /// the session alone would release a second recipient's claim too, resending theirs.
    #[tokio::test]
    async fn release_reminder_claim_deletes_only_that_recipients_row() -> Result<(), Error> {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_exec_results(vec![MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection();

        release_reminder_claim(&db, Id::new_v4(), Id::new_v4(), Id::new_v4()).await?;

        // Debug-escapes the quotes; drop them so the assertions read like the SQL.
        let sql = format!("{:?}", db.into_transaction_log()[0]).replace('\\', "");

        assert!(
            sql.contains("DELETE FROM \"refactor_platform\".\"coaching_session_reminders\""),
            "the claim is released by deleting its row, got: {sql}"
        );
        assert!(
            sql.contains("\"coaching_session_id\" = $1") && sql.contains("\"user_id\" = $2"),
            "the delete must be scoped to the pair, not the whole session, got: {sql}"
        );
        assert!(
            sql.contains("\"claim_id\" = $3"),
            "a failing send must not delete a claim another replica has since made, \
             got: {sql}"
        );

        Ok(())
    }

    /// The window is half-open on the near side: a session that has already started is
    /// past reminding, and the far edge is exactly `now + lead`.
    #[tokio::test]
    async fn claim_due_reminders_bounds_the_window_by_now_and_lead() -> Result<(), Error> {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<Model>::new()])
            .into_connection();

        let now = chrono::NaiveDate::from_ymd_opt(2026, 6, 1)
            .unwrap()
            .and_hms_opt(9, 0, 0)
            .unwrap();

        claim_due_reminders(&db, now, chrono::Duration::hours(24), 50).await?;

        // The bound values are only visible through the statement's Debug output.
        let logged = format!("{:?}", db.into_transaction_log()[0]);

        assert!(
            logged.contains("2026-06-01T09:00:00"),
            "lower bound must be `now`, got: {logged}"
        );
        assert!(
            logged.contains("2026-06-02T09:00:00"),
            "upper bound must be `now + lead`, got: {logged}"
        );
        assert!(
            logged.contains("BigInt(Some(50))"),
            "batch size must reach the LIMIT, got: {logged}"
        );

        Ok(())
    }

    #[tokio::test]
    async fn bulk_create_recurring_inserts_all_rows_with_lazy_fields_null() -> Result<(), Error> {
        let relationship_id = Id::new_v4();
        let series_id = Id::new_v4();
        let now = chrono::Utc::now();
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
        let session1 = Model {
            id: Id::new_v4(),
            coaching_relationship_id: relationship_id,
            coaching_session_series_id: Some(series_id),
            ical_sequence: 0,
            ical_recurrence_id: None,
            date: dates[0],
            collab_document_name: None,
            duration_minutes: crate::duration::Duration::default_minutes(),
            title: None,
            meeting_url: None,
            provider: None,
            created_at: now.into(),
            updated_at: now.into(),
            hydrated_at: None,
            scheduled_by_user_id: Id::nil(),
            meeting_url_created_by_user_id: None,
        };
        let session2 = Model {
            id: Id::new_v4(),
            date: dates[1],
            ..session1.clone()
        };

        // One round-trip: a single INSERT ... VALUES (...), (...) RETURNING * .
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![session1.clone(), session2.clone()]])
            .into_connection();

        let inserted = bulk_create_recurring(
            &db,
            relationship_id,
            Id::new_v4(),
            Id::new_v4(),
            series_id,
            dates,
            Some(Duration::default()),
        )
        .await?;
        assert_eq!(inserted.len(), 2);
        assert!(inserted.iter().all(|s| s.provider.is_none()));
        assert!(inserted.iter().all(|s| s.collab_document_name.is_none()));
        assert!(inserted.iter().all(|s| s.meeting_url.is_none()));
        assert!(inserted.iter().all(|s| s.hydrated_at.is_none()));
        assert!(inserted
            .iter()
            .all(|s| s.coaching_session_series_id == Some(series_id)));
        Ok(())
    }

    /// Each materialized occurrence must bind its own start as `ical_recurrence_id`, the
    /// stable address of that occurrence. Asserting on the returned models would prove
    /// nothing: MockDatabase echoes whatever rows the test appended.
    #[tokio::test]
    async fn bulk_create_recurring_binds_each_occurrence_date_as_recurrence_id() -> Result<(), Error>
    {
        let relationship_id = Id::new_v4();
        let series_id = Id::new_v4();
        let now = chrono::Utc::now();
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
        let session1 = Model {
            id: Id::new_v4(),
            coaching_relationship_id: relationship_id,
            coaching_session_series_id: Some(series_id),
            ical_sequence: 0,
            ical_recurrence_id: Some(dates[0]),
            date: dates[0],
            collab_document_name: None,
            duration_minutes: crate::duration::Duration::default_minutes(),
            title: None,
            meeting_url: None,
            provider: None,
            created_at: now.into(),
            updated_at: now.into(),
            hydrated_at: None,
            scheduled_by_user_id: Id::nil(),
            meeting_url_created_by_user_id: None,
        };
        let session2 = Model {
            id: Id::new_v4(),
            date: dates[1],
            ical_recurrence_id: Some(dates[1]),
            ..session1.clone()
        };

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![session1, session2]])
            .into_connection();

        bulk_create_recurring(
            &db,
            relationship_id,
            Id::new_v4(),
            Id::new_v4(),
            series_id,
            dates.clone(),
            Some(Duration::default()),
        )
        .await?;

        let log = db.into_transaction_log();
        let insert = log
            .iter()
            .flat_map(|txn| txn.statements())
            .find(|stmt| {
                stmt.sql
                    .contains("INSERT INTO \"refactor_platform\".\"coaching_sessions\"")
            })
            .expect("expected one INSERT into coaching_sessions");
        assert!(
            insert.sql.contains(r#""ical_recurrence_id""#),
            "INSERT does not name ical_recurrence_id: {}",
            insert.sql
        );

        let values = insert
            .values
            .as_ref()
            .expect("INSERT binds values")
            .0
            .clone();
        // Two rows, same column set, bound in entity declaration order.
        let per_row = values.len() / 2;
        for (row, date) in dates.iter().enumerate() {
            let row_values = &values[row * per_row..(row + 1) * per_row];
            assert!(
                row_values.contains(&Value::from(*date)),
                "row {row} does not bind its own occurrence date: {row_values:?}"
            );
            assert_eq!(
                row_values
                    .iter()
                    .filter(|v| **v == Value::from(*date))
                    .count(),
                2,
                "row {row} must bind its date twice (date + ical_recurrence_id): {row_values:?}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn bulk_create_recurring_returns_empty_for_no_dates() -> Result<(), Error> {
        // No mock query expected — the function short-circuits before touching the DB.
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let result = bulk_create_recurring(
            &db,
            Id::new_v4(),
            Id::new_v4(),
            Id::new_v4(),
            Id::new_v4(),
            vec![],
            None,
        )
        .await?;
        assert!(result.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn mark_hydrated_writes_lazy_fields_and_stamps_hydrated_at() -> Result<(), Error> {
        let now = chrono::Utc::now();
        let target = Model {
            id: Id::new_v4(),
            coaching_relationship_id: Id::new_v4(),
            coaching_session_series_id: None,
            ical_sequence: 0,
            ical_recurrence_id: None,
            date: chrono::NaiveDate::from_ymd_opt(2026, 6, 1)
                .unwrap()
                .and_hms_opt(10, 0, 0)
                .unwrap(),
            collab_document_name: Some("doc-name".to_string()),
            duration_minutes: crate::duration::Duration::default_minutes(),
            title: None,
            meeting_url: Some("https://meet.example/x".to_string()),
            provider: Some(Provider::Zoom),
            created_at: now.into(),
            updated_at: now.into(),
            hydrated_at: None,
            scheduled_by_user_id: Id::nil(),
            meeting_url_created_by_user_id: None,
        };
        // Whatever the DB returns from UPDATE ... RETURNING.
        let after = Model {
            hydrated_at: Some(now.into()),
            ..target.clone()
        };

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![after.clone()]])
            .into_connection();

        let result = mark_hydrated(&db, &target).await?;
        assert_eq!(result.id, target.id);
        assert_eq!(result.collab_document_name, target.collab_document_name);
        assert_eq!(result.meeting_url, target.meeting_url);
        assert_eq!(result.provider, target.provider);
        assert!(result.hydrated_at.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn test_increment_ical_sequence() -> Result<(), Error> {
        let now = chrono::Utc::now();
        let existing = Model {
            id: Id::new_v4(),
            coaching_relationship_id: Id::new_v4(),
            coaching_session_series_id: None,
            ical_sequence: 4,
            ical_recurrence_id: None,
            collab_document_name: None,
            date: chrono::NaiveDate::from_ymd_opt(2026, 6, 1)
                .unwrap()
                .and_hms_opt(10, 0, 0)
                .unwrap(),
            duration_minutes: crate::duration::Duration::default_minutes(),
            title: None,
            meeting_url: None,
            provider: None,
            created_at: now.into(),
            updated_at: now.into(),
            hydrated_at: None,
            scheduled_by_user_id: Id::nil(),
            meeting_url_created_by_user_id: None,
        };
        // The DB returns the post-update row with SEQUENCE bumped 4 -> 5.
        let bumped = Model {
            ical_sequence: 5,
            ..existing.clone()
        };

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![bumped.clone()]]) // UPDATE ... RETURNING
            .into_connection();

        let result = increment_ical_sequence(&db, existing.id).await?;
        assert_eq!(result.ical_sequence, 5);

        // The bump must be self-referential in SQL. A read-then-write lets two concurrent
        // edits both land on the same next SEQUENCE, and a calendar client drops the
        // second invite as a duplicate of the first.
        let statements: Vec<String> = db
            .into_transaction_log()
            .iter()
            .flat_map(|txn| txn.statements())
            .map(|stmt| stmt.sql.clone())
            .collect();
        assert_eq!(
            statements.len(),
            1,
            "expected a single statement, no prior read: {statements:?}"
        );
        assert!(
            statements[0].contains(r#""ical_sequence" = "ical_sequence" + "#),
            "SEQUENCE must be incremented in SQL: {}",
            statements[0]
        );
        Ok(())
    }

    #[tokio::test]
    async fn raise_series_ical_sequence_uses_greatest() -> Result<(), Error> {
        let series_id = Id::new_v4();
        let floor = 7;
        let raised = Model {
            ical_sequence: floor,
            ..series_session(Some(series_id), naive("2026-06-01 10:00:00"))
        };

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![raised.clone()]])
            .into_connection();

        let result = raise_series_ical_sequence(&db, series_id, floor).await?;
        assert_eq!(result, vec![raised]);

        let statements: Vec<Statement> = db
            .into_transaction_log()
            .iter()
            .flat_map(|txn| txn.statements())
            .cloned()
            .collect();
        assert_eq!(statements.len(), 1, "{statements:?}");
        let sql = &statements[0].sql;
        assert!(sql.starts_with("UPDATE"), "{sql}");
        assert!(sql.contains(r#""coaching_sessions""#), "{sql}");
        assert!(sql.contains("GREATEST"), "{sql}");
        assert!(sql.contains(r#""coaching_session_series_id" = "#), "{sql}");
        let values = &statements[0].values.as_ref().expect("bound values").0;
        assert!(values.contains(&Value::from(floor)), "{values:?}");
        assert!(values.contains(&Value::from(series_id)), "{values:?}");
        Ok(())
    }

    #[tokio::test]
    async fn find_by_id_returns_a_single_record() -> Result<(), Error> {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();

        let coaching_session_id = Id::new_v4();
        let _ = find_by_id(&db, coaching_session_id).await;

        assert_eq!(
            db.into_transaction_log(),
            [Transaction::from_sql_and_values(
                DatabaseBackend::Postgres,
                r#"SELECT "coaching_sessions"."id", "coaching_sessions"."coaching_relationship_id", "coaching_sessions"."coaching_session_series_id", "coaching_sessions"."ical_sequence", "coaching_sessions"."ical_recurrence_id", "coaching_sessions"."collab_document_name", "coaching_sessions"."date", "coaching_sessions"."duration_minutes", "coaching_sessions"."title", "coaching_sessions"."meeting_url", CAST("coaching_sessions"."provider" AS "text"), "coaching_sessions"."created_at", "coaching_sessions"."updated_at", "coaching_sessions"."hydrated_at", "coaching_sessions"."scheduled_by_user_id", "coaching_sessions"."meeting_url_created_by_user_id" FROM "refactor_platform"."coaching_sessions" WHERE "coaching_sessions"."id" = $1 LIMIT $2"#,
                [
                    coaching_session_id.into(),
                    sea_orm::Value::BigUnsigned(Some(1))
                ]
            )]
        );

        Ok(())
    }

    #[tokio::test]
    async fn find_prior_session_filters_relationship_and_date_orders_desc_limit_one(
    ) -> Result<(), Error> {
        let relationship_id = Id::new_v4();
        let before = chrono::NaiveDate::from_ymd_opt(2026, 6, 1)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap();

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results::<Model, Vec<Model>, _>(vec![vec![]])
            .into_connection();

        let result = find_prior_session(&db, relationship_id, before).await?;
        assert!(result.is_none(), "empty result yields None");

        assert_eq!(
            db.into_transaction_log(),
            [Transaction::from_sql_and_values(
                DatabaseBackend::Postgres,
                r#"SELECT "coaching_sessions"."id", "coaching_sessions"."coaching_relationship_id", "coaching_sessions"."coaching_session_series_id", "coaching_sessions"."ical_sequence", "coaching_sessions"."ical_recurrence_id", "coaching_sessions"."collab_document_name", "coaching_sessions"."date", "coaching_sessions"."duration_minutes", "coaching_sessions"."title", "coaching_sessions"."meeting_url", CAST("coaching_sessions"."provider" AS "text"), "coaching_sessions"."created_at", "coaching_sessions"."updated_at", "coaching_sessions"."hydrated_at", "coaching_sessions"."scheduled_by_user_id", "coaching_sessions"."meeting_url_created_by_user_id" FROM "refactor_platform"."coaching_sessions" WHERE "coaching_sessions"."coaching_relationship_id" = $1 AND "coaching_sessions"."date" < $2 ORDER BY "coaching_sessions"."date" DESC, "coaching_sessions"."id" DESC LIMIT $3"#,
                [
                    relationship_id.into(),
                    before.into(),
                    sea_orm::Value::BigUnsigned(Some(1))
                ]
            )]
        );

        Ok(())
    }

    #[tokio::test]
    async fn find_next_session_filters_relationship_and_date_orders_asc_limit_one(
    ) -> Result<(), Error> {
        let relationship_id = Id::new_v4();
        let after = chrono::NaiveDate::from_ymd_opt(2026, 6, 1)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap();

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results::<Model, Vec<Model>, _>(vec![vec![]])
            .into_connection();

        let result = find_next_session(&db, relationship_id, after).await?;
        assert!(result.is_none(), "empty result yields None");

        assert_eq!(
            db.into_transaction_log(),
            [Transaction::from_sql_and_values(
                DatabaseBackend::Postgres,
                r#"SELECT "coaching_sessions"."id", "coaching_sessions"."coaching_relationship_id", "coaching_sessions"."coaching_session_series_id", "coaching_sessions"."ical_sequence", "coaching_sessions"."ical_recurrence_id", "coaching_sessions"."collab_document_name", "coaching_sessions"."date", "coaching_sessions"."duration_minutes", "coaching_sessions"."title", "coaching_sessions"."meeting_url", CAST("coaching_sessions"."provider" AS "text"), "coaching_sessions"."created_at", "coaching_sessions"."updated_at", "coaching_sessions"."hydrated_at", "coaching_sessions"."scheduled_by_user_id", "coaching_sessions"."meeting_url_created_by_user_id" FROM "refactor_platform"."coaching_sessions" WHERE "coaching_sessions"."coaching_relationship_id" = $1 AND "coaching_sessions"."date" > $2 ORDER BY "coaching_sessions"."date" ASC, "coaching_sessions"."id" ASC LIMIT $3"#,
                [
                    relationship_id.into(),
                    after.into(),
                    sea_orm::Value::BigUnsigned(Some(1))
                ]
            )]
        );

        Ok(())
    }

    #[tokio::test]
    async fn find_by_id_with_coaching_relationship_returns_a_single_record() -> Result<(), Error> {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();

        let coaching_session_id = Id::new_v4();
        let _ = find_by_id_with_coaching_relationship(&db, coaching_session_id).await;

        assert_eq!(
            db.into_transaction_log(),
            [Transaction::from_sql_and_values(
                DatabaseBackend::Postgres,
                r#"SELECT "coaching_sessions"."id" AS "A_id", "coaching_sessions"."coaching_relationship_id" AS "A_coaching_relationship_id", "coaching_sessions"."coaching_session_series_id" AS "A_coaching_session_series_id", "coaching_sessions"."ical_sequence" AS "A_ical_sequence", "coaching_sessions"."ical_recurrence_id" AS "A_ical_recurrence_id", "coaching_sessions"."collab_document_name" AS "A_collab_document_name", "coaching_sessions"."date" AS "A_date", "coaching_sessions"."duration_minutes" AS "A_duration_minutes", "coaching_sessions"."title" AS "A_title", "coaching_sessions"."meeting_url" AS "A_meeting_url", CAST("coaching_sessions"."provider" AS "text") AS "A_provider", "coaching_sessions"."created_at" AS "A_created_at", "coaching_sessions"."updated_at" AS "A_updated_at", "coaching_sessions"."hydrated_at" AS "A_hydrated_at", "coaching_sessions"."scheduled_by_user_id" AS "A_scheduled_by_user_id", "coaching_sessions"."meeting_url_created_by_user_id" AS "A_meeting_url_created_by_user_id", "coaching_relationships"."id" AS "B_id", "coaching_relationships"."organization_id" AS "B_organization_id", "coaching_relationships"."coach_id" AS "B_coach_id", "coaching_relationships"."coachee_id" AS "B_coachee_id", CAST("coaching_relationships"."kind" AS "text") AS "B_kind", "coaching_relationships"."slug" AS "B_slug", "coaching_relationships"."created_at" AS "B_created_at", "coaching_relationships"."updated_at" AS "B_updated_at" FROM "refactor_platform"."coaching_sessions" LEFT JOIN "refactor_platform"."coaching_relationships" ON "coaching_sessions"."coaching_relationship_id" = "coaching_relationships"."id" WHERE "coaching_sessions"."id" = $1 LIMIT $2"#,
                [
                    coaching_session_id.into(),
                    sea_orm::Value::BigUnsigned(Some(1))
                ]
            )]
        );

        Ok(())
    }

    #[tokio::test]
    async fn find_by_user_returns_sessions_where_user_is_coach_or_coachee() -> Result<(), Error> {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();

        let user_id = Id::new_v4();
        let organization_id = Id::new_v4();
        let _ = find_by_user(&db, &member(user_id, organization_id)).await;

        assert_eq!(
            db.into_transaction_log(),
            [Transaction::from_sql_and_values(
                DatabaseBackend::Postgres,
                r#"SELECT "coaching_sessions"."id", "coaching_sessions"."coaching_relationship_id", "coaching_sessions"."coaching_session_series_id", "coaching_sessions"."ical_sequence", "coaching_sessions"."ical_recurrence_id", "coaching_sessions"."collab_document_name", "coaching_sessions"."date", "coaching_sessions"."duration_minutes", "coaching_sessions"."title", "coaching_sessions"."meeting_url", CAST("coaching_sessions"."provider" AS "text"), "coaching_sessions"."created_at", "coaching_sessions"."updated_at", "coaching_sessions"."hydrated_at", "coaching_sessions"."scheduled_by_user_id", "coaching_sessions"."meeting_url_created_by_user_id" FROM "refactor_platform"."coaching_sessions" INNER JOIN "refactor_platform"."coaching_relationships" ON "coaching_sessions"."coaching_relationship_id" = "coaching_relationships"."id" WHERE ("coaching_relationships"."coach_id" = $1 OR "coaching_relationships"."coachee_id" = $2) AND "coaching_relationships"."organization_id" IN ($3)"#,
                [user_id.into(), user_id.into(), organization_id.into()]
            )]
        );

        Ok(())
    }

    // Locks down the SeaORM-emitted SQL for the monthly count aggregation.
    // Catches refactoring drift on bind positions, the half-open range
    // conversion (`to_date.succ_opt()`), and the conditional Option branch.
    //
    // Note: this asserts the emitted SQL string, not Postgres-acceptance of
    // it. MockDatabase captures bytes but does not execute. A regression
    // that re-introduces multiple `cust_with_values` clones (each generating
    // a fresh `$N` placeholder) would still produce a SQL string that
    // textually differs from the expected one here -- which trips this
    // assertion -- but the underlying class of bug (Postgres rejecting
    // text-mismatched GROUP BY expressions, SQLSTATE 42803) is only
    // catchable end-to-end against a real database.
    #[tokio::test]
    async fn find_counts_by_month_for_user_emits_expected_sql_without_relationship_filter(
    ) -> Result<(), Error> {
        let user_id = Id::new_v4();
        let from_date = chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let to_date = chrono::NaiveDate::from_ymd_opt(2026, 3, 31).unwrap();
        let to_exclusive = chrono::NaiveDate::from_ymd_opt(2026, 4, 1).unwrap();

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results::<Model, Vec<Model>, _>(vec![vec![]])
            .into_connection();

        let _ = find_counts_by_month_for_user(
            &db,
            &viewer(user_id),
            from_date,
            to_date,
            "America/Los_Angeles",
            None,
            None,
        )
        .await?;

        assert_eq!(
            db.into_transaction_log(),
            [Transaction::from_sql_and_values(
                DatabaseBackend::Postgres,
                r#"SELECT to_char(date_trunc('month', "coaching_sessions"."date" AT TIME ZONE $1::text), 'YYYY-MM') AS "month", COUNT(*)::bigint AS "count" FROM "refactor_platform"."coaching_sessions" INNER JOIN "refactor_platform"."coaching_relationships" ON "coaching_sessions"."coaching_relationship_id" = "coaching_relationships"."id" WHERE "coaching_sessions"."date" >= $2 AND "coaching_sessions"."date" < $3 AND ("coaching_relationships"."coach_id" = $4 OR "coaching_relationships"."coachee_id" = $5) GROUP BY "month" ORDER BY "month" ASC"#,
                [
                    "America/Los_Angeles".into(),
                    from_date.into(),
                    to_exclusive.into(),
                    user_id.into(),
                    user_id.into(),
                ]
            )]
        );

        Ok(())
    }

    #[tokio::test]
    async fn find_counts_by_month_for_user_emits_expected_sql_with_relationship_filter(
    ) -> Result<(), Error> {
        let user_id = Id::new_v4();
        let rel_id = Id::new_v4();
        let from_date = chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let to_date = chrono::NaiveDate::from_ymd_opt(2026, 3, 31).unwrap();
        let to_exclusive = chrono::NaiveDate::from_ymd_opt(2026, 4, 1).unwrap();

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results::<Model, Vec<Model>, _>(vec![vec![]])
            .into_connection();

        let _ = find_counts_by_month_for_user(
            &db,
            &viewer(user_id),
            from_date,
            to_date,
            "Europe/Berlin",
            Some(rel_id),
            None,
        )
        .await?;

        assert_eq!(
            db.into_transaction_log(),
            [Transaction::from_sql_and_values(
                DatabaseBackend::Postgres,
                r#"SELECT to_char(date_trunc('month', "coaching_sessions"."date" AT TIME ZONE $1::text), 'YYYY-MM') AS "month", COUNT(*)::bigint AS "count" FROM "refactor_platform"."coaching_sessions" INNER JOIN "refactor_platform"."coaching_relationships" ON "coaching_sessions"."coaching_relationship_id" = "coaching_relationships"."id" WHERE "coaching_sessions"."date" >= $2 AND "coaching_sessions"."date" < $3 AND ("coaching_relationships"."coach_id" = $4 OR "coaching_relationships"."coachee_id" = $5) AND "coaching_sessions"."coaching_relationship_id" = $6 GROUP BY "month" ORDER BY "month" ASC"#,
                [
                    "Europe/Berlin".into(),
                    from_date.into(),
                    to_exclusive.into(),
                    user_id.into(),
                    user_id.into(),
                    rel_id.into(),
                ]
            )]
        );

        Ok(())
    }

    /// A relationship row with its membership columns, as the include's load reads it back.
    fn relationship_row(
        id: Id,
        coachee_is_member: bool,
    ) -> std::collections::BTreeMap<String, Value> {
        let now: DateTimeWithTimeZone = chrono::Utc::now().into();
        std::collections::BTreeMap::from([
            ("id".to_string(), id.into()),
            ("organization_id".to_string(), Id::new_v4().into()),
            ("coach_id".to_string(), Id::new_v4().into()),
            ("coachee_id".to_string(), Id::new_v4().into()),
            ("kind".to_string(), "coaching".into()),
            ("slug".to_string(), "slug".into()),
            ("created_at".to_string(), now.into()),
            ("updated_at".to_string(), now.into()),
            ("coach_is_member".to_string(), true.into()),
            ("coachee_is_member".to_string(), coachee_is_member.into()),
        ])
    }

    /// `db` with no display-title sources (topics, goals) and no move requests queued, the
    /// reads that close every list enrichment.
    fn with_no_enrichment(db: MockDatabase) -> MockDatabase {
        db.append_query_results(vec![Vec::<coaching_session_topics::Model>::new()])
            .append_query_results(vec![Vec::<goals::Model>::new()])
            .append_query_results(vec![Vec::<coaching_session_move_requests::Model>::new()])
    }

    /// The list read loads move requests in one statement however many sessions it lists, and
    /// puts each on its own session.
    #[tokio::test]
    async fn move_requests_load_in_one_statement_for_any_number_of_sessions() -> Result<(), Error> {
        let now = chrono::Utc::now();
        let viewer_id = Id::new_v4();
        let session = || series_session(None, (now + chrono::TimeDelta::days(3)).naive_utc());

        for count in [1, 3] {
            let sessions: Vec<Model> = std::iter::repeat_with(session).take(count).collect();
            let pending = coaching_session_move_requests::Model {
                id: Id::new_v4(),
                coaching_session_id: sessions[0].id,
                requester_id: viewer_id,
                requested_start: sessions[0].date + chrono::TimeDelta::hours(2),
                session_start_at_request: sessions[0].date,
                note: None,
                status: coaching_session_move_requests::Status::Pending,
                answered_by_user_id: None,
                answered_at: None,
                answer_note: None,
                requester_seen_at: None,
                coach_notified_at: None,
                created_at: now.into(),
                updated_at: now.into(),
            };
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![sessions.clone()])
                .append_query_results::<coaching_session_views::Model, Vec<_>, _>(vec![vec![]])
                .append_query_results(vec![Vec::<coaching_session_topics::Model>::new()])
                .append_query_results(vec![Vec::<goals::Model>::new()])
                .append_query_results(vec![vec![pending.clone()]])
                .into_connection();

            let results = find_by_user_with_includes(
                &db,
                &viewer(viewer_id),
                SessionQueryOptions::default(),
                IncludeOptions::default(),
            )
            .await?;

            let shown: Vec<Option<Id>> = results
                .iter()
                .map(|result| result.move_request.as_ref().map(|request| request.id))
                .collect();
            let expected: Vec<Option<Id>> = std::iter::once(Some(pending.id))
                .chain(std::iter::repeat_n(None, count - 1))
                .collect();
            assert_eq!(shown, expected, "{count} sessions");
            let reads = db
                .into_transaction_log()
                .iter()
                .flat_map(|txn| txn.statements().to_vec())
                .filter(|statement| {
                    statement
                        .sql
                        .contains(r#"FROM "refactor_platform"."coaching_session_move_requests""#)
                })
                .count();
            assert_eq!(reads, 1, "{count} sessions");
        }

        Ok(())
    }

    #[tokio::test]
    async fn m5_05_included_relationships_carry_membership_in_one_statement() -> Result<(), Error> {
        let now = chrono::Utc::now();
        let (kept, removed) = (Id::new_v4(), Id::new_v4());
        let session = |relationship_id: Id| Model {
            id: Id::new_v4(),
            coaching_relationship_id: relationship_id,
            coaching_session_series_id: None,
            ical_sequence: 0,
            ical_recurrence_id: None,
            date: now.naive_utc(),
            collab_document_name: None,
            duration_minutes: crate::duration::Duration::default_minutes(),
            title: None,
            meeting_url: None,
            provider: None,
            created_at: now.into(),
            updated_at: now.into(),
            hydrated_at: Some(now.into()),
            scheduled_by_user_id: Id::nil(),
            meeting_url_created_by_user_id: None,
        };
        let sessions = vec![session(kept), session(removed), session(kept)];

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![sessions.clone()])
            .append_query_results::<entity::coaching_session_views::Model, Vec<_>, _>(vec![vec![]])
            .append_query_results([vec![
                relationship_row(kept, true),
                relationship_row(removed, false),
            ]])
            .append_query_results(vec![Vec::<users::Model>::new()])
            .append_query_results(vec![Vec::<users::Model>::new()])
            .append_query_results(vec![Vec::<coaching_session_topics::Model>::new()])
            .append_query_results(vec![Vec::<goals::Model>::new()])
            .into_connection();

        let results = find_by_user_with_includes(
            &db,
            &viewer(Id::new_v4()),
            SessionQueryOptions::default(),
            IncludeOptions {
                relationship: true,
                ..IncludeOptions::none()
            },
        )
        .await?;

        let coachee_is_member: Vec<Option<bool>> = results
            .iter()
            .map(|r| {
                r.relationship
                    .as_ref()
                    .map(|r| r.membership.coachee_is_member)
            })
            .collect();
        assert_eq!(coachee_is_member, [Some(true), Some(false), Some(true)]);
        let log = db.into_transaction_log();
        let statements: Vec<&str> = log
            .iter()
            .flat_map(Transaction::statements)
            .map(|statement| statement.sql.as_str())
            .collect();
        let relationship_loads: Vec<&&str> = statements
            .iter()
            .filter(|sql| sql.contains(r#"FROM "refactor_platform"."coaching_relationships""#))
            .collect();
        let [relationship_load] = relationship_loads.as_slice() else {
            panic!("expected one relationship load: {statements:?}");
        };
        assert!(
            relationship_load.contains(r#"EXISTS(SELECT 1 FROM "refactor_platform"."user_roles""#),
            "{relationship_load}"
        );
        assert_eq!(
            statements
                .iter()
                .filter(|sql| sql.contains("user_roles"))
                .count(),
            1,
            "no separate membership statement: {statements:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn find_by_user_with_includes_no_includes_returns_basic_sessions() -> Result<(), Error> {
        let now = chrono::Utc::now();
        let user_id = Id::new_v4();
        let session_id = Id::new_v4();
        let relationship_id = Id::new_v4();

        let session = Model {
            id: session_id,
            coaching_relationship_id: relationship_id,
            coaching_session_series_id: None,
            ical_sequence: 0,
            ical_recurrence_id: None,
            date: chrono::Local::now().naive_utc(),
            collab_document_name: None,
            duration_minutes: crate::duration::Duration::default_minutes(),
            title: None,
            meeting_url: None,
            provider: None,
            created_at: now.into(),
            updated_at: now.into(),
            hydrated_at: Some(now.into()),
            scheduled_by_user_id: Id::nil(),
            meeting_url_created_by_user_id: None,
        };

        let db = with_no_enrichment(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![session.clone()]])
                .append_query_results::<entity::coaching_session_views::Model, Vec<_>, _>(vec![
                    vec![],
                ]),
        )
        .into_connection();

        let results = find_by_user_with_includes(
            &db,
            &viewer(user_id),
            SessionQueryOptions::default(),
            IncludeOptions::default(),
        )
        .await?;

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].session.id, session_id);
        assert!(results[0].relationship.is_none());
        assert!(results[0].organization.is_none());
        assert!(results[0].goals.is_none());
        assert!(results[0].agreement.is_none());
        assert!(results[0].viewer_last_viewed_at.is_none());

        Ok(())
    }

    // Guards the early-return (no-includes) path: the view marker must populate
    // even when no related data is requested, and stay None when no row exists.
    #[tokio::test]
    async fn find_by_user_populates_viewer_last_viewed_at() -> Result<(), Error> {
        let now = chrono::Utc::now();
        let user_id = Id::new_v4();
        let session_id = Id::new_v4();
        let viewed_at: DateTimeWithTimeZone =
            chrono::DateTime::parse_from_rfc3339("2026-06-01T12:00:00Z").unwrap();

        let session = Model {
            id: session_id,
            coaching_relationship_id: Id::new_v4(),
            coaching_session_series_id: None,
            ical_sequence: 0,
            ical_recurrence_id: None,
            date: chrono::Local::now().naive_utc(),
            collab_document_name: None,
            duration_minutes: crate::duration::Duration::default_minutes(),
            title: None,
            meeting_url: None,
            provider: None,
            created_at: now.into(),
            updated_at: now.into(),
            hydrated_at: Some(now.into()),
            scheduled_by_user_id: Id::nil(),
            meeting_url_created_by_user_id: None,
        };

        let view = coaching_session_views::Model {
            id: Id::new_v4(),
            user_id,
            coaching_session_id: session_id,
            last_viewed_at: viewed_at,
            created_at: now.into(),
            updated_at: now.into(),
        };

        // Populated case: a marker row maps to the session.
        let db = with_no_enrichment(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![session.clone()]])
                .append_query_results(vec![vec![view.clone()]]),
        )
        .into_connection();

        let results = find_by_user_with_includes(
            &db,
            &viewer(user_id),
            SessionQueryOptions::default(),
            IncludeOptions::default(),
        )
        .await?;

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].viewer_last_viewed_at, Some(viewed_at));

        // Empty case: no marker row leaves the field None.
        let db_empty = with_no_enrichment(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![session.clone()]])
                .append_query_results::<coaching_session_views::Model, Vec<_>, _>(vec![vec![]]),
        )
        .into_connection();

        let results_empty = find_by_user_with_includes(
            &db_empty,
            &viewer(user_id),
            SessionQueryOptions::default(),
            IncludeOptions::default(),
        )
        .await?;

        assert_eq!(results_empty.len(), 1);
        assert!(results_empty[0].viewer_last_viewed_at.is_none());

        Ok(())
    }

    // Guards that display_title is composed end-to-end and lands on the
    // EnrichedSession (the title tier wins; topics/goals empty). Precedence
    // itself is covered by the compose_display_title unit tests.
    #[tokio::test]
    async fn find_by_user_populates_display_title_from_title() -> Result<(), Error> {
        let now = chrono::Utc::now();
        let user_id = Id::new_v4();

        let session = Model {
            id: Id::new_v4(),
            coaching_relationship_id: Id::new_v4(),
            coaching_session_series_id: None,
            ical_sequence: 0,
            ical_recurrence_id: None,
            date: chrono::Local::now().naive_utc(),
            collab_document_name: None,
            duration_minutes: crate::duration::Duration::default_minutes(),
            title: Some("Quarterly Review".to_string()),
            meeting_url: None,
            provider: None,
            created_at: now.into(),
            updated_at: now.into(),
            hydrated_at: Some(now.into()),
            scheduled_by_user_id: Id::nil(),
            meeting_url_created_by_user_id: None,
        };

        let db = with_no_enrichment(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![session.clone()]])
                .append_query_results::<coaching_session_views::Model, Vec<_>, _>(vec![vec![]]),
        )
        .into_connection();

        let results = find_by_user_with_includes(
            &db,
            &viewer(user_id),
            SessionQueryOptions::default(),
            IncludeOptions::default(),
        )
        .await?;

        assert_eq!(results.len(), 1);
        assert_eq!(
            results[0].display_title.as_deref(),
            Some("Quarterly Review")
        );

        Ok(())
    }

    #[tokio::test]
    async fn find_by_user_with_includes_with_date_filters() -> Result<(), Error> {
        let now = chrono::Utc::now();
        let user_id = Id::new_v4();
        let from_date = chrono::NaiveDate::from_ymd_opt(2025, 10, 26).unwrap();
        let to_date = chrono::NaiveDate::from_ymd_opt(2025, 10, 27).unwrap();

        // Create a session within the date range
        let session = Model {
            id: Id::new_v4(),
            coaching_relationship_id: Id::new_v4(),
            coaching_session_series_id: None,
            ical_sequence: 0,
            ical_recurrence_id: None,
            date: from_date.into(),
            collab_document_name: None,
            duration_minutes: crate::duration::Duration::default_minutes(),
            title: None,
            meeting_url: None,
            provider: None,
            created_at: now.into(),
            updated_at: now.into(),
            hydrated_at: Some(now.into()),
            scheduled_by_user_id: Id::nil(),
            meeting_url_created_by_user_id: None,
        };

        let db = with_no_enrichment(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![session.clone()]])
                .append_query_results::<entity::coaching_session_views::Model, Vec<_>, _>(vec![
                    vec![],
                ]),
        )
        .into_connection();

        let results = find_by_user_with_includes(
            &db,
            &viewer(user_id),
            SessionQueryOptions {
                from_date: Some(from_date),
                to_date: Some(to_date),
                ..Default::default()
            },
            IncludeOptions::default(),
        )
        .await?;

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].session.id, session.id);
        assert_eq!(results[0].session.date, from_date.into());
        assert!(results[0].viewer_last_viewed_at.is_none());

        Ok(())
    }

    // Locks down the SQL emitted when `tz` is supplied: both date bounds are
    // shifted via `AT TIME ZONE`, matching the expression form used by
    // `find_counts_by_month_for_user`. Catches drift in bind positions, the
    // `to_date.succ_opt()` half-open conversion, and the tz-bind ordering.
    #[tokio::test]
    async fn find_by_user_with_includes_with_tz_emits_shifted_boundaries() -> Result<(), Error> {
        let user_id = Id::new_v4();
        let from_date = chrono::NaiveDate::from_ymd_opt(2026, 5, 24).unwrap();
        let to_date = chrono::NaiveDate::from_ymd_opt(2026, 5, 24).unwrap();
        let to_exclusive = chrono::NaiveDate::from_ymd_opt(2026, 5, 25).unwrap();

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results::<Model, Vec<Model>, _>(vec![vec![]])
            .into_connection();

        let _ = find_by_user_with_includes(
            &db,
            &viewer(user_id),
            SessionQueryOptions {
                from_date: Some(from_date),
                to_date: Some(to_date),
                tz: Some("America/Los_Angeles".to_string()),
                ..Default::default()
            },
            IncludeOptions::default(),
        )
        .await?;

        assert_eq!(
            db.into_transaction_log(),
            [Transaction::from_sql_and_values(
                DatabaseBackend::Postgres,
                r#"SELECT "coaching_sessions"."id", "coaching_sessions"."coaching_relationship_id", "coaching_sessions"."coaching_session_series_id", "coaching_sessions"."ical_sequence", "coaching_sessions"."ical_recurrence_id", "coaching_sessions"."collab_document_name", "coaching_sessions"."date", "coaching_sessions"."duration_minutes", "coaching_sessions"."title", "coaching_sessions"."meeting_url", CAST("coaching_sessions"."provider" AS "text"), "coaching_sessions"."created_at", "coaching_sessions"."updated_at", "coaching_sessions"."hydrated_at", "coaching_sessions"."scheduled_by_user_id", "coaching_sessions"."meeting_url_created_by_user_id" FROM "refactor_platform"."coaching_sessions" INNER JOIN "refactor_platform"."coaching_relationships" ON "coaching_sessions"."coaching_relationship_id" = "coaching_relationships"."id" WHERE ("coaching_relationships"."coach_id" = $1 OR "coaching_relationships"."coachee_id" = $2) AND ("coaching_sessions"."date" >= ($3::timestamp AT TIME ZONE $4::text) AT TIME ZONE 'UTC') AND ("coaching_sessions"."date" < ($5::timestamp AT TIME ZONE $6::text) AT TIME ZONE 'UTC')"#,
                [
                    user_id.into(),
                    user_id.into(),
                    from_date.into(),
                    "America/Los_Angeles".into(),
                    to_exclusive.into(),
                    "America/Los_Angeles".into(),
                ]
            )]
        );

        Ok(())
    }

    // Regression guard for the legacy UTC-naive path. When `tz` is omitted,
    // the boundaries must be plain `Column::Date.gte/.lt`, not the
    // tz-shifted expression. Asserting the absence of `AT TIME ZONE` here
    // prevents an accidental "always shift" rewrite from silently breaking
    // existing callers who rely on UTC interpretation.
    #[tokio::test]
    async fn find_by_user_with_includes_without_tz_emits_utc_naive_boundaries() -> Result<(), Error>
    {
        let user_id = Id::new_v4();
        let from_date = chrono::NaiveDate::from_ymd_opt(2026, 5, 24).unwrap();
        let to_date = chrono::NaiveDate::from_ymd_opt(2026, 5, 24).unwrap();
        let to_exclusive = chrono::NaiveDate::from_ymd_opt(2026, 5, 25).unwrap();

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results::<Model, Vec<Model>, _>(vec![vec![]])
            .into_connection();

        let _ = find_by_user_with_includes(
            &db,
            &viewer(user_id),
            SessionQueryOptions {
                from_date: Some(from_date),
                to_date: Some(to_date),
                tz: None,
                ..Default::default()
            },
            IncludeOptions::default(),
        )
        .await?;

        assert_eq!(
            db.into_transaction_log(),
            [Transaction::from_sql_and_values(
                DatabaseBackend::Postgres,
                r#"SELECT "coaching_sessions"."id", "coaching_sessions"."coaching_relationship_id", "coaching_sessions"."coaching_session_series_id", "coaching_sessions"."ical_sequence", "coaching_sessions"."ical_recurrence_id", "coaching_sessions"."collab_document_name", "coaching_sessions"."date", "coaching_sessions"."duration_minutes", "coaching_sessions"."title", "coaching_sessions"."meeting_url", CAST("coaching_sessions"."provider" AS "text"), "coaching_sessions"."created_at", "coaching_sessions"."updated_at", "coaching_sessions"."hydrated_at", "coaching_sessions"."scheduled_by_user_id", "coaching_sessions"."meeting_url_created_by_user_id" FROM "refactor_platform"."coaching_sessions" INNER JOIN "refactor_platform"."coaching_relationships" ON "coaching_sessions"."coaching_relationship_id" = "coaching_relationships"."id" WHERE ("coaching_relationships"."coach_id" = $1 OR "coaching_relationships"."coachee_id" = $2) AND "coaching_sessions"."date" >= $3 AND "coaching_sessions"."date" < $4"#,
                [
                    user_id.into(),
                    user_id.into(),
                    from_date.and_time(NaiveTime::MIN).into(),
                    to_exclusive.and_time(NaiveTime::MIN).into(),
                ]
            )]
        );

        Ok(())
    }

    // Mixed-presence: only `from_date` supplied, `tz` present. The shift
    // applies to the present bound only; no upper-bound filter is emitted.
    #[tokio::test]
    async fn find_by_user_with_includes_with_tz_and_only_from_date_shifts_lower_bound(
    ) -> Result<(), Error> {
        let user_id = Id::new_v4();
        let from_date = chrono::NaiveDate::from_ymd_opt(2026, 5, 24).unwrap();

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results::<Model, Vec<Model>, _>(vec![vec![]])
            .into_connection();

        let _ = find_by_user_with_includes(
            &db,
            &viewer(user_id),
            SessionQueryOptions {
                from_date: Some(from_date),
                to_date: None,
                tz: Some("Europe/Berlin".to_string()),
                ..Default::default()
            },
            IncludeOptions::default(),
        )
        .await?;

        assert_eq!(
            db.into_transaction_log(),
            [Transaction::from_sql_and_values(
                DatabaseBackend::Postgres,
                r#"SELECT "coaching_sessions"."id", "coaching_sessions"."coaching_relationship_id", "coaching_sessions"."coaching_session_series_id", "coaching_sessions"."ical_sequence", "coaching_sessions"."ical_recurrence_id", "coaching_sessions"."collab_document_name", "coaching_sessions"."date", "coaching_sessions"."duration_minutes", "coaching_sessions"."title", "coaching_sessions"."meeting_url", CAST("coaching_sessions"."provider" AS "text"), "coaching_sessions"."created_at", "coaching_sessions"."updated_at", "coaching_sessions"."hydrated_at", "coaching_sessions"."scheduled_by_user_id", "coaching_sessions"."meeting_url_created_by_user_id" FROM "refactor_platform"."coaching_sessions" INNER JOIN "refactor_platform"."coaching_relationships" ON "coaching_sessions"."coaching_relationship_id" = "coaching_relationships"."id" WHERE ("coaching_relationships"."coach_id" = $1 OR "coaching_relationships"."coachee_id" = $2) AND ("coaching_sessions"."date" >= ($3::timestamp AT TIME ZONE $4::text) AT TIME ZONE 'UTC')"#,
                [
                    user_id.into(),
                    user_id.into(),
                    from_date.into(),
                    "Europe/Berlin".into(),
                ]
            )]
        );

        Ok(())
    }

    // Mirror of the lower-bound-only test: only `to_date` supplied, `tz`
    // present. Guards against future regressions that would accidentally
    // couple lower-bound emission to upper-bound presence (e.g. an
    // `if let (Some(from), Some(to)) = ...` rewrite that silently drops the
    // upper-only case while leaving both-bounds and lower-only green).
    #[tokio::test]
    async fn find_by_user_with_includes_with_tz_and_only_to_date_shifts_upper_bound(
    ) -> Result<(), Error> {
        let user_id = Id::new_v4();
        let to_date = chrono::NaiveDate::from_ymd_opt(2026, 5, 24).unwrap();
        let to_exclusive = chrono::NaiveDate::from_ymd_opt(2026, 5, 25).unwrap();

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results::<Model, Vec<Model>, _>(vec![vec![]])
            .into_connection();

        let _ = find_by_user_with_includes(
            &db,
            &viewer(user_id),
            SessionQueryOptions {
                from_date: None,
                to_date: Some(to_date),
                tz: Some("Europe/Berlin".to_string()),
                ..Default::default()
            },
            IncludeOptions::default(),
        )
        .await?;

        assert_eq!(
            db.into_transaction_log(),
            [Transaction::from_sql_and_values(
                DatabaseBackend::Postgres,
                r#"SELECT "coaching_sessions"."id", "coaching_sessions"."coaching_relationship_id", "coaching_sessions"."coaching_session_series_id", "coaching_sessions"."ical_sequence", "coaching_sessions"."ical_recurrence_id", "coaching_sessions"."collab_document_name", "coaching_sessions"."date", "coaching_sessions"."duration_minutes", "coaching_sessions"."title", "coaching_sessions"."meeting_url", CAST("coaching_sessions"."provider" AS "text"), "coaching_sessions"."created_at", "coaching_sessions"."updated_at", "coaching_sessions"."hydrated_at", "coaching_sessions"."scheduled_by_user_id", "coaching_sessions"."meeting_url_created_by_user_id" FROM "refactor_platform"."coaching_sessions" INNER JOIN "refactor_platform"."coaching_relationships" ON "coaching_sessions"."coaching_relationship_id" = "coaching_relationships"."id" WHERE ("coaching_relationships"."coach_id" = $1 OR "coaching_relationships"."coachee_id" = $2) AND ("coaching_sessions"."date" < ($3::timestamp AT TIME ZONE $4::text) AT TIME ZONE 'UTC')"#,
                [
                    user_id.into(),
                    user_id.into(),
                    to_exclusive.into(),
                    "Europe/Berlin".into(),
                ]
            )]
        );

        Ok(())
    }

    #[test]
    fn include_options_needs_relationships_truth_table() {
        // organization || relationship → true; everything else → false.
        let none = IncludeOptions::none();
        let goal_only = IncludeOptions {
            goal: true,
            ..IncludeOptions::none()
        };
        let agreements_only = IncludeOptions {
            agreements: true,
            ..IncludeOptions::none()
        };
        let relationship = IncludeOptions {
            relationship: true,
            ..IncludeOptions::none()
        };
        // `organization` requires `relationship`; the validator enforces it.
        // For the predicate we still exercise the `organization=true` branch.
        let organization = IncludeOptions {
            relationship: true,
            organization: true,
            ..IncludeOptions::none()
        };

        assert!(!none.needs_relationships());
        assert!(!goal_only.needs_relationships());
        assert!(!agreements_only.needs_relationships());
        assert!(relationship.needs_relationships());
        assert!(organization.needs_relationships());
    }

    #[test]
    fn assemble_returns_empty_goals_vec_when_goal_included_but_none_exist() {
        let now = chrono::Utc::now();
        let session = Model {
            id: Id::new_v4(),
            coaching_relationship_id: Id::new_v4(),
            coaching_session_series_id: None,
            ical_sequence: 0,
            ical_recurrence_id: None,
            date: chrono::Local::now().naive_utc(),
            collab_document_name: None,
            duration_minutes: crate::duration::Duration::default_minutes(),
            title: None,
            meeting_url: None,
            provider: None,
            created_at: now.into(),
            updated_at: now.into(),
            hydrated_at: Some(now.into()),
            scheduled_by_user_id: Id::nil(),
            meeting_url_created_by_user_id: None,
        };

        let related = RelatedData::default();
        let includes = IncludeOptions {
            goal: true,
            ..IncludeOptions::none()
        };

        let views = HashMap::new();
        let display_titles = HashMap::new();
        let move_requests = HashMap::new();
        let enriched = assemble_enriched_session(
            session,
            &related,
            includes,
            &views,
            &display_titles,
            &move_requests,
        );

        // Must be Some(empty vec), not None — otherwise the frontend
        // can't distinguish "no goals" from "data not loaded yet".
        assert_eq!(enriched.goals, Some(vec![]));
    }

    #[test]
    fn assemble_returns_none_goals_when_goal_not_included() {
        let now = chrono::Utc::now();
        let session = Model {
            id: Id::new_v4(),
            coaching_relationship_id: Id::new_v4(),
            coaching_session_series_id: None,
            ical_sequence: 0,
            ical_recurrence_id: None,
            date: chrono::Local::now().naive_utc(),
            collab_document_name: None,
            duration_minutes: crate::duration::Duration::default_minutes(),
            title: None,
            meeting_url: None,
            provider: None,
            created_at: now.into(),
            updated_at: now.into(),
            hydrated_at: Some(now.into()),
            scheduled_by_user_id: Id::nil(),
            meeting_url_created_by_user_id: None,
        };

        let related = RelatedData::default();
        let includes = IncludeOptions::none();

        let views = HashMap::new();
        let display_titles = HashMap::new();
        let move_requests = HashMap::new();
        let enriched = assemble_enriched_session(
            session,
            &related,
            includes,
            &views,
            &display_titles,
            &move_requests,
        );

        assert!(enriched.goals.is_none());
    }

    #[test]
    fn validate_allows_organization_with_relationship() {
        let includes = IncludeOptions {
            relationship: true,
            organization: true,
            goal: false,
            agreements: false,
            topics: false,
            series: false,
        };
        assert!(includes.validate().is_ok());
    }

    #[test]
    fn validate_rejects_organization_without_relationship() {
        let includes = IncludeOptions {
            relationship: false,
            organization: true,
            goal: false,
            agreements: false,
            topics: false,
            series: false,
        };
        assert!(includes.validate().is_err());
    }

    #[test]
    fn validate_allows_goal_alone() {
        let includes = IncludeOptions {
            relationship: false,
            organization: false,
            goal: true,
            agreements: false,
            topics: false,
            series: false,
        };
        assert!(includes.validate().is_ok());
    }

    #[test]
    fn validate_allows_all_includes() {
        let includes = IncludeOptions {
            relationship: true,
            organization: true,
            goal: true,
            agreements: true,
            topics: true,
            series: false,
        };
        assert!(includes.validate().is_ok());
    }

    #[test]
    fn validate_allows_none() {
        let includes = IncludeOptions::none();
        assert!(includes.validate().is_ok());
    }

    #[tokio::test]
    async fn find_meeting_url_returns_most_recent_url_skipping_sessions_without_one(
    ) -> Result<(), Error> {
        let relationship_id = Id::new_v4();

        // Session 1 (oldest): has a Google Meet URL
        let _session_1 = Model {
            id: Id::new_v4(),
            coaching_relationship_id: relationship_id,
            coaching_session_series_id: None,
            ical_sequence: 0,
            ical_recurrence_id: None,
            date: chrono::NaiveDate::from_ymd_opt(2025, 1, 1).unwrap().into(),
            collab_document_name: None,
            duration_minutes: crate::duration::Duration::default_minutes(),
            title: None,
            meeting_url: Some("https://meet.google.com/old-meet-url".to_string()),
            provider: Some(Provider::Google),
            created_at: chrono::DateTime::parse_from_rfc3339("2025-01-01T00:00:00Z").unwrap(),
            updated_at: chrono::DateTime::parse_from_rfc3339("2025-01-01T00:00:00Z").unwrap(),
            hydrated_at: Some(
                chrono::DateTime::parse_from_rfc3339("2025-01-01T00:00:00Z").unwrap(),
            ),
            scheduled_by_user_id: Id::nil(),
            meeting_url_created_by_user_id: None,
        };

        // Session 2 (middle): also has a Google Meet URL — this is the one we want
        let session_2 = Model {
            id: Id::new_v4(),
            coaching_relationship_id: relationship_id,
            coaching_session_series_id: None,
            ical_sequence: 0,
            ical_recurrence_id: None,
            date: chrono::NaiveDate::from_ymd_opt(2025, 2, 1).unwrap().into(),
            collab_document_name: None,
            duration_minutes: crate::duration::Duration::default_minutes(),
            title: None,
            meeting_url: Some("https://meet.google.com/latest-meet-url".to_string()),
            provider: Some(Provider::Google),
            created_at: chrono::DateTime::parse_from_rfc3339("2025-02-01T00:00:00Z").unwrap(),
            updated_at: chrono::DateTime::parse_from_rfc3339("2025-02-01T00:00:00Z").unwrap(),
            hydrated_at: Some(
                chrono::DateTime::parse_from_rfc3339("2025-02-01T00:00:00Z").unwrap(),
            ),
            scheduled_by_user_id: Id::nil(),
            meeting_url_created_by_user_id: None,
        };

        // Session 3 (newest): no meeting URL — coach didn't request one this time
        let _session_3 = Model {
            id: Id::new_v4(),
            coaching_relationship_id: relationship_id,
            coaching_session_series_id: None,
            ical_sequence: 0,
            ical_recurrence_id: None,
            date: chrono::NaiveDate::from_ymd_opt(2025, 3, 1).unwrap().into(),
            collab_document_name: None,
            duration_minutes: crate::duration::Duration::default_minutes(),
            title: None,
            meeting_url: None,
            provider: None,
            created_at: chrono::DateTime::parse_from_rfc3339("2025-03-01T00:00:00Z").unwrap(),
            updated_at: chrono::DateTime::parse_from_rfc3339("2025-03-01T00:00:00Z").unwrap(),
            hydrated_at: Some(
                chrono::DateTime::parse_from_rfc3339("2025-03-01T00:00:00Z").unwrap(),
            ),
            scheduled_by_user_id: Id::nil(),
            meeting_url_created_by_user_id: None,
        };

        // The MockDatabase returns session_2 because our query filters for
        // meeting_url IS NOT NULL and orders by created_at DESC, so the DB
        // would return session_2 as the first (most recent) match.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![session_2.clone()]])
            .into_connection();

        let result =
            find_meeting_url_by_relationship_and_provider(&db, relationship_id, Provider::Google)
                .await?;

        // Should get session_2's URL, not session_1's older one.
        assert_eq!(
            result.map(|meeting_url| meeting_url.url),
            Some("https://meet.google.com/latest-meet-url".to_string())
        );

        // Sanity-check the generated SQL: filters by relationship + provider,
        // requires meeting_url non-null, ordered by created_at desc.
        assert_eq!(
            db.into_transaction_log(),
            [Transaction::from_sql_and_values(
                DatabaseBackend::Postgres,
                r#"SELECT "coaching_sessions"."id", "coaching_sessions"."coaching_relationship_id", "coaching_sessions"."coaching_session_series_id", "coaching_sessions"."ical_sequence", "coaching_sessions"."ical_recurrence_id", "coaching_sessions"."collab_document_name", "coaching_sessions"."date", "coaching_sessions"."duration_minutes", "coaching_sessions"."title", "coaching_sessions"."meeting_url", CAST("coaching_sessions"."provider" AS "text"), "coaching_sessions"."created_at", "coaching_sessions"."updated_at", "coaching_sessions"."hydrated_at", "coaching_sessions"."scheduled_by_user_id", "coaching_sessions"."meeting_url_created_by_user_id" FROM "refactor_platform"."coaching_sessions" WHERE "coaching_sessions"."coaching_relationship_id" = $1 AND "coaching_sessions"."provider" = (CAST($2 AS "meeting_provider")) AND "coaching_sessions"."meeting_url" IS NOT NULL ORDER BY "coaching_sessions"."created_at" DESC LIMIT $3"#,
                [
                    relationship_id.into(),
                    "google".into(),
                    sea_orm::Value::BigUnsigned(Some(1))
                ]
            )]
        );

        Ok(())
    }

    #[tokio::test]
    async fn find_meeting_url_returns_none_when_no_matching_session_exists() -> Result<(), Error> {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results::<Model, Vec<Model>, _>(vec![vec![]])
            .into_connection();

        let result =
            find_meeting_url_by_relationship_and_provider(&db, Id::new_v4(), Provider::Google)
                .await?;

        assert_eq!(result, None);
        Ok(())
    }

    // Guards the batch list path's soft-delete filter. MockDatabase doesn't evaluate WHERE,
    // so we assert the generated SELECT carries `deleted_at IS NULL` rather than the returned
    // rows (mirrors the single-finder guard in coaching_session_topic_tests.rs).
    #[tokio::test]
    async fn batch_load_topics_filters_out_soft_deleted() {
        let session_id = Id::new_v4();
        let empty: Vec<Vec<coaching_session_topics::Model>> = vec![vec![]];
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(empty)
            .into_connection();

        let _ = batch_load_topics(&db, &[session_id]).await;

        let log = db.into_transaction_log();
        let topic_select = log
            .iter()
            .flat_map(|txn| txn.statements())
            .find(|stmt| {
                stmt.sql.contains("SELECT") && stmt.sql.contains(r#""coaching_session_topics""#)
            })
            .expect("expected a SELECT against coaching_session_topics");
        assert!(
            topic_select
                .sql
                .contains(r#""coaching_session_topics"."deleted_at" IS NULL"#),
            "batch_load_topics must exclude soft-deleted rows; SQL was: {}",
            topic_select.sql
        );
    }

    fn series_session(series_id: Option<Id>, date: NaiveDateTime) -> Model {
        let now = chrono::Utc::now();
        Model {
            id: Id::new_v4(),
            coaching_relationship_id: Id::new_v4(),
            coaching_session_series_id: series_id,
            ical_sequence: 0,
            ical_recurrence_id: None,
            date,
            collab_document_name: None,
            duration_minutes: crate::duration::Duration::default_minutes(),
            title: None,
            meeting_url: None,
            provider: None,
            created_at: now.into(),
            updated_at: now.into(),
            hydrated_at: Some(now.into()),
            scheduled_by_user_id: Id::nil(),
            meeting_url_created_by_user_id: None,
        }
    }

    fn naive(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").unwrap()
    }

    #[tokio::test]
    async fn include_series_attaches_last_session_date() -> Result<(), Error> {
        let series_id = Id::new_v4();
        let d1 = naive("2026-11-02 15:00:00");
        let d2 = naive("2026-11-09 15:00:00");
        // The MAX the mock returns; deliberately later than d2 to prove it comes from the query.
        let last = naive("2027-03-01 15:00:00");
        let first = series_session(Some(series_id), d1);
        let second = series_session(Some(series_id), d2);
        let one_off = series_session(None, d1);

        let db = with_no_enrichment(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![first.clone(), second.clone(), one_off.clone()]])
                .append_query_results::<coaching_session_views::Model, Vec<_>, _>(vec![vec![]])
                .append_query_results(vec![vec![std::collections::BTreeMap::from([
                    (
                        "coaching_session_series_id".to_string(),
                        Value::from(series_id),
                    ),
                    ("last_session_date".to_string(), Value::from(last)),
                ])]]),
        )
        .into_connection();

        let includes = IncludeOptions {
            series: true,
            ..IncludeOptions::none()
        };
        let results = find_by_user_with_includes(
            &db,
            &viewer(Id::new_v4()),
            SessionQueryOptions::default(),
            includes,
        )
        .await?;

        assert_eq!(results.len(), 3);
        for enriched in &results[..2] {
            let series = enriched
                .series
                .as_ref()
                .expect("series session has a summary");
            assert_eq!(series.id, series_id);
            assert_eq!(series.last_session_date, last);
        }
        assert!(results[2].series.is_none());
        // Exactly one series query: sessions, views, series, display-title topics and goals,
        // then move requests.
        assert_eq!(db.into_transaction_log().len(), 6);

        Ok(())
    }

    #[tokio::test]
    async fn include_series_off_by_default() -> Result<(), Error> {
        let series_id = Id::new_v4();
        let session = series_session(Some(series_id), naive("2026-11-02 15:00:00"));

        // No series result is queued: a series query would consume the topics result and fail.
        let db = with_no_enrichment(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![session.clone()]])
                .append_query_results::<coaching_session_views::Model, Vec<_>, _>(vec![vec![]]),
        )
        .into_connection();

        let results = find_by_user_with_includes(
            &db,
            &viewer(Id::new_v4()),
            SessionQueryOptions::default(),
            IncludeOptions::default(),
        )
        .await?;

        assert!(results.iter().all(|r| r.series.is_none()));
        assert_eq!(db.into_transaction_log().len(), 5);

        Ok(())
    }

    #[test]
    fn series_key_is_omitted_without_a_series_and_present_with_one() {
        let series_id = Id::new_v4();
        let last = naive("2027-03-01 15:00:00");
        let related = RelatedData {
            series_last_dates: HashMap::from([(series_id, last)]),
            ..RelatedData::default()
        };
        let includes = IncludeOptions {
            series: true,
            ..IncludeOptions::none()
        };
        let enrich = |session| {
            serde_json::to_value(assemble_enriched_session(
                session,
                &related,
                includes,
                &HashMap::new(),
                &HashMap::new(),
                &HashMap::new(),
            ))
            .unwrap()
        };

        let one_off = enrich(series_session(None, last));
        assert!(one_off.get("series").is_none());

        let in_series = enrich(series_session(Some(series_id), last));
        assert_eq!(
            in_series["series"],
            serde_json::json!({
                "id": series_id,
                "last_session_date": serde_json::to_value(last).unwrap(),
            })
        );
        // Same wire format as the session's own `date`.
        assert_eq!(in_series["series"]["last_session_date"], in_series["date"]);
    }
}
