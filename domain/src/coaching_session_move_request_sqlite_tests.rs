//! Which move requests a reader sees, what lapsing and answering leave behind, and the
//! limits on a request, against a real SQL engine.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, NaiveDate, NaiveDateTime, TimeZone, Utc};
use entity_api::coaching_session_move_request::{self, Model, MAX_NOTE_LEN};
use entity_api::coaching_session_move_requests::{self, Status};
use entity_api::error::EntityApiErrorKind;
use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, Set};

use crate::test_utils::sqlite::fixture::seed_content_free_session;
use crate::test_utils::sqlite::read_back::session_relationship;
use crate::test_utils::sqlite::{
    database, mirror_migration_defaults, seed_coaching_session, seed_user, within_time_limit,
};
use crate::{coaching_sessions, Id};

fn requested_start() -> NaiveDateTime {
    NaiveDate::from_ymd_opt(2026, 12, 30)
        .and_then(|day| day.and_hms_opt(15, 0, 0))
        .expect("valid test time")
}

/// The instant `minute` minutes into 2026-12-01, UTC.
fn minute(minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 1, 9, minute, 0)
        .single()
        .expect("the instant is valid")
}

/// A database with the migration-only unique index on pending requests.
async fn indexed_database() -> DatabaseConnection {
    let db = database().await;
    mirror_migration_defaults(&db).await;
    db
}

/// A request on `session_id` by `requester_id` in `status`, made at `created_at`.
async fn seed_request(
    db: &DatabaseConnection,
    session_id: Id,
    requester_id: Id,
    status: Status,
    created_at: DateTime<Utc>,
) -> Model {
    coaching_session_move_requests::ActiveModel {
        id: Set(Id::new_v4()),
        coaching_session_id: Set(session_id),
        requester_id: Set(requester_id),
        requested_start: Set(requested_start()),
        note: Set(None),
        status: Set(status),
        answered_by_user_id: Set(None),
        answered_at: Set(None),
        requester_seen_at: Set(None),
        created_at: Set(created_at.into()),
        updated_at: Set(created_at.into()),
    }
    .insert(db)
    .await
    .expect("the request is seeded")
}

async fn create(
    db: &DatabaseConnection,
    session_id: Id,
    requester_id: Id,
    note: Option<String>,
) -> Result<Model, entity_api::error::Error> {
    coaching_session_move_request::create(db, session_id, requester_id, requested_start(), note)
        .await
}

/// What `viewer_id` sees on `session_ids`: request id by session.
async fn seen_by(db: &DatabaseConnection, session_ids: &[Id], viewer_id: Id) -> BTreeMap<Id, Id> {
    coaching_session_move_request::find_for_readers(db, session_ids, viewer_id)
        .await
        .expect("the requests read")
        .into_iter()
        .map(|(session_id, request)| (session_id, request.id))
        .collect()
}

/// Every stored request's status, by request id.
async fn statuses(db: &DatabaseConnection) -> BTreeMap<Id, Status> {
    coaching_session_move_requests::Entity::find()
        .all(db)
        .await
        .expect("the requests read")
        .into_iter()
        .map(|request| (request.id, request.status))
        .collect()
}

#[tokio::test]
async fn a_pending_request_shows_to_any_reader() {
    within_time_limit(async {
        let db = database().await;
        let (session_id, requester_id) = seed_coaching_session(&db).await;
        let other_reader = seed_user(&db).await;
        let request = create(&db, session_id, requester_id, None)
            .await
            .expect("the request is made");

        for viewer_id in [requester_id, other_reader] {
            assert_eq!(
                seen_by(&db, &[session_id], viewer_id).await,
                BTreeMap::from([(session_id, request.id)])
            );
        }
    })
    .await;
}

#[tokio::test]
async fn an_unseen_decline_shows_only_to_its_requester() {
    within_time_limit(async {
        let db = database().await;
        let (session_id, requester_id) = seed_coaching_session(&db).await;
        let other_reader = seed_user(&db).await;
        let declined =
            seed_request(&db, session_id, requester_id, Status::Declined, minute(0)).await;

        assert_eq!(
            seen_by(&db, &[session_id], requester_id).await,
            BTreeMap::from([(session_id, declined.id)])
        );
        assert_eq!(
            seen_by(&db, &[session_id], other_reader).await,
            BTreeMap::new()
        );
    })
    .await;
}

#[tokio::test]
async fn a_seen_decline_no_longer_shows() {
    within_time_limit(async {
        let db = database().await;
        let (session_id, requester_id) = seed_coaching_session(&db).await;
        let declined =
            seed_request(&db, session_id, requester_id, Status::Declined, minute(0)).await;

        coaching_session_move_request::mark_seen(&db, declined.id)
            .await
            .expect("the answer is marked seen");

        assert_eq!(
            seen_by(&db, &[session_id], requester_id).await,
            BTreeMap::new()
        );
    })
    .await;
}

