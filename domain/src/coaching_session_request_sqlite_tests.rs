//! What session request writes leave behind and which requests a reader is shown, against a
//! real SQL engine.

use chrono::{DateTime, NaiveDateTime, TimeDelta, Utc};
use entity_api::coaching_session_request::{self, Model, Pending, SessionRequest};
use entity_api::error::{EntityApiErrorKind, Error};
use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, Set};

use crate::coaching_relationships::Visibility;
use crate::coaching_session_requests;
use crate::duration::Duration;
use crate::requests::Status;
use crate::test_utils::sqlite::fixture::{
    remove_roles, seed_content_free_session, seed_relationship,
};
use crate::test_utils::sqlite::{
    a_month_ahead, member_of, minute, mirrored_database, seed_membership, seed_organization,
    seed_user, within_time_limit,
};
use crate::{coaching_sessions, Id};

/// A coaching relationship in its own organization, both participants members of it.
struct Pair {
    organization_id: Id,
    coach: Id,
    coachee: Id,
    relationship_id: Id,
}

/// A new organization in which a new coach coaches `coachee`, both members.
async fn pair_for(db: &DatabaseConnection, coachee: Id) -> Pair {
    let organization_id = seed_organization(db).await;
    let coach = seed_user(db).await;
    for user in [coach, coachee] {
        seed_membership(db, user, organization_id).await;
    }
    Pair {
        organization_id,
        coach,
        coachee,
        relationship_id: seed_relationship(db, organization_id, coach, coachee).await,
    }
}

/// A new pair of new people.
async fn pair(db: &DatabaseConnection) -> Pair {
    let coachee = seed_user(db).await;
    pair_for(db, coachee).await
}

/// A request in `relationship_id` by `requester_id` for `requested_start`, in `status`, made at
/// `created_at`, not yet seen.
async fn seed_request(
    db: &DatabaseConnection,
    relationship_id: Id,
    requester_id: Id,
    status: Status,
    requested_start: NaiveDateTime,
    created_at: DateTime<Utc>,
) -> Model {
    coaching_session_requests::ActiveModel {
        id: Set(Id::new_v4()),
        coaching_relationship_id: Set(relationship_id),
        requester_id: Set(requester_id),
        requested_start: Set(requested_start),
        duration_minutes: Set(60),
        note: Set(None),
        status: Set(status),
        coaching_session_id: Set(None),
        answered_by_user_id: Set(None),
        answered_at: Set(None),
        answer_note: Set(None),
        requester_seen_at: Set(None),
        created_at: Set(created_at.into()),
        updated_at: Set(created_at.into()),
    }
    .insert(db)
    .await
    .expect("the request is seeded")
}

/// `pair`'s coachee's request for a start ahead, in `status`.
async fn request_in(db: &DatabaseConnection, pair: &Pair, status: Status) -> Model {
    seed_request(
        db,
        pair.relationship_id,
        pair.coachee,
        status,
        a_month_ahead(),
        Utc::now(),
    )
    .await
}

/// `pair`'s coachee's pending request through `create`.
async fn create(db: &DatabaseConnection, pair: &Pair) -> Result<Model, Error> {
    coaching_session_request::create(
        db,
        pair.relationship_id,
        pair.coachee,
        a_month_ahead(),
        Duration::default(),
        None,
    )
    .await
}

/// `request`, which must be pending, as a [`Pending`].
fn pending(request: Model) -> Pending {
    Pending::verify(request).expect("the request is pending")
}

/// The stored request `id`.
async fn read(db: &DatabaseConnection, id: Id) -> Model {
    coaching_session_requests::Entity::find_by_id(id)
        .one(db)
        .await
        .expect("the request reads")
        .expect("the request exists")
}

/// The ids of the requests `viewer` is shown now, in `organization_id` when given, in order.
async fn shown(
    db: &DatabaseConnection,
    viewer: &Visibility,
    organization_id: Option<Id>,
) -> Vec<Id> {
    shown_views(db, viewer, organization_id)
        .await
        .into_iter()
        .map(|request| request.id)
        .collect()
}

/// The requests `viewer` is shown now, in `organization_id` when given, in order.
async fn shown_views(
    db: &DatabaseConnection,
    viewer: &Visibility,
    organization_id: Option<Id>,
) -> Vec<SessionRequest> {
    coaching_session_request::find_shown_to(db, viewer, organization_id, Utc::now().naive_utc())
        .await
        .expect("the requests read")
}

#[tokio::test]
async fn a_relationship_holds_one_pending_request_until_it_ends() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        let first = create(&db, &p).await.expect("the first request is made");

        assert!(
            create(&db, &p).await.is_err(),
            "a second pending is refused"
        );

        coaching_session_request::withdraw(&db, pending(first))
            .await
            .expect("the first request is withdrawn");
        create(&db, &p)
            .await
            .expect("a request is made once the first ended");
    })
    .await
}

