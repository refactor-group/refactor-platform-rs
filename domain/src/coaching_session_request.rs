//! Asking a coach for a new session at a chosen start, and answering or taking back the request.
//!
//! A participant whose seat can't schedule asks with an [`AskPermit`]; one who can declines with
//! a [`SchedulingPermit`]. A relationship holds at most one pending request. Each write locks
//! the relationship's pair before the request row, and tells the relationship's members once it
//! commits.

use chrono::{NaiveDateTime, Utc};
use entity_api::coaching_relationship;
use entity_api::coaching_session_request as session_request;
use sea_orm::{DatabaseConnection, DatabaseTransaction, TransactionTrait};

use crate::coaching_relationship::{ensure_permits, within};
use crate::coaching_relationships::{self, AskPermit, SchedulingPermit};
use crate::coaching_session::{publish_sessions_changed, SessionDate};
use crate::error::{reason, Error};
use crate::events::EventPublisher;
use crate::request::{ensure_requester, lock_ask, verify_pending, Asking};
use crate::requested_time;
use crate::{users, Id};

pub use entity_api::coaching_session_request::{
    find_by_id, find_shown_to, Model, SessionRequest, MAX_NOTE_LEN,
};

/// Records `permit`'s user asking for a session at `requested_start` in relationship
/// `coaching_relationship_id`, truncated to the minute like every session start and as long as
/// the coach's default session. Replaces the relationship's pending request, if any, which
/// becomes `withdrawn`. A blank `note` is stored as null. `replaces_request_id`, when sent,
/// must name that pending request.
///
/// Refuses: a permit for another relationship, or one that no longer holds once the
/// relationship is locked (403); a coach no longer in the organization (409
/// `participant_not_a_member`); a start that has passed (422 `requested_start_in_past`); a
/// start closer than the coach's notice (409 `inside_notice_period`, with `notice_hours`); a
/// `replaces_request_id` naming one of the relationship's ended requests (409
/// `session_request_not_pending`, with `status`) or any other request (422
/// `invalid_session_request`); a note over [`MAX_NOTE_LEN`] characters (422).
pub async fn ask(
    db: &DatabaseConnection,
    event_publisher: &EventPublisher,
    permit: &AskPermit,
    coaching_relationship_id: Id,
    requested_start: NaiveDateTime,
    note: Option<String>,
    replaces_request_id: Option<Id>,
) -> Result<SessionRequest, Error> {
    let requested_start = SessionDate::new(requested_start)?.into_inner();
    ensure_permits(permit, coaching_relationship_id)?;
    let txn = db.begin().await.map_err(entity_api::error::Error::from)?;
    let Asking {
        relationship,
        requester,
        coach,
    } = lock_ask(&txn, permit).await?;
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
    Ok(SessionRequest::new(request, relationship.organization_id))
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
) -> Result<SessionRequest, Error> {
    let txn = db.begin().await.map_err(entity_api::error::Error::from)?;
    let (relationship, request) = lock_request(&txn, relationship, request_id).await?;
    ensure_requester(&request, caller)?;
    let request = verify_pending(request, reason::SESSION_REQUEST_NOT_PENDING)?;
    let withdrawn = session_request::withdraw(&txn, request).await?;
    txn.commit().await.map_err(entity_api::error::Error::from)?;
    publish_changed(db, event_publisher, &relationship).await;
    Ok(SessionRequest::new(withdrawn, relationship.organization_id))
}

/// Turns down request `request_id` in `permit`'s relationship, with `note` for the requester.
/// A blank `note` is stored as null.
///
/// Refuses: a request of another relationship (404); a request no longer pending (409
/// `session_request_not_pending`, with `status`); a note over [`MAX_NOTE_LEN`] characters (422).
pub async fn decline(
    db: &DatabaseConnection,
    event_publisher: &EventPublisher,
    permit: &SchedulingPermit,
    request_id: Id,
    note: Option<String>,
) -> Result<SessionRequest, Error> {
    let txn = db.begin().await.map_err(entity_api::error::Error::from)?;
    let (relationship, request) = lock_request(&txn, permit.relationship(), request_id).await?;
    let request = verify_pending(request, reason::SESSION_REQUEST_NOT_PENDING)?;
    let declined = session_request::decline(&txn, request, permit.user_id(), note).await?;
    txn.commit().await.map_err(entity_api::error::Error::from)?;
    publish_changed(db, event_publisher, &relationship).await;
    Ok(SessionRequest::new(declined, relationship.organization_id))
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
    let (_, request) = lock_request(&txn, relationship, request_id).await?;
    ensure_requester(&request, caller)?;
    session_request::mark_seen(&txn, request.id).await?;
    txn.commit().await.map_err(entity_api::error::Error::from)?;
    Ok(())
}