#[tokio::test]
async fn marking_seen_keeps_the_first_time_seen() {
    within_time_limit(async {
        let db = database().await;
        let (session_id, requester_id) = seed_coaching_session(&db).await;
        let declined =
            seed_request(&db, session_id, requester_id, Status::Declined, minute(0)).await;
        let read = || async {
            coaching_session_move_requests::Entity::find_by_id(declined.id)
                .one(&db)
                .await
                .expect("the request reads")
                .expect("the request exists")
                .requester_seen_at
        };

        coaching_session_move_request::mark_seen(&db, declined.id)
            .await
            .expect("the answer is marked seen");
        let first = read().await;
        coaching_session_move_request::mark_seen(&db, declined.id)
            .await
            .expect("marking seen again succeeds");

        assert!(first.is_some());
        assert_eq!(read().await, first);
    })
    .await;
}

#[tokio::test]
async fn an_older_decline_hides_behind_a_newer_request_from_its_requester() {
    within_time_limit(async {
        let db = database().await;
        let (session_id, requester_id) = seed_coaching_session(&db).await;
        seed_request(&db, session_id, requester_id, Status::Declined, minute(0)).await;
        seed_request(&db, session_id, requester_id, Status::Withdrawn, minute(5)).await;

        assert_eq!(
            seen_by(&db, &[session_id], requester_id).await,
            BTreeMap::new()
        );
    })
    .await;
}

#[tokio::test]
async fn the_latest_of_several_declines_is_the_one_shown() {
    within_time_limit(async {
        let db = database().await;
        let (session_id, requester_id) = seed_coaching_session(&db).await;
        seed_request(&db, session_id, requester_id, Status::Declined, minute(0)).await;
        let latest = seed_request(&db, session_id, requester_id, Status::Declined, minute(5)).await;

        assert_eq!(
            seen_by(&db, &[session_id], requester_id).await,
            BTreeMap::from([(session_id, latest.id)])
        );
    })
    .await;
}

#[tokio::test]
async fn one_read_answers_for_several_sessions() {
    within_time_limit(async {
        let db = database().await;
        let viewer_id = seed_user(&db).await;
        let (pending_by_other, other_id) = seed_coaching_session(&db).await;
        let (declined_for_viewer, _) = seed_coaching_session(&db).await;
        let (pending_by_viewer, _) = seed_coaching_session(&db).await;
        let (untouched, _) = seed_coaching_session(&db).await;

        let first = seed_request(&db, pending_by_other, other_id, Status::Pending, minute(0)).await;
        let second = seed_request(
            &db,
            declined_for_viewer,
            viewer_id,
            Status::Declined,
            minute(1),
        )
        .await;
        let third = seed_request(
            &db,
            pending_by_viewer,
            viewer_id,
            Status::Pending,
            minute(2),
        )
        .await;

        assert_eq!(
            seen_by(
                &db,
                &[
                    pending_by_other,
                    declined_for_viewer,
                    pending_by_viewer,
                    untouched
                ],
                viewer_id
            )
            .await,
            BTreeMap::from([
                (pending_by_other, first.id),
                (declined_for_viewer, second.id),
                (pending_by_viewer, third.id),
            ])
        );
    })
    .await;
}

#[tokio::test]
async fn lapsing_by_session_changes_only_the_named_sessions_pending_requests() {
    within_time_limit(async {
        let db = database().await;
        let (first, user_id) = seed_coaching_session(&db).await;
        let (second, _) = seed_coaching_session(&db).await;
        let (other, _) = seed_coaching_session(&db).await;
        let declined = seed_request(&db, first, user_id, Status::Declined, minute(0)).await;
        let first_pending = seed_request(&db, first, user_id, Status::Pending, minute(1)).await;
        let second_pending = seed_request(&db, second, user_id, Status::Pending, minute(1)).await;
        let other_pending = seed_request(&db, other, user_id, Status::Pending, minute(1)).await;

        let lapsed =
            coaching_session_move_request::lapse_pending_for_sessions(&db, &[first, second])
                .await
                .expect("the requests lapse");

        assert_eq!(
            lapsed
                .iter()
                .map(|request| (request.id, request.status))
                .collect::<BTreeMap<_, _>>(),
            BTreeMap::from([
                (first_pending.id, Status::Lapsed),
                (second_pending.id, Status::Lapsed),
            ])
        );
        assert_eq!(
            statuses(&db).await,
            BTreeMap::from([
                (declined.id, Status::Declined),
                (first_pending.id, Status::Lapsed),
                (second_pending.id, Status::Lapsed),
                (other_pending.id, Status::Pending),
            ])
        );
    })
    .await;
}

