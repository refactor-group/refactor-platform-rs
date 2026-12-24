//! Asking a coach for a new session at a chosen start, and answering or taking back the request.
//!
//! A participant whose seat can't schedule asks with an [`AskPermit`]; one who can declines with
//! a [`SchedulingPermit`]. A relationship holds at most one pending request. Each write locks
//! the relationship's pair before the request row, and tells the relationship's members once it
//! commits. Accepting, or scheduling a session that names the request, settles it inside the
//! session create, through [`Settle`].

use chrono::{NaiveDateTime, TimeDelta, Utc};
use entity_api::coaching_relationship;
use entity_api::coaching_session_request::{self as session_request, Pending};
use futures::future::OptionFuture;
use sea_orm::{ConnectionTrait, DatabaseConnection, DatabaseTransaction, TransactionTrait};
use service::config::Config;

use crate::coaching_relationship::within;
use crate::coaching_relationships::{self, AskPermit, SchedulingPermit};
use crate::coaching_session::{
    parse_duration_minutes, publish_sessions_changed, with_permit, SessionDate,
};
use crate::emails::{DeclinedNotice, RequestNotice};
use crate::error::{reason, Error};
use crate::events::EventPublisher;
use crate::organization::ensure_active;
use crate::request::{
    ensure_requester, lock_ask, record_coach_notice, unless_missing, verify_pending, Asking,
    CoachNotice,
};
use crate::requested_time;
use crate::search::visibility_for;
use crate::{coaching_sessions, users, Id};

pub use entity_api::coaching_session_request::{find_by_id, Model, View, MAX_NOTE_LEN};

/// The pending request a new session settles, and the rule it is settled under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settle {
    /// Accepting the request: its requested start must still be ahead.
    Accept(Id),
    /// Scheduling a session that names the request, at any time the scheduler picks.
    Schedule(Id),
}

impl Settle {
    /// The request this settles.
    fn request_id(self) -> Id {
        match self {
            Self::Accept(id) | Self::Schedule(id) => id,
        }
    }

    /// `request` as pending and, when accepting, still ahead.
    fn verify(self, request: Model) -> Result<Pending, Error> {
        let request = verify_pending(request, reason::SESSION_REQUEST_NOT_PENDING)?;
        if let Self::Accept(_) = self {
            requested_time::ensure_still_ahead(request.requested_start, Utc::now().naive_utc())?;
        }
        Ok(request)
    }
}

/// Checks, without locking, that `settle`'s request in relationship `relationship_id` can be
/// settled, so a session create that can't settle it stops before it makes a meeting link or
/// a document. Best-effort: two creates settling one request can both pass, and
/// `lock_settled` refuses the loser.
///
/// Refuses: a request of another relationship or none (422 `invalid_session_request`); a
/// request no longer pending (409 `session_request_not_pending`, with `status`); when
/// accepting, a requested start that has passed (409 `requested_time_passed`).
pub(crate) async fn ensure_settleable(
    db: &impl ConnectionTrait,
    settle: Option<Settle>,
    relationship_id: Id,
) -> Result<(), Error> {
    OptionFuture::from(settle.map(|settle| async move {
        settle.verify(
            find_in(
                db,
                relationship_id,
                settle.request_id(),
                invalid_session_request,
            )
            .await?,
        )
    }))
    .await
    .transpose()
    .map(drop)
}

/// Takes `relationship`'s pair lock and then `settle`'s request row on `txn`, the order every
/// request write takes them, and checks the request again as [`ensure_settleable`] does.
pub(crate) async fn lock_settled(
    txn: &DatabaseTransaction,
    settle: Option<Settle>,
    relationship: &coaching_relationships::Model,
) -> Result<Option<Pending>, Error> {
    OptionFuture::from(settle.map(|settle| async move {
        let (_, request) = lock_request(
            txn,
            relationship,
            settle.request_id(),
            invalid_session_request,
        )
        .await?;
        settle.verify(request)
    }))
    .await
    .transpose()
}