/// `relationship` under its pair lock and its request `request_id` with its row locked, on
/// `txn`, the pair first. A request of another relationship is a 404, so nothing acts on it
/// through this one.
async fn lock_request(
    txn: &DatabaseTransaction,
    relationship: &coaching_relationships::Model,
    request_id: Id,
) -> Result<(coaching_relationships::Model, Model), Error> {
    let relationship = coaching_relationship::find_locked(txn, relationship).await?;
    let request = within(
        session_request::find_by_id_for_update(txn, request_id)
            .await
            .map_err(Error::from),
        |request| request.coaching_relationship_id,
        relationship.id,
        Error::not_found,
    )?;
    Ok((relationship, request))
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
    let named = within(
        session_request::find_by_id(txn, named)
            .await
            .map_err(Error::from),
        |request| request.coaching_relationship_id,
        relationship_id,
        invalid_session_request,
    )?;
    verify_pending(named, reason::SESSION_REQUEST_NOT_PENDING).map(drop)
}

/// The 422 for a `replaces_request_id` that names no request of the relationship.
fn invalid_session_request() -> Error {
    Error::invalid_because(
        reason::INVALID_SESSION_REQUEST,
        "The request to replace is not in this coaching relationship.",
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
    use chrono::TimeDelta;
    use sea_orm::{DatabaseBackend, MockDatabase};

    use super::*;
    use crate::coaching_session_requests;
    use crate::requests::Status;
    use crate::test_utils::events::{recording_publisher, sessions_changed};
    use crate::test_utils::mock::{
        assert_in_order, both_participants_are_members, coaching_relationship, exec_ok, members,
        statements,
    };
    use crate::test_utils::proof::{coach_permit, coachee_permit, member};

    /// `relationship`'s coachee's pending request for a session a month ahead.
    fn pending(relationship: &coaching_relationships::Model) -> Model {
        let now = Utc::now();
        coaching_session_requests::Model {
            id: Id::new_v4(),
            coaching_relationship_id: relationship.id,
            requester_id: relationship.coachee_id,
            requested_start: (now + TimeDelta::days(30)).naive_utc(),
            duration_minutes: 60,
            note: None,
            status: Status::Pending,
            coaching_session_id: None,
            answered_by_user_id: None,
            answered_at: None,
            answer_note: None,
            requester_seen_at: None,
            created_at: now.into(),
            updated_at: now.into(),
        }
    }

    /// Fails unless `sql` takes the pair lock, then locks a request row, then writes `write`
    /// to the requests table, inside one transaction.
    fn assert_locks_pair_then_request(sql: &[String], write: &str) {
        let requests = r#""refactor_platform"."coaching_session_requests""#;
        let lock = sql
            .iter()
            .find(|statement| statement.contains(requests) && statement.ends_with("FOR UPDATE"))
            .expect("a request row is locked");
        assert_in_order(
            sql,
            &[
                "BEGIN",
                "SELECT pg_advisory_xact_lock",
                lock,
                &format!("{write} {requests}"),
                "COMMIT",
            ],
        );
    }

    /// Asking takes the pair lock before it locks the relationship's pending request, and once
    /// it commits tells the members still in the organization, naming no session.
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
            .append_query_results([[replaced.clone()], [withdrawn], [created.clone()]])
            // The coach has left by the time the members are told.
            .append_query_results([members(&[relationship.coachee_id])])
            .into_connection();
        let (event_publisher, events) = recording_publisher();

        ask(
            &db,
            &event_publisher,
            &coachee_permit(relationship.clone()),
            relationship.id,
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

    /// Declining takes the pair lock before it locks the request row, in the transaction that
    /// declines it, and once it commits tells the members, naming no session.
    #[tokio::test]
    async fn decline_locks_the_pair_before_the_request_and_tells_the_members() {
        let relationship = coaching_relationship();
        let request = pending(&relationship);
        let declined = Model {
            status: Status::Declined,
            answered_by_user_id: Some(relationship.coach_id),
            ..request.clone()
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_exec_results([exec_ok()])
            .append_query_results([[relationship.clone()]])
            .append_query_results([[request.clone()], [declined]])
            .append_query_results([both_participants_are_members(&relationship)])
            .into_connection();
        let (event_publisher, events) = recording_publisher();

        decline(
            &db,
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
        assert_locks_pair_then_request(&statements(db), "UPDATE");
    }

    /// Marking seen ends with its commit: it looks up nobody to tell.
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
}
