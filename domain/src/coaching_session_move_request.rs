//! Asking to move a coaching session to a new start, and answering the request.
//!
//! A participant whose seat can't schedule asks with a [`MovePermit`]; one who can accepts or
//! declines with a [`SchedulingPermit`]. A request changes the start only, never the length.
//! Any write that moves a session settles its pending request through [`settle_on_move`].
//! Each write locks the session row before the request row, and tells the relationship's
//! members once it commits.

use std::collections::HashMap;

use chrono::{NaiveDateTime, TimeDelta, Utc};
use entity_api::coaching_session_move_request::{self as move_request, Lapse, Pending};
use entity_api::{coaching_relationship, coaching_session, mutate, user};
use sea_orm::{ConnectionTrait, DatabaseConnection, DatabaseTransaction, TransactionTrait};
use service::config::Config;

use crate::coaching_relationship::{ensure_permits, participant_not_a_member};
use crate::coaching_relationship_kind::Seat;
use crate::coaching_relationships::{MovePermit, SchedulingPermit};
use crate::coaching_session::{publish_session_changed, update_locked, SessionDate};
use crate::emails::MoveRequestNotice;
use crate::error::{reason, Error};
use crate::events::EventPublisher;
use crate::{coaching_sessions, users, Id};

pub use entity_api::coaching_session_move_request::{find_shown_to, Model, MAX_NOTE_LEN};

/// Records `permit`'s user asking to move `session` to `requested_start`, truncated to the
/// minute like every session start, replacing their pending request on it, if any, which
/// becomes `withdrawn`. A blank `note` is stored as null.
///
/// Refuses: a permit for another relationship, or one that no longer holds once the
/// relationship is locked (403); a session that has started (409 `session_started`); a coach
/// no longer in the organization (409 `participant_not_a_member`); a start that has passed
/// (422 `requested_start_in_past`) or is the session's own (422 `requested_start_unchanged`);
/// a session closer than the coach's notice (409 `inside_notice_period`, with `notice_hours`);
/// a note over [`MAX_NOTE_LEN`] characters (422).
pub async fn ask(
    db: &DatabaseConnection,
    event_publisher: &EventPublisher,
    permit: &MovePermit,
    session: &coaching_sessions::Model,
    requested_start: NaiveDateTime,
    note: Option<String>,
) -> Result<Model, Error> {
    let requested_start = SessionDate::new(requested_start)?.into_inner();
    ensure_permits(permit, session.coaching_relationship_id)?;
    let txn = db.begin().await.map_err(entity_api::error::Error::from)?;
    // The pair lock a kind switch holds, so a switch in flight lands before the recheck.
    let relationship = coaching_relationship::find_locked(&txn, permit.relationship()).await?;
    let locked = coaching_session::find_by_id_for_update(&txn, session.id).await?;
    let requester = user::find_by_id(&txn, permit.user_id()).await?;
    MovePermit::verify(relationship.clone(), &requester).ok_or_else(Error::forbidden)?;
    let now = Utc::now().naive_utc();
    ensure_not_started(&locked, now)?;
    // Only the coach can answer, so they must still be in the organization.
    let coach_id = relationship.participant(Seat::CoachId);
    if !coaching_relationship::notify_member_ids(&txn, &relationship)
        .await?
        .contains(&coach_id)
    {
        return Err(participant_not_a_member(&relationship, Seat::CoachId));
    }
    ensure_requested_start(&locked, requested_start, now)?;
    let coach = user::find_by_id_without_roles(&txn, coach_id).await?;
    ensure_outside_notice(&locked, coach.reschedule_notice_hours, now)?;
    for replaced in move_request::find_pending_for_update(&txn, &[locked.id]).await? {
        move_request::withdraw(&txn, replaced).await?;
    }
    let request = move_request::create(&txn, &locked, requester.id, requested_start, note).await?;
    txn.commit().await.map_err(entity_api::error::Error::from)?;
    publish_session_changed(db, event_publisher, &relationship, &locked).await;
    Ok(request)
}