/// Ends `request` with `session`, scheduled by `answered_by`: `accepted` when the session
/// starts at the requested minute, `lapsed` otherwise. Both starts are stored on the minute.
pub(crate) async fn settle(
    txn: &DatabaseTransaction,
    request: Option<Pending>,
    session: &coaching_sessions::Model,
    answered_by: Id,
) -> Result<Option<Model>, Error> {
    OptionFuture::from(request.map(|request| async move {
        if session.date == request.requested_start {
            session_request::accept(txn, request, answered_by, session.id).await
        } else {
            session_request::lapse_scheduled(txn, request, answered_by, session.id).await
        }
    }))
    .await
    .transpose()
    .map_err(Error::from)
}

/// The requests `caller` is shown now, in `organization_id` when given, oldest first: pending
/// requests still ahead in the caller's relationships, and the caller's own accepted,
/// declined or lapsed requests not yet marked seen. Leaves out organizations the caller has
/// left, unless a SuperAdmin.
pub async fn find_shown_to_caller(
    db: &impl ConnectionTrait,
    caller: &users::Model,
    organization_id: Option<Id>,
) -> Result<Vec<View>, Error> {
    Ok(session_request::find_shown_to(
        db,
        &visibility_for(caller),
        organization_id,
        Utc::now().naive_utc(),
    )
    .await?)
}

/// Records `permit`'s user asking for a session at `requested_start` in the permit's
/// relationship, truncated to the minute like every session start and as long as the coach's
/// default session. Replaces the relationship's pending request, if any, which becomes
/// `withdrawn`. A blank `note` is stored as null. `replaces_request_id`, when sent, must name
/// that pending request.
///
/// Refuses: a permit that no longer holds once the relationship is locked (403); a coach no
/// longer in the organization (409 `participant_not_a_member`); an archived organization (409
/// `organization_archived`); a start that has passed (422 `requested_start_in_past`); a
/// start closer than the coach's notice (409 `inside_notice_period`, with `notice_hours`); a
/// `replaces_request_id` naming one of the relationship's ended requests (409
/// `session_request_not_pending`, with `status`) or any other request (422
/// `invalid_session_request`); a note over [`MAX_NOTE_LEN`] characters (422).
pub async fn ask(
    db: &DatabaseConnection,
    event_publisher: &EventPublisher,
    permit: &AskPermit,
    requested_start: NaiveDateTime,
    note: Option<String>,
    replaces_request_id: Option<Id>,
) -> Result<View, Error> {
    let requested_start = SessionDate::new(requested_start)?.into_inner();
    let txn = db.begin().await.map_err(entity_api::error::Error::from)?;
    let Asking {
        relationship,
        requester,
        coach,
    } = lock_ask(&txn, permit).await?;
    ensure_active(&txn, relationship.organization_id).await?;
    let now = Utc::now().naive_utc();
    requested_time::ensure_not_in_past(requested_start, now)?;
    let notice_hours = coach.reschedule_notice_hours;
    requested_time::ensure_outside_notice(
        requested_start,
        notice_hours,
        now,
        format!("Sessions can't be requested within {notice_hours} hours of their start."),
    )?;
    let replaced = session_request::find_pending_for_update(&txn, relationship.id).await?;
    ensure_replaces(&txn, relationship.id, replaces_request_id).await?;
    if let Some(replaced) = replaced {
        session_request::withdraw(&txn, replaced).await?;
    }
    let request = session_request::create(
        &txn,
        relationship.id,
        requester.id,
        requested_start,
        coach.default_session_duration(),
        note,
    )
    .await?;
    txn.commit().await.map_err(entity_api::error::Error::from)?;
    publish_changed(db, event_publisher, &relationship).await;
    Ok(View::new(request, relationship.organization_id))
}