#[tokio::test]
async fn lapsing_by_relationship_changes_only_its_sessions_pending_requests() {
    within_time_limit(async {
        let db = database().await;
        let (first, user_id) = seed_coaching_session(&db).await;
        let relationship_id = session_relationship(&db, first)
            .await
            .expect("the session exists");
        let second = seed_content_free_session(&db, relationship_id).await;
        let (other, _) = seed_coaching_session(&db).await;
        let first_pending = seed_request(&db, first, user_id, Status::Pending, minute(0)).await;
        let second_pending = seed_request(&db, second, user_id, Status::Pending, minute(0)).await;
        let other_pending = seed_request(&db, other, user_id, Status::Pending, minute(0)).await;

        let lapsed =
            coaching_session_move_request::lapse_pending_for_relationship(&db, relationship_id)
                .await
                .expect("the requests lapse");

        assert_eq!(
            lapsed
                .iter()
                .map(|request| request.id)
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([first_pending.id, second_pending.id])
        );
        assert_eq!(
            statuses(&db).await,
            BTreeMap::from([
                (first_pending.id, Status::Lapsed),
                (second_pending.id, Status::Lapsed),
                (other_pending.id, Status::Pending),
            ])
        );
    })
    .await;
}

#[tokio::test]
async fn answering_records_who_and_when_and_withdrawing_does_not() {
    within_time_limit(async {
        let db = database().await;
        let (first, user_id) = seed_coaching_session(&db).await;
        let (second, _) = seed_coaching_session(&db).await;
        let to_decline = seed_request(&db, first, user_id, Status::Pending, minute(0)).await;
        let to_withdraw = seed_request(&db, second, user_id, Status::Pending, minute(0)).await;
        let read = |id: Id| {
            let db = &db;
            async move {
                coaching_session_move_requests::Entity::find_by_id(id)
                    .one(db)
                    .await
                    .expect("the request reads")
                    .expect("the request exists")
            }
        };
        let (decline_id, withdraw_id) = (to_decline.id, to_withdraw.id);

        coaching_session_move_request::set_status(&db, to_decline, Status::Declined, Some(user_id))
            .await
            .expect("the request is declined");
        coaching_session_move_request::set_status(&db, to_withdraw, Status::Withdrawn, None)
            .await
            .expect("the request is withdrawn");

        let declined = read(decline_id).await;
        assert_eq!(declined.status, Status::Declined);
        assert_eq!(declined.answered_by_user_id, Some(user_id));
        assert!(declined.answered_at.is_some());

        let withdrawn = read(withdraw_id).await;
        assert_eq!(withdrawn.status, Status::Withdrawn);
        assert_eq!(withdrawn.answered_by_user_id, None);
        assert_eq!(withdrawn.answered_at, None);
    })
    .await;
}

#[tokio::test]
async fn a_second_pending_request_on_one_session_is_refused() {
    within_time_limit(async {
        let db = indexed_database().await;
        let (session_id, requester_id) = seed_coaching_session(&db).await;
        let first = create(&db, session_id, requester_id, None)
            .await
            .expect("the first request is made");

        assert!(create(&db, session_id, requester_id, None).await.is_err());
        assert_eq!(
            statuses(&db).await,
            BTreeMap::from([(first.id, Status::Pending)])
        );
    })
    .await;
}

#[tokio::test]
async fn a_note_may_be_500_characters_but_not_501() {
    within_time_limit(async {
        let db = database().await;
        let (session_id, requester_id) = seed_coaching_session(&db).await;
        let (other_session, _) = seed_coaching_session(&db).await;

        let refused = create(
            &db,
            other_session,
            requester_id,
            Some("é".repeat(MAX_NOTE_LEN + 1)),
        )
        .await
        .expect_err("a 501-character note is refused");
        assert_eq!(
            refused.error_kind,
            EntityApiErrorKind::TextTooLong {
                field: "note",
                max: 500,
                actual: 501,
            }
        );

        let at_cap = "é".repeat(MAX_NOTE_LEN);
        let accepted = create(&db, session_id, requester_id, Some(at_cap.clone()))
            .await
            .expect("a 500-character note is accepted");
        let stored = coaching_session_move_requests::Entity::find()
            .all(&db)
            .await
            .expect("the requests read");
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].id, accepted.id);
        assert_eq!(stored[0].note, Some(at_cap));
    })
    .await;
}

#[tokio::test]
async fn deleting_a_session_deletes_its_requests() {
    within_time_limit(async {
        let db = database().await;
        let (session_id, requester_id) = seed_coaching_session(&db).await;
        let (other_session, _) = seed_coaching_session(&db).await;
        seed_request(&db, session_id, requester_id, Status::Declined, minute(0)).await;
        seed_request(&db, session_id, requester_id, Status::Pending, minute(1)).await;
        let kept = seed_request(&db, other_session, requester_id, Status::Pending, minute(1)).await;

        coaching_sessions::Entity::delete_by_id(session_id)
            .exec(&db)
            .await
            .expect("the session deletes");

        assert_eq!(
            statuses(&db).await,
            BTreeMap::from([(kept.id, Status::Pending)])
        );
    })
    .await;
}