/// Takes back `caller`'s pending request `request_id` on `session`, even inside the notice
/// period.
///
/// Refuses: a request of another session (404); a caller who didn't make it (403); a request
/// no longer pending (409 `move_request_not_pending`); a session that has started (409
/// `session_started`).
pub async fn withdraw(
    db: &DatabaseConnection,
    event_publisher: &EventPublisher,
    caller: &users::Model,
    session: &coaching_sessions::Model,
    request_id: Id,
) -> Result<Model, Error> {
    let txn = db.begin().await.map_err(entity_api::error::Error::from)?;
    let (locked, request) = lock_request(&txn, session.id, request_id).await?;
    ensure_requester(&request, caller)?;
    let request = ensure_open(&locked, request, Utc::now().naive_utc())?;
    let relationship =
        coaching_relationship::find_by_id(&txn, locked.coaching_relationship_id).await?;
    let withdrawn = move_request::withdraw(&txn, request).await?;
    txn.commit().await.map_err(entity_api::error::Error::from)?;
    publish_session_changed(db, event_publisher, &relationship, &locked).await;
    Ok(withdrawn)
}

/// Moves `session` to the start request `request_id` asks for, keeping its length, as
/// `permit`'s user would move it themselves: the participants are emailed once the change
/// settles. The move marks the request `accepted`.
///
/// Refuses: a permit for another relationship (403); a request of another session (404); a
/// request no longer pending (409 `move_request_not_pending`); a session that has started (409
/// `session_started`); a requested start that has passed (409 `requested_time_passed`); a
/// participant no longer in the organization (409 `participant_not_a_member`).
pub async fn accept(
    db: &DatabaseConnection,
    event_publisher: &EventPublisher,
    permit: &SchedulingPermit,
    session: &coaching_sessions::Model,
    request_id: Id,
) -> Result<Model, Error> {
    ensure_permits(permit, session.coaching_relationship_id)?;
    let txn = db.begin().await.map_err(entity_api::error::Error::from)?;
    let (locked, request) = lock_request(&txn, session.id, request_id).await?;
    let now = Utc::now().naive_utc();
    let request = ensure_open(&locked, request, now)?;
    ensure_requested_time_ahead(&request, now)?;
    // The move itself accepts the request, through `settle_on_move`.
    let moved = update_locked(
        &txn,
        locked,
        Some(permit.user_id()),
        mutate::UpdateMap::set("date", request.requested_start.into()),
    )
    .await?;
    let accepted = move_request::find_by_id_for_update(&txn, request.id).await?;
    txn.commit().await.map_err(entity_api::error::Error::from)?;
    publish_session_changed(db, event_publisher, permit.relationship(), &moved).await;
    Ok(accepted)
}

/// Turns down request `request_id` on `session`, which stays where it is, with `note` for the
/// requester. A blank `note` is stored as null. The requester is emailed the decline while
/// they are still in the organization.
///
/// Refuses: a permit for another relationship (403); a request of another session (404); a
/// request no longer pending (409 `move_request_not_pending`); a session that has started (409
/// `session_started`); a note over [`MAX_NOTE_LEN`] characters (422).
pub async fn decline(
    db: &DatabaseConnection,
    config: &Config,
    event_publisher: &EventPublisher,
    permit: &SchedulingPermit,
    session: &coaching_sessions::Model,
    request_id: Id,
    note: Option<String>,
) -> Result<Model, Error> {
    ensure_permits(permit, session.coaching_relationship_id)?;
    let notice = MoveRequestNotice::of(db, config, permit.relationship()).await;
    let txn = db.begin().await.map_err(entity_api::error::Error::from)?;
    let (locked, request) = lock_request(&txn, session.id, request_id).await?;
    let request = ensure_open(&locked, request, Utc::now().naive_utc())?;
    let declined = move_request::decline(&txn, request, permit.user_id(), note).await?;
    MoveRequestNotice::enqueue_declined(notice.as_ref(), &txn, &locked, &declined).await?;
    txn.commit().await.map_err(entity_api::error::Error::from)?;
    publish_session_changed(db, event_publisher, permit.relationship(), &locked).await;
    Ok(declined)
}