/// Schedules the session `request` asks for in `permit`'s relationship, at its requested start
/// and length, exactly as `permit`'s user creating it there would: the same meeting link,
/// invite and event. The request becomes `accepted`, naming the session.
///
/// Refuses: a request of another relationship (403); a request no longer pending (409
/// `session_request_not_pending`, with `status`); a requested start that has passed (409
/// `requested_time_passed`); and whatever creating the session refuses.
pub async fn accept(
    db: &DatabaseConnection,
    config: &Config,
    event_publisher: &EventPublisher,
    permit: &SchedulingPermit,
    request: Model,
) -> Result<View, Error> {
    let (_, accepted) = with_permit::create(
        db,
        config,
        event_publisher,
        permit,
        coaching_sessions::Model::draft(
            request.coaching_relationship_id,
            request.requested_start,
            request.duration_minutes,
        ),
        parse_duration_minutes(Some(request.duration_minutes))?,
        Some(Settle::Accept(request.id)),
    )
    .await?;
    accepted
        .map(|accepted| View::new(accepted, permit.relationship().organization_id))
        .ok_or_else(|| unsettled(request.id))
}

/// The create meant to settle request `id` committed without settling it.
pub(crate) fn unsettled(id: Id) -> Error {
    Error::internal(format!(
        "session request {id} was not settled by the session created for it"
    ))
}

/// Takes back `caller`'s pending request `request_id` in `relationship`, even inside the notice
/// period.
///
/// Refuses: a request of another relationship (404); a caller who didn't make it (403); a
/// request no longer pending (409 `session_request_not_pending`, with `status`).
pub async fn withdraw(
    db: &DatabaseConnection,
    event_publisher: &EventPublisher,
    caller: &users::Model,
    relationship: &coaching_relationships::Model,
    request_id: Id,
) -> Result<View, Error> {
    let txn = db.begin().await.map_err(entity_api::error::Error::from)?;
    let (relationship, request) =
        lock_request(&txn, relationship, request_id, Error::not_found).await?;
    ensure_requester(&request, caller)?;
    let request = verify_pending(request, reason::SESSION_REQUEST_NOT_PENDING)?;
    let withdrawn = session_request::withdraw(&txn, request).await?;
    txn.commit().await.map_err(entity_api::error::Error::from)?;
    publish_changed(db, event_publisher, &relationship).await;
    Ok(View::new(withdrawn, relationship.organization_id))
}

/// Turns down request `request_id` in `permit`'s relationship, with `note` for the requester.
/// A blank `note` is stored as null. The requester is emailed the decline while they are still
/// in the organization.
///
/// Refuses: a request of another relationship (404); a request no longer pending (409
/// `session_request_not_pending`, with `status`); a note over [`MAX_NOTE_LEN`] characters (422).
pub async fn decline(
    db: &DatabaseConnection,
    config: &Config,
    event_publisher: &EventPublisher,
    permit: &SchedulingPermit,
    request_id: Id,
    note: Option<String>,
) -> Result<View, Error> {
    let notice = DeclinedNotice::of_session_request(db, config, permit.relationship()).await;
    let txn = db.begin().await.map_err(entity_api::error::Error::from)?;
    let (relationship, request) =
        lock_request(&txn, permit.relationship(), request_id, Error::not_found).await?;
    let request = verify_pending(request, reason::SESSION_REQUEST_NOT_PENDING)?;
    let declined = session_request::decline(&txn, request, permit.user_id(), note).await?;
    DeclinedNotice::enqueue_session_request(notice.as_ref(), &txn, &declined).await?;
    txn.commit().await.map_err(entity_api::error::Error::from)?;
    publish_changed(db, event_publisher, &relationship).await;
    Ok(View::new(declined, relationship.organization_id))
}

/// The relationship request `request_id` was made in.
async fn find_relationship_of(
    db: &DatabaseConnection,
    request_id: Id,
) -> Result<coaching_relationships::Model, Error> {
    let asked = session_request::find_by_id(db, request_id).await?;
    Ok(coaching_relationship::find_by_id(db, asked.coaching_relationship_id).await?)
}

impl CoachNotice for Model {
    const LABEL: &'static str = "session request";

    async fn find_due_coach_notices(
        db: &impl ConnectionTrait,
        now: NaiveDateTime,
        settle: TimeDelta,
        limit: u64,
    ) -> Result<Vec<Id>, Error> {
        Ok(session_request::find_due_coach_notices(db, now, settle, limit).await?)
    }