#[tokio::test]
async fn each_ending_write_ends_only_a_pending_request() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        let session_id = seed_content_free_session(&db, p.relationship_id).await;

        for expected in [
            Status::Withdrawn,
            Status::Accepted,
            Status::Lapsed,
            Status::Declined,
        ] {
            let request = create(&db, &p).await.expect("the request is made");
            let end = |request: Pending| {
                let db = &db;
                async move {
                    match expected {
                        Status::Withdrawn => coaching_session_request::withdraw(db, request).await,
                        Status::Accepted => {
                            coaching_session_request::accept(db, request, p.coach, session_id).await
                        }
                        Status::Lapsed => {
                            coaching_session_request::lapse_scheduled(
                                db, request, p.coach, session_id,
                            )
                            .await
                        }
                        _ => coaching_session_request::decline(db, request, p.coach, None).await,
                    }
                }
            };

            end(pending(request.clone()))
                .await
                .expect("the pending request ends");
            let ended = read(&db, request.id).await;
            let again = end(pending(request.clone())).await;

            assert_eq!(ended.status, expected);
            assert!(
                matches!(
                    again.map(drop).map_err(|err| err.error_kind),
                    Err(EntityApiErrorKind::RecordNotFound)
                ),
                "{expected:?} twice"
            );
            assert_eq!(read(&db, request.id).await, ended, "{expected:?} twice");
            let settled_by_session = matches!(expected, Status::Accepted | Status::Lapsed);
            assert_eq!(
                ended.coaching_session_id,
                settled_by_session.then_some(session_id),
                "{expected:?}"
            );
        }
    })
    .await
}

#[tokio::test]
async fn a_kind_switch_silently_lapses_only_its_relationships_pending_request() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let (switched, other) = (pair(&db).await, pair(&db).await);
        let declined = request_in(&db, &switched, Status::Declined).await;
        let open = request_in(&db, &switched, Status::Pending).await;
        let elsewhere = request_in(&db, &other, Status::Pending).await;

        let lapsed =
            coaching_session_request::lapse_pending_for_relationship(&db, switched.relationship_id)
                .await
                .expect("the pending request lapses");

        assert_eq!(
            lapsed.iter().map(|request| request.id).collect::<Vec<_>>(),
            vec![open.id]
        );
        let open = read(&db, open.id).await;
        assert_eq!(open.status, Status::Lapsed);
        assert!(open.requester_seen_at.is_some(), "a silent lapse is seen");
        assert_eq!(read(&db, declined.id).await.status, Status::Declined);
        assert_eq!(read(&db, elsewhere.id).await.status, Status::Pending);
    })
    .await
}

#[tokio::test]
async fn mark_seen_stamps_a_told_ending_once() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        let earlier: DateTime<Utc> = minute(0);

        for status in [Status::Pending, Status::Withdrawn] {
            let request = request_in(&db, &p, status).await;
            coaching_session_request::mark_seen(&db, request.id)
                .await
                .expect("the mark runs");
            assert_eq!(
                read(&db, request.id).await.requester_seen_at,
                None,
                "{status:?}"
            );
        }

        for status in Status::TOLD_TO_REQUESTER {
            let request = request_in(&db, &p, status).await;
            coaching_session_request::mark_seen(&db, request.id)
                .await
                .expect("the request is marked seen");
            assert!(
                read(&db, request.id).await.requester_seen_at.is_some(),
                "{status:?}"
            );

            coaching_session_requests::ActiveModel {
                id: Set(request.id),
                requester_seen_at: Set(Some(earlier.into())),
                ..Default::default()
            }
            .update(&db)
            .await
            .expect("the first sighting moves back");
            coaching_session_request::mark_seen(&db, request.id)
                .await
                .expect("the mark runs again");
            assert_eq!(
                read(&db, request.id).await.requester_seen_at,
                Some(earlier.into()),
                "{status:?} keeps the first time seen"
            );
        }
    })
    .await
}

#[tokio::test]
async fn a_pending_request_ahead_is_shown_to_both_sides_until_its_start_passes() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let (open, passed) = (pair(&db).await, pair(&db).await);
        let request = request_in(&db, &open, Status::Pending).await;
        seed_request(
            &db,
            passed.relationship_id,
            passed.coachee,
            Status::Pending,
            (Utc::now() - TimeDelta::minutes(1)).naive_utc(),
            Utc::now(),
        )
        .await;

        for user in [open.coach, open.coachee] {
            assert_eq!(
                shown(&db, &member_of(user, &[open.organization_id]), None).await,
                vec![request.id]
            );
        }
        for user in [passed.coach, passed.coachee] {
            assert!(
                shown(&db, &member_of(user, &[passed.organization_id]), None)
                    .await
                    .is_empty(),
                "a passed start is not shown"
            );
        }
    })
    .await
}