/// Records that `caller` saw how their request `request_id` on `session` ended, keeping the
/// first time; changes nothing unless it was accepted, declined or lapsed. Nobody else's page
/// changes, so nobody is told.
///
/// Refuses: a request of another session (404); a caller who didn't make it (403).
pub async fn mark_seen(
    db: &DatabaseConnection,
    caller: &users::Model,
    session: &coaching_sessions::Model,
    request_id: Id,
) -> Result<(), Error> {
    let txn = db.begin().await.map_err(entity_api::error::Error::from)?;
    let (_, request) = lock_request(&txn, session.id, request_id).await?;
    ensure_requester(&request, caller)?;
    move_request::mark_seen(&txn, request.id).await?;
    txn.commit().await.map_err(entity_api::error::Error::from)?;
    Ok(())
}

/// A session as it stood before a write that holds its row lock, and its start after.
pub(crate) struct Moved<'a> {
    pub before: &'a coaching_sessions::Model,
    pub to: NaiveDateTime,
}

/// Settles on `txn` the pending request of each of `moved`. A session that moved to the start
/// its request asks for has it `accepted` by `actor`, even if it had started, since the move
/// may be an accept whose session started while it ran. Otherwise a session that had started
/// lapses its request silently, since nobody could answer it any more, and one still upcoming
/// has it lapsed and told to its requester. A session whose start stayed put keeps its request.
pub(crate) async fn settle_on_move(
    txn: &impl ConnectionTrait,
    moved: &[Moved<'_>],
    actor: Option<Id>,
) -> Result<(), Error> {
    let now = Utc::now().naive_utc();
    let sessions: HashMap<Id, &Moved> = moved
        .iter()
        .filter(|session| session.before.date != session.to)
        .map(|session| (session.before.id, session))
        .collect();
    let session_ids: Vec<Id> = sessions.keys().copied().collect();
    let (met, missed): (Vec<Pending>, Vec<Pending>) =
        move_request::find_pending_for_update(txn, &session_ids)
            .await?
            .into_iter()
            .partition(|request| {
                sessions
                    .get(&request.coaching_session_id)
                    .is_some_and(|session| session.to == request.requested_start)
            });
    move_request::accept_all(txn, met, actor).await?;
    let (started, upcoming): (Vec<Pending>, Vec<Pending>) =
        missed.into_iter().partition(|request| {
            sessions
                .get(&request.coaching_session_id)
                .is_some_and(|session| session.before.has_started(now))
        });
    move_request::lapse(txn, started, Lapse::Silent).await?;
    move_request::lapse(txn, upcoming, Lapse::Told).await?;
    Ok(())
}

/// Session `session_id` and its request `request_id`, each row locked on `txn`, the session's
/// first. A request of another session is a 404, so nothing acts on it through this session.
async fn lock_request(
    txn: &DatabaseTransaction,
    session_id: Id,
    request_id: Id,
) -> Result<(coaching_sessions::Model, Model), Error> {
    let session = coaching_session::find_by_id_for_update(txn, session_id).await?;
    let request = move_request::find_by_id_for_update(txn, request_id).await?;
    (request.coaching_session_id == session_id)
        .then_some((session, request))
        .ok_or_else(Error::not_found)
}

/// Refuses (403) anyone but who made `request`.
fn ensure_requester(request: &Model, caller: &users::Model) -> Result<(), Error> {
    (request.requester_id == caller.id)
        .then_some(())
        .ok_or_else(Error::forbidden)
}

/// `request` as pending, refusing (409) one that has already ended, then a session that has
/// started by `now`.
fn ensure_open(
    session: &coaching_sessions::Model,
    request: Model,
    now: NaiveDateTime,
) -> Result<Pending, Error> {
    let request = Pending::verify(request).map_err(|status| {
        Error::conflict_because(
            reason::MOVE_REQUEST_NOT_PENDING,
            "This request has already been answered, withdrawn or overtaken.",
            serde_json::json!({ "status": status }),
        )
    })?;
    ensure_not_started(session, now)?;
    Ok(request)
}

/// Refuses (409) a session that has started by `now`.
fn ensure_not_started(session: &coaching_sessions::Model, now: NaiveDateTime) -> Result<(), Error> {
    if session.has_started(now) {
        return Err(Error::conflict_because(
            reason::SESSION_STARTED,
            "This session has already started.",
            serde_json::json!({}),
        ));
    }
    Ok(())
}

/// Refuses (409) a request whose requested start has passed by `now`.
fn ensure_requested_time_ahead(request: &Model, now: NaiveDateTime) -> Result<(), Error> {
    if request.requested_start <= now {
        return Err(Error::conflict_because(
            reason::REQUESTED_TIME_PASSED,
            "The time this request asks for has passed.",
            serde_json::json!({}),
        ));
    }
    Ok(())
}

/// Refuses (422) a requested start that has passed by `now` or is `session`'s own.
fn ensure_requested_start(
    session: &coaching_sessions::Model,
    requested_start: NaiveDateTime,
    now: NaiveDateTime,
) -> Result<(), Error> {
    if requested_start <= now {
        return Err(Error::invalid_because(
            reason::REQUESTED_START_IN_PAST,
            "The requested start has already passed.",
        ));
    }
    if requested_start == session.date {
        return Err(Error::invalid_because(
            reason::REQUESTED_START_UNCHANGED,
            "The requested start is when the session already starts.",
        ));
    }
    Ok(())
}

/// Refuses (409) a session starting within `notice_hours` of `now`, the coach's notice.
fn ensure_outside_notice(
    session: &coaching_sessions::Model,
    notice_hours: i16,
    now: NaiveDateTime,
) -> Result<(), Error> {
    if now + TimeDelta::hours(notice_hours.into()) > session.date {
        return Err(Error::conflict_because(
            reason::INSIDE_NOTICE_PERIOD,
            format!("Sessions can't be asked to move within {notice_hours} hours of their start."),
            serde_json::json!({ "notice_hours": notice_hours }),
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "coaching_session_move_request_sqlite_tests.rs"]
mod sqlite_tests;

#[cfg(test)]
#[cfg(feature = "mock")]
mod tests {
    use sea_orm::{DatabaseBackend, MockDatabase};

    use super::*;
    use crate::coaching_relationships;
    use crate::coaching_session_move_requests::Status;
    use crate::test_utils::coaching_session_move_request::pending;
    use crate::test_utils::config::composing;
    use crate::test_utils::mock::{
        both_participants_are_members, coaching_relationship, exec_ok, organization, session_in,
        statements, user_with_email,
    };
    use crate::test_utils::proof::coach_permit;

    /// Accepting locks the session row before the request row, in the transaction that moves
    /// the session, so it waits behind any other write to the session.
    #[tokio::test]
    async fn accept_locks_the_session_before_the_request_in_one_transaction() {
        let now = Utc::now();
        let relationship = coaching_relationship();
        let session = coaching_sessions::Model {
            date: (now + TimeDelta::days(7)).naive_utc(),
            ..session_in(Id::new_v4(), relationship.id)
        };
        let request = pending(
            &session,
            relationship.coachee_id,
            session.date + TimeDelta::hours(2),
        );
        let moved = coaching_sessions::Model {
            date: request.requested_start,
            ..session.clone()
        };
        let bumped = coaching_sessions::Model {
            ical_sequence: moved.ical_sequence + 1,
            ..moved.clone()
        };
        let accepted = Model {
            status: Status::Accepted,
            answered_by_user_id: Some(relationship.coach_id),
            ..request.clone()
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![session.clone()]])
            .append_query_results(vec![vec![request.clone()]])
            .append_query_results(vec![vec![relationship.clone()]])
            .append_query_results([both_participants_are_members(&relationship)])
            .append_query_results(vec![vec![moved]])
            .append_query_results(vec![vec![bumped]])
            .append_query_results(vec![vec![request.clone()]])
            .append_query_results(vec![vec![accepted.clone()]])
            .append_query_results(vec![vec![accepted]])
            .append_query_results([both_participants_are_members(&relationship)])
            // record_change's upsert and undo check
            .append_exec_results(vec![exec_ok(), exec_ok()])
            .into_connection();

        accept(
            &db,
            &EventPublisher::new(),
            &coach_permit(relationship),
            &session,
            request.id,
        )
        .await
        .expect("the request is accepted");

        let log = db.into_transaction_log();
        let locks = |sql: &str, table: &str| {
            sql.split(" WHERE ").next().is_some_and(|select| {
                select.ends_with(&format!(r#"FROM "refactor_platform"."{table}""#))
            }) && sql.ends_with("FOR UPDATE")
        };
        let txn = log
            .iter()
            .map(|txn| {
                txn.statements()
                    .iter()
                    .map(|statement| statement.sql.clone())
                    .collect::<Vec<_>>()
            })
            .find(|sql| sql.iter().any(|sql| locks(sql, "coaching_sessions")))
            .expect("a transaction locks the session");
        let at = |table: &str| {
            txn.iter()
                .position(|sql| locks(sql, table))
                .unwrap_or_else(|| panic!("no lock on {table}: {txn:?}"))
        };
        assert_eq!(txn.first().map(String::as_str), Some("BEGIN"), "{txn:?}");
        assert_eq!(txn.last().map(String::as_str), Some("COMMIT"), "{txn:?}");
        assert_eq!(at("coaching_sessions"), 1, "{txn:?}");
        assert_eq!(at("coaching_session_move_requests"), 2, "{txn:?}");
        assert!(
            txn.iter().any(|sql| sql
                .starts_with(r#"UPDATE "refactor_platform"."coaching_session_move_requests""#)),
            "the request is settled in the same transaction: {txn:?}"
        );
    }

    /// Declining writes the requester's email after the decline, taking the outbox's
    /// conversation lock last before COMMIT.
    #[tokio::test]
    async fn decline_writes_the_email_after_the_decline_in_its_transaction() {
        let (coach, coachee) = (
            user_with_email("coach@example.com"),
            user_with_email("coachee@example.com"),
        );
        let relationship = coaching_relationships::Model {
            coach_id: coach.id,
            coachee_id: coachee.id,
            ..coaching_relationship()
        };
        let session = coaching_sessions::Model {
            date: (Utc::now() + TimeDelta::days(7)).naive_utc(),
            ..session_in(Id::new_v4(), relationship.id)
        };
        let request = pending(&session, coachee.id, session.date + TimeDelta::hours(2));
        let declined = Model {
            status: Status::Declined,
            answered_by_user_id: Some(coach.id),
            ..request.clone()
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[coach], [coachee]])
            .append_query_results([[organization(relationship.organization_id)]])
            .append_query_results([both_participants_are_members(&relationship)])
            .append_query_results([[session.clone()]])
            .append_query_results([[request.clone()], [declined]])
            .append_query_results([both_participants_are_members(&relationship)])
            .append_exec_results((0..4).map(|_| exec_ok()))
            .into_connection();

        decline(
            &db,
            &composing(),
            &EventPublisher::new(),
            &coach_permit(relationship),
            &session,
            request.id,
            None,
        )
        .await
        .expect("the request is declined");

        let sql = statements(db);
        let at = |needle: &str| {
            sql.iter()
                .position(|statement| statement.starts_with(needle))
                .unwrap_or_else(|| panic!("no {needle}: {sql:?}"))
        };
        let order = [
            at("BEGIN"),
            at(r#"UPDATE "refactor_platform"."coaching_session_move_requests""#),
            at("SELECT pg_advisory_xact_lock"),
            at(r#"INSERT INTO "refactor_platform"."email_outbox""#),
            at("COMMIT"),
        ];
        assert!(order.is_sorted(), "{order:?}: {sql:?}");
    }
}