    async fn is_coach_notice_owed(
        db: &impl ConnectionTrait,
        id: Id,
        now: NaiveDateTime,
    ) -> Result<bool, Error> {
        Ok(session_request::is_coach_notice_owed(db, id, now).await?)
    }

    async fn mark_coach_notified(db: &impl ConnectionTrait, id: Id) -> Result<(), Error> {
        Ok(session_request::mark_coach_notified(db, id).await?)
    }

    /// The email shows the request as the transaction locked it and is never sent once the
    /// requested start passes.
    async fn write_coach_notice(
        db: &DatabaseConnection,
        config: &Config,
        request_id: Id,
    ) -> Result<(), Error> {
        // Loaded outside the transaction, which then only locks, checks, renders and writes.
        let Some(relationship) = unless_missing(find_relationship_of(db, request_id).await)? else {
            return Ok(());
        };
        let notice = RequestNotice::of_session_request(db, config, &relationship).await?;

        let txn = db.begin().await.map_err(entity_api::error::Error::from)?;
        let locked = lock_request(&txn, &relationship, request_id, Error::not_found).await;
        let Some((_, request)) = unless_missing(locked)? else {
            return Ok(());
        };
        let Some(request) = record_coach_notice(&txn, request).await? else {
            return Ok(());
        };
        notice.enqueue_session_request(&txn, &request).await?;
        txn.commit().await.map_err(entity_api::error::Error::from)?;
        Ok(())
    }
}

/// Records that `caller` saw how their request `request_id` in `relationship` ended, keeping
/// the first time; changes nothing unless it was accepted, declined or lapsed. Nobody else's
/// page changes, so nobody is told.
///
/// Refuses: a request of another relationship (404); a caller who didn't make it (403).
pub async fn mark_seen(
    db: &DatabaseConnection,
    caller: &users::Model,
    relationship: &coaching_relationships::Model,
    request_id: Id,
) -> Result<(), Error> {
    let txn = db.begin().await.map_err(entity_api::error::Error::from)?;
    let (_, request) = lock_request(&txn, relationship, request_id, Error::not_found).await?;
    ensure_requester(&request, caller)?;
    session_request::mark_seen(&txn, request.id).await?;
    txn.commit().await.map_err(entity_api::error::Error::from)?;
    Ok(())
}

/// `relationship` under its pair lock and its request `request_id` with its row locked, on
/// `txn`, the pair first. A request of another relationship, or none, is `refusal`, so nothing
/// acts on it through this one.
async fn lock_request(
    txn: &DatabaseTransaction,
    relationship: &coaching_relationships::Model,
    request_id: Id,
    refusal: impl FnOnce() -> Error,
) -> Result<(coaching_relationships::Model, Model), Error> {
    let relationship = coaching_relationship::find_locked(txn, relationship).await?;
    let request = within(
        session_request::find_by_id_for_update(txn, request_id)
            .await
            .map_err(Error::from),
        |request| request.coaching_relationship_id,
        relationship.id,
        refusal,
    )?;
    Ok((relationship, request))
}

/// Request `request_id` of relationship `relationship_id`, unlocked; one of another
/// relationship, or none, is `refusal`.
async fn find_in(
    db: &impl ConnectionTrait,
    relationship_id: Id,
    request_id: Id,
    refusal: impl FnOnce() -> Error,
) -> Result<Model, Error> {
    within(
        session_request::find_by_id(db, request_id)
            .await
            .map_err(Error::from),
        |request| request.coaching_relationship_id,
        relationship_id,
        refusal,
    )
}

/// Refuses a `replaces_request_id` that names anything but relationship `relationship_id`'s
/// pending request: 409 for one of its ended requests, 422 for any other request or none.
async fn ensure_replaces(
    txn: &DatabaseTransaction,
    relationship_id: Id,
    replaces_request_id: Option<Id>,
) -> Result<(), Error> {
    let Some(named) = replaces_request_id else {
        return Ok(());
    };
    let named = find_in(txn, relationship_id, named, invalid_session_request).await?;
    verify_pending(named, reason::SESSION_REQUEST_NOT_PENDING).map(drop)
}