#[tokio::test]
async fn a_requester_is_shown_their_own_unseen_endings_only() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        let coachee = member_of(p.coachee, &[p.organization_id]);
        let coach = member_of(p.coach, &[p.organization_id]);
        let mut endings = Vec::new();
        for status in Status::TOLD_TO_REQUESTER {
            endings.push(request_in(&db, &p, status).await.id);
        }
        request_in(&db, &p, Status::Withdrawn).await;

        assert_eq!(shown(&db, &coachee, None).await, endings);
        assert!(
            shown(&db, &coach, None).await.is_empty(),
            "another requester's endings are not shown"
        );

        for id in &endings {
            coaching_session_request::mark_seen(&db, *id)
                .await
                .expect("the ending is marked seen");
        }
        assert!(
            shown(&db, &coachee, None).await.is_empty(),
            "a seen ending is not shown"
        );
    })
    .await
}

#[tokio::test]
async fn a_relationship_in_an_organization_the_caller_left_is_not_shown() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let stayed = pair(&db).await;
        let left = pair_for(&db, stayed.coachee).await;
        let kept = request_in(&db, &stayed, Status::Pending).await;
        request_in(&db, &left, Status::Pending).await;
        remove_roles(&db, stayed.coachee, left.organization_id).await;

        assert_eq!(
            shown(
                &db,
                &member_of(stayed.coachee, &[stayed.organization_id]),
                None
            )
            .await,
            vec![kept.id]
        );
    })
    .await
}

#[tokio::test]
async fn the_organization_filter_narrows_and_each_row_carries_its_relationships_organization() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let first = pair(&db).await;
        let second = pair_for(&db, first.coachee).await;
        let in_first = request_in(&db, &first, Status::Pending).await;
        let in_second = request_in(&db, &second, Status::Pending).await;
        let coachee = member_of(
            first.coachee,
            &[first.organization_id, second.organization_id],
        );

        let narrowed = shown_views(&db, &coachee, Some(second.organization_id)).await;
        assert_eq!(
            narrowed
                .iter()
                .map(|request| (request.id, request.organization_id))
                .collect::<Vec<_>>(),
            vec![(in_second.id, second.organization_id)]
        );
        let everywhere = shown_views(&db, &coachee, None).await;
        assert_eq!(
            everywhere
                .iter()
                .map(|request| (request.id, request.organization_id))
                .collect::<Vec<_>>(),
            vec![
                (in_first.id, first.organization_id),
                (in_second.id, second.organization_id)
            ]
        );
    })
    .await
}

#[tokio::test]
async fn requests_are_shown_oldest_first() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let coachee = seed_user(&db).await;
        let mut pairs = Vec::new();
        for _ in 0..3 {
            pairs.push(pair_for(&db, coachee).await);
        }
        let mut ids = Vec::new();
        for (p, made_at) in pairs.iter().zip([minute(2), minute(0), minute(1)]) {
            ids.push(
                seed_request(
                    &db,
                    p.relationship_id,
                    coachee,
                    Status::Pending,
                    a_month_ahead(),
                    made_at,
                )
                .await
                .id,
            );
        }
        let organizations: Vec<Id> = pairs.iter().map(|p| p.organization_id).collect();

        assert_eq!(
            shown(&db, &member_of(coachee, &organizations), None).await,
            vec![ids[1], ids[2], ids[0]]
        );
    })
    .await
}

#[tokio::test]
async fn the_view_by_id_carries_the_relationships_organization() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        let request = request_in(&db, &p, Status::Pending).await;

        let view = coaching_session_request::find_view_by_id(&db, request.id)
            .await
            .expect("the request reads");

        assert_eq!(
            (view.id, view.organization_id),
            (request.id, p.organization_id)
        );
        let missing = coaching_session_request::find_view_by_id(&db, Id::new_v4()).await;
        assert!(matches!(
            missing.map(drop).map_err(|err| err.error_kind),
            Err(EntityApiErrorKind::RecordNotFound)
        ));
    })
    .await
}

#[tokio::test]
async fn deleting_the_session_keeps_the_request_with_no_session() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        let session_id = seed_content_free_session(&db, p.relationship_id).await;
        let request = create(&db, &p).await.expect("the request is made");
        coaching_session_request::accept(&db, pending(request.clone()), p.coach, session_id)
            .await
            .expect("the request is accepted");

        coaching_sessions::Entity::delete_by_id(session_id)
            .exec(&db)
            .await
            .expect("the session is deleted");

        let kept = read(&db, request.id).await;
        assert_eq!(
            (kept.status, kept.coaching_session_id),
            (Status::Accepted, None)
        );
    })
    .await
}