/// The 422 for a request id that names no request of the relationship.
fn invalid_session_request() -> Error {
    Error::invalid_because(
        reason::INVALID_SESSION_REQUEST,
        "The session request is not in this coaching relationship.",
    )
}

/// Tells `relationship`'s members that its session requests changed.
async fn publish_changed(
    db: &DatabaseConnection,
    event_publisher: &EventPublisher,
    relationship: &coaching_relationships::Model,
) {
    publish_sessions_changed(db, event_publisher, relationship, Vec::new(), Vec::new()).await;
}

#[cfg(test)]
#[path = "coaching_session_request_sqlite_tests.rs"]
mod sqlite_tests;

#[cfg(test)]
#[cfg(feature = "mock")]
mod tests {
    use std::collections::BTreeMap;

    use mockito::{Matcher, Server};
    use sea_orm::{DatabaseBackend, MockDatabase, Value};

    use super::*;
    use crate::goals;
    use crate::requests::Status;
    use crate::test_utils::coaching_session_request::pending;
    use crate::test_utils::config::{composing, pointing_at_tiptap_with, tiptap, COMPOSING};
    use crate::test_utils::events::{recording_publisher, sessions_changed};
    use crate::test_utils::mock::{
        assert_in_order, both_participants_are_members, coaching_relationship, exec_ok, members,
        organization, statements, user_with_email, OUTBOX_WRITE,
    };
    use crate::test_utils::model::session_in;
    use crate::test_utils::proof::{coach_permit, coachee_permit, member};
    use crate::test_utils::sqlite::refusal_reason;

    const REQUESTS: &str = r#""refactor_platform"."coaching_session_requests""#;

    /// The statement in `sql` that locks a request row.
    fn request_lock(sql: &[String]) -> &str {
        sql.iter()
            .find(|statement| statement.contains(REQUESTS) && statement.ends_with("FOR UPDATE"))
            .expect("a request row is locked")
    }

    /// Fails unless `sql` takes the pair lock, then locks a request row, then writes `write`
    /// to the requests table, inside one transaction.
    fn assert_locks_pair_then_request(sql: &[String], write: &str) {
        assert_in_order(
            sql,
            &[
                "BEGIN",
                "SELECT pg_advisory_xact_lock",
                request_lock(sql),
                &format!("{write} {REQUESTS}"),
                "COMMIT",
            ],
        );
    }

    /// `relationship`'s participant `id`, with an address to invite.
    fn participant(id: Id) -> users::Model {
        users::Model {
            id,
            ..user_with_email(&format!("{id}@example.com"))
        }
    }

    /// REQ-30: asking takes the pair lock before it locks the relationship's pending request,
    /// and once it commits tells the members still in the organization, naming no session.
    #[tokio::test]
    async fn ask_locks_the_pair_before_the_request_and_tells_the_current_members() {
        let relationship = coaching_relationship();
        let coachee = member(&relationship, relationship.coachee_id);
        let replaced = pending(&relationship);
        let withdrawn = Model {
            status: Status::Withdrawn,
            ..replaced.clone()
        };
        let created = pending(&relationship);
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_exec_results([exec_ok()])
            .append_query_results([[relationship.clone()]])
            .append_query_results([[(coachee.clone(), coachee.roles[0].clone())]])
            .append_query_results([both_participants_are_members(&relationship)])
            .append_query_results([[member(&relationship, relationship.coach_id)]])
            .append_query_results([[organization(relationship.organization_id)]])
            .append_query_results([[replaced.clone()], [withdrawn], [created.clone()]])
            // The coach has left by the time the members are told.
            .append_query_results([members(&[relationship.coachee_id])])
            .into_connection();
        let (event_publisher, events) = recording_publisher();

        ask(
            &db,
            &event_publisher,
            &coachee_permit(relationship.clone()),
            created.requested_start,
            None,
            None,
        )
        .await
        .expect("the request is made");

        assert_eq!(
            sessions_changed(&events),
            vec![(relationship.id, vec![relationship.coachee_id], true)]
        );
        assert_locks_pair_then_request(&statements(db), "INSERT INTO");
    }

    /// REQ-30: declining takes the pair lock before it locks the request row, writes the
    /// requester's email after the decline, taking the outbox's conversation lock last before
    /// COMMIT, and once it commits tells the members, naming no session.
    #[tokio::test]
    async fn decline_locks_the_pair_then_the_request_writes_the_email_last_and_tells_the_members() {
        let relationship = coaching_relationship();
        let request = pending(&relationship);
        let declined = Model {
            status: Status::Declined,
            answered_by_user_id: Some(relationship.coach_id),
            ..request.clone()
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // the pair lock, the outbox's conversation lock and its write
            .append_exec_results([exec_ok(), exec_ok(), exec_ok()])
            .append_query_results([
                [participant(relationship.coach_id)],
                [participant(relationship.coachee_id)],
            ])
            .append_query_results([[organization(relationship.organization_id)]])
            .append_query_results([both_participants_are_members(&relationship)])
            .append_query_results([[relationship.clone()]])
            .append_query_results([[request.clone()], [declined]])
            .append_query_results([both_participants_are_members(&relationship)])
            .into_connection();
        let (event_publisher, events) = recording_publisher();

        decline(
            &db,
            &composing(),
            &event_publisher,
            &coach_permit(relationship.clone()),
            request.id,
            None,
        )
        .await
        .expect("the request is declined");

        assert_eq!(
            sessions_changed(&events),
            vec![(
                relationship.id,
                vec![relationship.coach_id, relationship.coachee_id],
                true
            )]
        );
        let sql = statements(db);
        assert_in_order(
            &sql,
            &[
                "BEGIN",
                "SELECT pg_advisory_xact_lock",
                request_lock(&sql),
                &format!("UPDATE {REQUESTS}"),
                "SELECT pg_advisory_xact_lock",
                OUTBOX_WRITE,
                "COMMIT",
            ],
        );
    }

    /// Emailing the coach takes the pair lock, then locks the request row, rechecks that the
    /// coach is owed it, records them emailed and writes the email last, taking the outbox's
    /// conversation lock last before COMMIT.
    #[tokio::test]
    async fn notify_coach_locks_the_pair_then_the_request_and_writes_the_email_last() {
        let relationship = coaching_relationship();
        let request = pending(&relationship);
        let notified = Model {
            coach_notified_at: Some(Utc::now().fixed_offset()),
            ..request.clone()
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // the pair lock, the outbox's conversation lock and its write
            .append_exec_results([exec_ok(), exec_ok(), exec_ok()])
            .append_query_results([[request.clone()]])
            .append_query_results([[relationship.clone()]])
            .append_query_results([
                [participant(relationship.coach_id)],
                [participant(relationship.coachee_id)],
            ])
            .append_query_results([[organization(relationship.organization_id)]])
            .append_query_results([[relationship.clone()]])
            .append_query_results([[request.clone()]])
            .append_query_results([[BTreeMap::from([(
                "id".to_string(),
                Value::from(request.id),
            )])]])
            .append_query_results([[notified]])
            .into_connection();

        crate::request::notify_coach::<Model>(&db, &composing(), request.id)
            .await
            .expect("the coach is emailed");

        let sql = statements(db);
        assert_in_order(
            &sql,
            &[
                "BEGIN",
                "SELECT pg_advisory_xact_lock",
                request_lock(&sql),
                &format!(r#"SELECT "coaching_session_requests"."id" FROM {REQUESTS} INNER JOIN"#),
                &format!("UPDATE {REQUESTS}"),
                "SELECT pg_advisory_xact_lock",
                OUTBOX_WRITE,
                "COMMIT",
            ],
        );
    }

    /// REQ-30: marking seen ends with its commit: it looks up nobody to tell.
    #[tokio::test]
    async fn mark_seen_tells_nobody() {
        let relationship = coaching_relationship();
        let request = Model {
            status: Status::Declined,
            ..pending(&relationship)
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_exec_results([exec_ok(), exec_ok()])
            .append_query_results([[relationship.clone()]])
            .append_query_results([[request.clone()]])
            .into_connection();

        mark_seen(
            &db,
            &member(&relationship, relationship.coachee_id),
            &relationship,
            request.id,
        )
        .await
        .expect("the request is marked seen");

        let sql = statements(db);
        assert_eq!(sql.last().map(String::as_str), Some("COMMIT"), "{sql:?}");
    }

    /// REQ-14: accepting a request that is no longer pending stops at the unlocked check: no
    /// transaction, no document, and no meeting link.
    #[tokio::test]
    async fn accepting_an_ended_request_stops_before_any_outside_work() {
        let relationship = coaching_relationship();
        let withdrawn = Model {
            status: Status::Withdrawn,
            ..pending(&relationship)
        };
        let mut server = Server::new_async().await;
        let documents = server
            .mock("POST", Matcher::Any)
            .expect(0)
            .create_async()
            .await;
        let config = pointing_at_tiptap_with(&server.url(), &[COMPOSING]);
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[relationship.clone()]])
            .append_query_results([[organization(relationship.organization_id)]])
            .append_query_results([both_participants_are_members(&relationship)])
            .append_query_results([[withdrawn.clone()]])
            .into_connection();

        let refused = accept(
            &db,
            &config,
            &EventPublisher::new(),
            &coach_permit(relationship.clone()),
            withdrawn.clone(),
        )
        .await
        .err()
        .expect("an ended request is refused");

        assert_eq!(
            refusal_reason(refused),
            (409, reason::SESSION_REQUEST_NOT_PENDING.to_string())
        );
        let sql = statements(db);
        assert!(
            sql.last().is_some_and(|last| last.contains(REQUESTS)),
            "the request check is the last statement: {sql:?}"
        );
        assert_eq!(
            sql.iter()
                .filter(|statement| statement.contains(REQUESTS))
                .count(),
            1,
            "the request handed in is read again only by the check: {sql:?}"
        );
        assert!(!sql.iter().any(|statement| statement == "BEGIN"), "{sql:?}");
        documents.assert_async().await;
    }

    /// REQ-13: accepting takes the pair lock and then the request row at the start of the create's
    /// transaction, inserts the session, accepts the request, and writes the invites last.
    #[tokio::test]
    async fn accepting_locks_the_pair_then_the_request_before_the_insert_and_settles_it_before_the_invites(
    ) {
        let relationship = coaching_relationship();
        let request = pending(&relationship);
        let session = coaching_sessions::Model {
            date: request.requested_start,
            ..session_in(Id::new_v4(), relationship.id)
        };
        let accepted = Model {
            status: Status::Accepted,
            coaching_session_id: Some(session.id),
            answered_by_user_id: Some(relationship.coach_id),
            ..request.clone()
        };
        let (_tiptap, config) = tiptap().await;
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // the pair lock, the notice stamp, a lock per conversation and the outbox write
            .append_exec_results([exec_ok(), exec_ok(), exec_ok(), exec_ok(), exec_ok()])
            .append_query_results([[relationship.clone()]])
            .append_query_results([[organization(relationship.organization_id)]])
            .append_query_results([both_participants_are_members(&relationship)])
            .append_query_results([[request.clone()]])
            .append_query_results([
                [participant(relationship.coach_id)],
                [participant(relationship.coachee_id)],
            ])
            .append_query_results([[relationship.clone()]])
            .append_query_results([[request.clone()]])
            .append_query_results([[session.clone()]])
            .append_query_results([Vec::<goals::Model>::new()])
            .append_query_results([Vec::<coaching_sessions::Model>::new()])
            .append_query_results([[accepted]])
            .append_query_results([both_participants_are_members(&relationship)])
            .into_connection();

        let reply = accept(
            &db,
            &config,
            &EventPublisher::new(),
            &coach_permit(relationship.clone()),
            request.clone(),
        )
        .await
        .expect("the request is accepted");

        assert_eq!(reply.status, Status::Accepted);
        let sql = statements(db);
        assert_in_order(
            &sql,
            &[
                "BEGIN",
                "SELECT pg_advisory_xact_lock",
                request_lock(&sql),
                r#"INSERT INTO "refactor_platform"."coaching_sessions""#,
                &format!("UPDATE {REQUESTS}"),
                OUTBOX_WRITE,
                "COMMIT",
            ],
        );
    }
}
