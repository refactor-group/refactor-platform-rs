//! What session request writes leave behind, which requests a reader is shown, and the rules
//! for asking, withdrawing, declining, accepting, scheduling against and marking a request
//! seen, against a real SQL engine.

use std::collections::BTreeSet;

use chrono::{DateTime, DurationRound, FixedOffset, NaiveDateTime, TimeDelta, Utc};
use entity::roles::Role;
use entity_api::coaching_session_request::{self, Model, Pending, View};
use entity_api::error::EntityApiErrorKind;
use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, Set};
use service::config::Config;

use super::{accept, ask, decline, mark_seen, withdraw, Settle, MAX_NOTE_LEN};
use crate::coaching_relationship_kind::Seat;
use crate::coaching_relationships::{self, AskPermit, SchedulingPermit, Visibility};
use crate::coaching_session::with_permit;
use crate::coaching_session_requests;
use crate::coaching_session_series::{self, Timing};
use crate::error::{DomainErrorKind, EntityErrorKind, Error, InternalErrorKind};
use crate::events::EventPublisher;
use crate::request::notify_coach;
use crate::requests::Status;
use crate::test_utils::config::{composing, tiptap};
use crate::test_utils::email_outbox::{
    only_relationship_email, only_row, relationship_emails, rows,
};
use crate::test_utils::jobs::pending_reschedule_tick;
use crate::test_utils::model::weekly;
use crate::test_utils::request::{self as shared, ended, pending, PAST_THE_SETTLE, SETTLE};
use crate::test_utils::sqlite::fixture::{
    age_session_request, archive_organization, change_session_request, delete_leaving_orphans,
    make_colleagues, member_relationship, on_the_minute, permit, remove_roles, request_session,
    seed_content_free_session, seed_session,
};
use crate::test_utils::sqlite::read_back::{
    relationship_series, relationship_sessions, session_request, take_outbox_addressees,
};
use crate::test_utils::sqlite::{
    a_month_ahead, assert_coach_busy, member_of, minute, mirrored_database, refusal,
    refusal_reason, seed_organization, seed_role, seed_user, within_time_limit,
};
use crate::{coaching_sessions, users, Id};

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
    Pair {
        organization_id,
        coach,
        coachee,
        relationship_id: member_relationship(db, organization_id, coach, coachee).await,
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
        coach_notified_at: Set(None),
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
async fn create(db: &DatabaseConnection, pair: &Pair) -> Result<Model, entity_api::error::Error> {
    request_session(db, pair.relationship_id, pair.coachee, a_month_ahead()).await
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
) -> Vec<View> {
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
            let ended = session_request(&db, request.id).await;
            let again = end(pending(request.clone())).await;

            assert_eq!(ended.status, expected);
            assert!(
                matches!(
                    again.map(drop).map_err(|err| err.error_kind),
                    Err(EntityApiErrorKind::RecordNotFound)
                ),
                "{expected:?} twice"
            );
            assert_eq!(
                session_request(&db, request.id).await,
                ended,
                "{expected:?} twice"
            );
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

/// REQ-29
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
        let open = session_request(&db, open.id).await;
        assert_eq!(open.status, Status::Lapsed);
        assert!(open.requester_seen_at.is_some(), "a silent lapse is seen");
        assert_eq!(
            session_request(&db, declined.id).await.status,
            Status::Declined
        );
        assert_eq!(
            session_request(&db, elsewhere.id).await.status,
            Status::Pending
        );
    })
    .await
}

/// REQ-17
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
                session_request(&db, request.id).await.requester_seen_at,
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
                session_request(&db, request.id)
                    .await
                    .requester_seen_at
                    .is_some(),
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
                session_request(&db, request.id).await.requester_seen_at,
                Some(earlier.into()),
                "{status:?} keeps the first time seen"
            );
        }
    })
    .await
}

/// REQ-20, REQ-24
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

/// REQ-21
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

/// REQ-23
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

/// REQ-22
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

/// REQ-22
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

        let kept = session_request(&db, request.id).await;
        assert_eq!(
            (kept.status, kept.coaching_session_id),
            (Status::Accepted, None)
        );
    })
    .await
}

impl Pair {
    /// The coachee's permit to ask.
    async fn ask_permit(&self, db: &DatabaseConnection) -> AskPermit {
        permit(db, self.relationship_id, self.coachee).await
    }

    /// The coach's permit to answer.
    async fn scheduling_permit(&self, db: &DatabaseConnection) -> SchedulingPermit {
        permit(db, self.relationship_id, self.coach).await
    }

    /// The relationship as stored.
    async fn relationship(&self, db: &DatabaseConnection) -> coaching_relationships::Model {
        entity_api::coaching_relationship::find_by_id(db, self.relationship_id)
            .await
            .expect("the relationship reads")
    }

    /// The coachee asks for `requested_start` with `note`, naming `replaces`.
    async fn ask_with(
        &self,
        db: &DatabaseConnection,
        requested_start: NaiveDateTime,
        note: Option<String>,
        replaces: Option<Id>,
    ) -> Result<View, Error> {
        ask(
            db,
            &EventPublisher::new(),
            &self.ask_permit(db).await,
            requested_start,
            note,
            replaces,
        )
        .await
    }

    /// The coachee asks for a session a month ahead.
    async fn ask(&self, db: &DatabaseConnection) -> Result<View, Error> {
        self.ask_with(db, a_month_ahead(), None, None).await
    }

    /// User `by` withdraws request `request_id`.
    async fn withdraw(
        &self,
        db: &DatabaseConnection,
        by: Id,
        request_id: Id,
    ) -> Result<View, Error> {
        withdraw(
            db,
            &EventPublisher::new(),
            &user(db, by).await,
            &self.relationship(db).await,
            request_id,
        )
        .await
    }

    /// The coach declines request `request_id` with `note`.
    async fn decline(
        &self,
        db: &DatabaseConnection,
        request_id: Id,
        note: Option<String>,
    ) -> Result<View, Error> {
        self.decline_with(db, &composing(), request_id, note).await
    }

    /// [`Self::decline`] under `config`.
    async fn decline_with(
        &self,
        db: &DatabaseConnection,
        config: &Config,
        request_id: Id,
        note: Option<String>,
    ) -> Result<View, Error> {
        decline(
            db,
            config,
            &EventPublisher::new(),
            &self.scheduling_permit(db).await,
            request_id,
            note,
        )
        .await
    }

    /// The coach accepts request `request_id`.
    async fn accept(&self, db: &DatabaseConnection, request_id: Id) -> Result<View, Error> {
        let (_tiptap, config) = tiptap().await;
        accept(
            db,
            &config,
            &EventPublisher::new(),
            &self.scheduling_permit(db).await,
            session_request(db, request_id).await,
        )
        .await
    }

    /// The coach schedules a session at `date`, naming request `request_id`.
    async fn schedule(
        &self,
        db: &DatabaseConnection,
        date: NaiveDateTime,
        request_id: Id,
    ) -> Result<coaching_sessions::Model, Error> {
        let (_tiptap, config) = tiptap().await;
        with_permit::create(
            db,
            &config,
            &EventPublisher::new(),
            &self.scheduling_permit(db).await,
            coaching_sessions::Model::draft(self.relationship_id, date, 60),
            None,
            Some(Settle::Schedule(request_id)),
        )
        .await
        .map(|(session, _)| session)
    }

    /// The coach schedules a weekly series of two from `start_at`, naming request `request_id`.
    async fn schedule_series(
        &self,
        db: &DatabaseConnection,
        start_at: NaiveDateTime,
        request_id: Id,
    ) -> Result<Vec<coaching_sessions::Model>, Error> {
        coaching_session_series::with_permit::create_with_sessions(
            db,
            &composing(),
            &EventPublisher::new(),
            &self.scheduling_permit(db).await,
            Timing {
                start_at,
                recurrence: weekly(2),
                requested_duration: None,
            },
            Some(Settle::Schedule(request_id)),
        )
        .await
        .map(|(_, sessions)| sessions)
    }

    /// The relationship's sessions.
    async fn sessions(&self, db: &DatabaseConnection) -> BTreeSet<Id> {
        relationship_sessions(db, self.relationship_id).await
    }

    /// User `by` marks request `request_id` seen.
    async fn mark_seen(
        &self,
        db: &DatabaseConnection,
        by: Id,
        request_id: Id,
    ) -> Result<(), Error> {
        mark_seen(
            db,
            &user(db, by).await,
            &self.relationship(db).await,
            request_id,
        )
        .await
    }

    /// Changes one of the coach's settings with `change`.
    async fn set_coach(&self, db: &DatabaseConnection, change: users::ActiveModel) {
        users::ActiveModel {
            id: Set(self.coach),
            ..change
        }
        .update(db)
        .await
        .expect("the coach changes");
    }
}

/// User `id` as stored.
async fn user(db: &DatabaseConnection, id: Id) -> users::Model {
    entity_api::user::find_by_id(db, id)
        .await
        .expect("the user reads")
}

/// The error `result` must be.
fn refused<T>(result: Result<T, Error>) -> Error {
    result.err().expect("refused")
}

/// Every stored request's status, oldest first.
async fn statuses(db: &DatabaseConnection) -> Vec<(Id, Status)> {
    let mut requests = coaching_session_requests::Entity::find()
        .all(db)
        .await
        .expect("the requests read");
    requests.sort_by_key(|request| request.created_at);
    requests
        .into_iter()
        .map(|request| (request.id, request.status))
        .collect()
}

/// REQ-01
#[tokio::test]
async fn the_coachee_asks_for_a_session_as_long_as_the_coachs_default_on_the_minute() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        p.set_coach(
            &db,
            users::ActiveModel {
                default_coaching_session_duration_minutes: Set(45),
                ..Default::default()
            },
        )
        .await;
        let asked_for = a_month_ahead();

        let request = p
            .ask_with(&db, asked_for, None, None)
            .await
            .expect("the ask succeeds");

        let row = session_request(&db, request.id).await;
        assert_eq!(row.status, Status::Pending);
        assert_eq!(row.requester_id, p.coachee);
        assert_eq!(row.duration_minutes, 45);
        assert_eq!(
            row.requested_start,
            asked_for
                .duration_trunc(TimeDelta::minutes(1))
                .expect("a start truncates")
        );
        assert_eq!(request.organization_id, p.organization_id);
    })
    .await
}

/// REQ-05
#[tokio::test]
async fn asking_again_replaces_the_pending_request() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        let first = p.ask(&db).await.expect("the first ask succeeds");

        let second = p.ask(&db).await.expect("the second ask replaces it");

        assert_eq!(
            statuses(&db).await,
            vec![(first.id, Status::Withdrawn), (second.id, Status::Pending)]
        );
    })
    .await
}

/// REQ-03
#[tokio::test]
async fn whoever_may_schedule_gets_no_permit_to_ask_and_a_permit_a_switch_overtook_is_refused() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        let stale = p.ask_permit(&db).await;
        assert!(AskPermit::verify(p.relationship(&db).await, &user(&db, p.coach).await).is_none());

        make_colleagues(&db, p.relationship_id).await;
        assert!(
            AskPermit::verify(p.relationship(&db).await, &user(&db, p.coachee).await).is_none()
        );
        let overtaken = ask(
            &db,
            &EventPublisher::new(),
            &stale,
            a_month_ahead(),
            None,
            None,
        )
        .await;

        assert_eq!(refusal(refused(overtaken)).0, 403);
        assert_eq!(statuses(&db).await, vec![]);
    })
    .await
}

/// REQ-08
#[tokio::test]
async fn asking_when_the_coach_left_the_organization_is_refused() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        let permit = p.ask_permit(&db).await;
        remove_roles(&db, p.coach, p.organization_id).await;

        let err = ask(
            &db,
            &EventPublisher::new(),
            &permit,
            a_month_ahead(),
            None,
            None,
        )
        .await;

        let (status, details) = refusal(refused(err));
        assert_eq!(
            (status, details["reason"].clone()),
            (409, "participant_not_a_member".into())
        );
        assert_eq!(details["user_id"], p.coach.to_string());
        assert_eq!(statuses(&db).await, vec![]);
    })
    .await
}

#[tokio::test]
async fn asking_in_an_archived_organization_is_refused_and_stores_nothing() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        let permit = p.ask_permit(&db).await;
        archive_organization(&db, p.organization_id, p.coach).await;

        let err = ask(
            &db,
            &EventPublisher::new(),
            &permit,
            a_month_ahead(),
            None,
            None,
        )
        .await;

        assert!(
            matches!(
                refused(err).error_kind,
                DomainErrorKind::Internal(InternalErrorKind::Entity(
                    EntityErrorKind::OrganizationArchived
                ))
            ),
            "an archived organization is refused"
        );
        assert_eq!(statuses(&db).await, vec![]);
    })
    .await
}

/// REQ-06
#[tokio::test]
async fn asking_for_a_start_that_passed_is_refused() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        p.set_coach(
            &db,
            users::ActiveModel {
                reschedule_notice_hours: Set(0),
                ..Default::default()
            },
        )
        .await;

        let past = (Utc::now() - TimeDelta::hours(1)).naive_utc();
        let err = p.ask_with(&db, past, None, None).await;

        assert_eq!(
            refusal_reason(refused(err)),
            (422, "requested_start_in_past".to_string())
        );
        assert_eq!(statuses(&db).await, vec![]);
    })
    .await
}

/// REQ-07
#[tokio::test]
async fn asking_inside_the_coachs_notice_is_refused_and_just_outside_it_is_not() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        p.set_coach(
            &db,
            users::ActiveModel {
                reschedule_notice_hours: Set(48),
                ..Default::default()
            },
        )
        .await;
        let from_now = |hours: i64, minutes: i64| {
            (Utc::now() + TimeDelta::hours(hours) + TimeDelta::minutes(minutes)).naive_utc()
        };

        let inside = p.ask_with(&db, from_now(47, 59), None, None).await;
        let (status, details) = refusal(refused(inside));
        assert_eq!(status, 409);
        assert_eq!(details["reason"], "inside_notice_period");
        assert_eq!(details["notice_hours"], 48);
        assert_eq!(statuses(&db).await, vec![]);

        let outside = p
            .ask_with(&db, from_now(48, 2), None, None)
            .await
            .expect("a start past the notice is asked for");
        assert_eq!(
            session_request(&db, outside.id).await.status,
            Status::Pending
        );
    })
    .await
}

/// REQ-09
#[tokio::test]
async fn a_note_over_500_characters_is_refused_and_a_blank_one_is_stored_as_null() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        let kept = p.ask(&db).await.expect("the first ask succeeds");

        let too_long = p
            .ask_with(
                &db,
                a_month_ahead(),
                Some("é".repeat(MAX_NOTE_LEN + 1)),
                None,
            )
            .await;
        assert!(matches!(
            too_long.err().map(|err| err.error_kind),
            Some(DomainErrorKind::Validation(_))
        ));
        assert_eq!(
            statuses(&db).await,
            vec![(kept.id, Status::Pending)],
            "a refused ask replaces nothing"
        );

        let blank = p
            .ask_with(&db, a_month_ahead(), Some(" \n\t ".into()), None)
            .await
            .expect("a blank note is asked with");
        assert_eq!(session_request(&db, blank.id).await.note, None);
    })
    .await
}

/// REQ-10
#[tokio::test]
async fn naming_the_pending_request_replaces_it() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        let first = p.ask(&db).await.expect("the first ask succeeds");

        let second = p
            .ask_with(&db, a_month_ahead(), None, Some(first.id))
            .await
            .expect("the named request is replaced");

        assert_eq!(
            statuses(&db).await,
            vec![(first.id, Status::Withdrawn), (second.id, Status::Pending)]
        );
    })
    .await
}

/// REQ-10
#[tokio::test]
async fn naming_an_ended_request_of_the_relationship_is_refused_with_its_status() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        let ended = p.ask(&db).await.expect("the first ask succeeds");
        let pending = p.ask(&db).await.expect("the second ask replaces it");

        let err = p.ask_with(&db, a_month_ahead(), None, Some(ended.id)).await;

        let (status, details) = refusal(refused(err));
        assert_eq!(
            (status, details["reason"].clone(), details["status"].clone()),
            (
                409,
                "session_request_not_pending".into(),
                "withdrawn".into()
            )
        );
        assert_eq!(
            statuses(&db).await,
            vec![(ended.id, Status::Withdrawn), (pending.id, Status::Pending)]
        );
    })
    .await
}

/// REQ-10
#[tokio::test]
async fn naming_another_relationships_request_or_none_is_refused_alike() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let (p, other) = (pair(&db).await, pair(&db).await);
        let pending = p.ask(&db).await.expect("the ask succeeds");
        let foreign = other.ask(&db).await.expect("the other ask succeeds");

        for named in [foreign.id, Id::new_v4()] {
            let err = p.ask_with(&db, a_month_ahead(), None, Some(named)).await;
            assert_eq!(
                refusal_reason(refused(err)),
                (422, "invalid_session_request".to_string())
            );
        }
        assert_eq!(
            statuses(&db).await,
            vec![(pending.id, Status::Pending), (foreign.id, Status::Pending)]
        );
    })
    .await
}

/// REQ-11
#[tokio::test]
async fn only_the_requester_withdraws_and_only_a_pending_request() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        let request = p.ask(&db).await.expect("the ask succeeds");

        let by_coach = p.withdraw(&db, p.coach, request.id).await;
        assert_eq!(refusal(refused(by_coach)).0, 403);
        assert_eq!(
            session_request(&db, request.id).await.status,
            Status::Pending
        );

        let withdrawn = p
            .withdraw(&db, p.coachee, request.id)
            .await
            .expect("the requester withdraws");
        assert_eq!(withdrawn.status, Status::Withdrawn);
        assert_eq!(
            session_request(&db, request.id).await.status,
            Status::Withdrawn
        );

        let again = p.withdraw(&db, p.coachee, request.id).await;
        let (status, details) = refusal(refused(again));
        assert_eq!(
            (status, details["reason"].clone(), details["status"].clone()),
            (
                409,
                "session_request_not_pending".into(),
                "withdrawn".into()
            )
        );
    })
    .await
}

/// REQ-12
#[tokio::test]
async fn withdrawing_inside_the_notice_is_allowed() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        let request = p.ask(&db).await.expect("the ask succeeds");
        p.set_coach(
            &db,
            users::ActiveModel {
                reschedule_notice_hours: Set(720),
                ..Default::default()
            },
        )
        .await;

        p.withdraw(&db, p.coachee, request.id)
            .await
            .expect("the requester withdraws");

        assert_eq!(
            session_request(&db, request.id).await.status,
            Status::Withdrawn
        );
    })
    .await
}

/// REQ-16
#[tokio::test]
async fn the_coach_declines_with_a_note_and_only_a_pending_request() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        let request = p.ask(&db).await.expect("the ask succeeds");
        assert!(
            SchedulingPermit::verify(p.relationship(&db).await, &user(&db, p.coachee).await)
                .is_none(),
            "the coachee may not decline"
        );

        let declined = p
            .decline(&db, request.id, Some("That week is full".into()))
            .await
            .expect("the coach declines");

        assert_eq!(declined.status, Status::Declined);
        let row = session_request(&db, request.id).await;
        assert_eq!(row.status, Status::Declined);
        assert_eq!(row.answered_by_user_id, Some(p.coach));
        assert_eq!(row.answer_note.as_deref(), Some("That week is full"));

        let again = p.decline(&db, request.id, None).await;
        let (status, details) = refusal(refused(again));
        assert_eq!(
            (status, details["reason"].clone(), details["status"].clone()),
            (409, "session_request_not_pending".into(), "declined".into())
        );
    })
    .await
}

/// REQ-17
#[tokio::test]
async fn the_requester_alone_marks_an_ending_seen_once() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        let request = p.ask(&db).await.expect("the ask succeeds");
        p.decline(&db, request.id, None)
            .await
            .expect("the coach declines");

        let by_coach = p.mark_seen(&db, p.coach, request.id).await;
        assert_eq!(refusal(refused(by_coach)).0, 403);
        assert_eq!(
            session_request(&db, request.id).await.requester_seen_at,
            None
        );

        p.mark_seen(&db, p.coachee, request.id)
            .await
            .expect("the requester marks it seen");
        let first_seen = session_request(&db, request.id).await.requester_seen_at;
        assert!(first_seen.is_some());

        p.mark_seen(&db, p.coachee, request.id)
            .await
            .expect("marking seen again succeeds");
        assert_eq!(
            session_request(&db, request.id).await.requester_seen_at,
            first_seen
        );
    })
    .await
}

/// REQ-18
#[tokio::test]
async fn a_request_of_another_relationship_is_not_found() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let first = pair(&db).await;
        let second = pair_for(&db, first.coachee).await;
        let request = first.ask(&db).await.expect("the ask succeeds");

        assert_eq!(
            refusal(refused(
                second.withdraw(&db, second.coachee, request.id).await
            ))
            .0,
            404
        );
        assert_eq!(
            refusal(refused(second.decline(&db, request.id, None).await)).0,
            404
        );
        // Accept is handed the request, and the permit refuses its relationship.
        assert_eq!(
            refusal(refused(second.accept(&db, request.id).await)).0,
            403
        );
        assert_eq!(
            refusal(refused(
                second.mark_seen(&db, second.coachee, request.id).await
            ))
            .0,
            404
        );
        assert_eq!(
            session_request(&db, request.id).await.status,
            Status::Pending
        );
    })
    .await
}

/// REQ-13
#[tokio::test]
async fn accepting_schedules_the_requested_session_and_accepts_the_request() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        p.set_coach(
            &db,
            users::ActiveModel {
                default_coaching_session_duration_minutes: Set(45),
                ..Default::default()
            },
        )
        .await;
        let request = p.ask(&db).await.expect("the ask succeeds");

        let accepted = p.accept(&db, request.id).await.expect("the coach accepts");

        let sessions = p.sessions(&db).await;
        assert_eq!(sessions.len(), 1, "one session is created");
        let session_id = sessions.first().copied();
        let session = coaching_sessions::Entity::find_by_id(session_id.expect("a session"))
            .one(&db)
            .await
            .expect("the session reads")
            .expect("the session exists");
        assert_eq!(
            (session.date, session.duration_minutes),
            (request.requested_start, 45)
        );
        assert_eq!(
            (
                accepted.status,
                accepted.coaching_session_id,
                accepted.organization_id
            ),
            (Status::Accepted, session_id, p.organization_id)
        );
        let row = session_request(&db, request.id).await;
        assert_eq!(
            (row.status, row.coaching_session_id, row.answered_by_user_id),
            (Status::Accepted, session_id, Some(p.coach))
        );
    })
    .await
}

/// REQ-13
#[tokio::test]
async fn the_coachee_gets_no_permit_to_accept() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;

        assert!(
            SchedulingPermit::verify(p.relationship(&db).await, &user(&db, p.coachee).await)
                .is_none()
        );
    })
    .await
}

/// REQ-14
#[tokio::test]
async fn accepting_an_ended_request_is_refused_with_its_status_and_creates_nothing() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        for (status, named) in [
            (Status::Withdrawn, "withdrawn"),
            (Status::Declined, "declined"),
            (Status::Accepted, "accepted"),
        ] {
            let request = request_in(&db, &p, status).await;

            let (code, details) = refusal(refused(p.accept(&db, request.id).await));

            assert_eq!(
                (code, details["reason"].clone(), details["status"].clone()),
                (409, "session_request_not_pending".into(), named.into())
            );
        }
        assert_eq!(p.sessions(&db).await, BTreeSet::new());
    })
    .await
}

/// REQ-15
#[tokio::test]
async fn accepting_after_the_requested_start_passed_is_refused_and_creates_nothing() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        let request = seed_request(
            &db,
            p.relationship_id,
            p.coachee,
            Status::Pending,
            (Utc::now() - TimeDelta::hours(1)).naive_utc(),
            Utc::now(),
        )
        .await;

        let refused_with = refusal_reason(refused(p.accept(&db, request.id).await));

        assert_eq!(refused_with, (409, "requested_time_passed".to_string()));
        assert_eq!(p.sessions(&db).await, BTreeSet::new());
        assert_eq!(
            session_request(&db, request.id).await.status,
            Status::Pending
        );
    })
    .await
}

/// REQ-15
#[tokio::test]
async fn accepting_when_the_coachee_left_is_refused_as_creating_is_and_keeps_the_request() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        let request = p.ask(&db).await.expect("the ask succeeds");
        remove_roles(&db, p.coachee, p.organization_id).await;

        let refused_with = refusal_reason(refused(p.accept(&db, request.id).await));

        assert_eq!(refused_with, (409, "participant_not_a_member".to_string()));
        assert_eq!(p.sessions(&db).await, BTreeSet::new());
        assert_eq!(
            session_request(&db, request.id).await.status,
            Status::Pending
        );
    })
    .await
}

/// REQ-25
#[tokio::test]
async fn a_session_naming_the_request_accepts_it_at_its_minute_and_lapses_it_at_another() {
    within_time_limit(async {
        let db = mirrored_database().await;
        for (offset, settled) in [
            (TimeDelta::zero(), Status::Accepted),
            (TimeDelta::hours(1), Status::Lapsed),
        ] {
            let p = pair(&db).await;
            let request = p.ask(&db).await.expect("the ask succeeds");

            let session = p
                .schedule(&db, request.requested_start + offset, request.id)
                .await
                .expect("the session is created");

            let row = session_request(&db, request.id).await;
            assert_eq!(
                (row.status, row.coaching_session_id, row.answered_by_user_id),
                (settled, Some(session.id), Some(p.coach)),
                "{offset:?}"
            );
        }
    })
    .await
}

/// REQ-25
#[tokio::test]
async fn a_session_naming_a_request_whose_start_passed_still_settles_it() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        let request = seed_request(
            &db,
            p.relationship_id,
            p.coachee,
            Status::Pending,
            (Utc::now() - TimeDelta::hours(1)).naive_utc(),
            Utc::now(),
        )
        .await;

        let session = p
            .schedule(&db, a_month_ahead(), request.id)
            .await
            .expect("the session is created");

        let row = session_request(&db, request.id).await;
        assert_eq!(
            (row.status, row.coaching_session_id),
            (Status::Lapsed, Some(session.id))
        );
    })
    .await
}

/// REQ-26
#[tokio::test]
async fn a_session_naming_another_relationships_request_none_or_an_ended_one_is_not_created() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        let other = pair(&db).await;
        let others = other.ask(&db).await.expect("the ask succeeds");
        let ended = request_in(&db, &p, Status::Declined).await;
        let at = a_month_ahead();

        for named in [others.id, Id::new_v4()] {
            assert_eq!(
                refusal_reason(refused(p.schedule(&db, at, named).await)),
                (422, "invalid_session_request".to_string())
            );
        }
        let (code, details) = refusal(refused(p.schedule(&db, at, ended.id).await));
        assert_eq!(
            (code, details["reason"].clone(), details["status"].clone()),
            (409, "session_request_not_pending".into(), "declined".into())
        );
        assert_eq!(p.sessions(&db).await, BTreeSet::new());
        assert_eq!(
            session_request(&db, others.id).await.status,
            Status::Pending
        );
    })
    .await
}

/// REQ-27
#[tokio::test]
async fn a_series_settles_the_request_by_its_first_session() {
    within_time_limit(async {
        let db = mirrored_database().await;
        for (offset, settled) in [
            (TimeDelta::zero(), Status::Accepted),
            (TimeDelta::seconds(30), Status::Accepted),
            (TimeDelta::days(1), Status::Lapsed),
        ] {
            let p = pair(&db).await;
            let request = p.ask(&db).await.expect("the ask succeeds");

            let sessions = p
                .schedule_series(&db, request.requested_start + offset, request.id)
                .await
                .expect("the series is created");

            let first = sessions.iter().min_by_key(|session| session.date);
            let row = session_request(&db, request.id).await;
            assert_eq!(
                (row.status, row.coaching_session_id, row.answered_by_user_id),
                (settled, first.map(|session| session.id), Some(p.coach)),
                "{offset:?}"
            );
        }
    })
    .await
}

/// REQ-28
#[tokio::test]
async fn a_series_naming_another_relationships_request_is_not_created() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        let other = pair(&db).await;
        let others = other.ask(&db).await.expect("the ask succeeds");

        let refused_with = refusal_reason(refused(
            p.schedule_series(&db, a_month_ahead(), others.id).await,
        ));

        assert_eq!(refused_with, (422, "invalid_session_request".to_string()));
        assert_eq!(p.sessions(&db).await, BTreeSet::new());
        assert_eq!(
            relationship_series(&db, p.relationship_id).await,
            BTreeSet::new()
        );
    })
    .await
}

#[tokio::test]
async fn a_series_in_an_archived_organization_is_refused_writes_nothing_and_leaves_the_request_pending(
) {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        let request = p.ask(&db).await.expect("the ask succeeds");
        take_outbox_addressees(&db).await;
        archive_organization(&db, p.organization_id, p.coach).await;

        let err = p
            .schedule_series(&db, request.requested_start, request.id)
            .await;

        assert!(
            matches!(
                refused(err).error_kind,
                DomainErrorKind::Internal(InternalErrorKind::Entity(
                    EntityErrorKind::OrganizationArchived
                ))
            ),
            "an archived organization is refused"
        );
        assert_eq!(p.sessions(&db).await, BTreeSet::new());
        assert_eq!(
            relationship_series(&db, p.relationship_id).await,
            BTreeSet::new()
        );
        assert_eq!(take_outbox_addressees(&db).await, Vec::<String>::new());
        assert_eq!(
            session_request(&db, request.id).await.status,
            Status::Pending
        );
    })
    .await
}

/// REQ-26
#[tokio::test]
async fn a_request_one_create_settled_refuses_the_next_and_nothing_more_is_written() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        let request = p.ask(&db).await.expect("the ask succeeds");
        p.accept(&db, request.id).await.expect("the coach accepts");
        let sessions = p.sessions(&db).await;

        let again = p.schedule(&db, request.requested_start, request.id).await;

        let (code, details) = refusal(refused(again));
        assert_eq!(
            (code, details["reason"].clone(), details["status"].clone()),
            (409, "session_request_not_pending".into(), "accepted".into())
        );
        assert_eq!(p.sessions(&db).await, sessions);
    })
    .await
}

impl Pair {
    /// The coachee's request in `status` for `requested_start`, made at `created_at`.
    async fn asked(
        &self,
        db: &DatabaseConnection,
        status: Status,
        requested_start: NaiveDateTime,
        created_at: DateTime<Utc>,
    ) -> Model {
        seed_request(
            db,
            self.relationship_id,
            self.coachee,
            status,
            requested_start,
            created_at,
        )
        .await
    }

    /// The coachee's request in `status` for a start ahead, made `ago` before now.
    async fn asked_ago(&self, db: &DatabaseConnection, status: Status, ago: TimeDelta) -> Model {
        self.asked(db, status, a_month_ahead(), Utc::now() - ago)
            .await
    }
}

/// The requests whose coach is owed an email at `now`, at most `limit`.
async fn due_at(db: &DatabaseConnection, now: NaiveDateTime, limit: u64) -> Vec<Id> {
    coaching_session_request::find_due_coach_notices(db, now, SETTLE, limit)
        .await
        .expect("the due notices read")
}

/// The requests whose coach is owed an email now.
async fn due(db: &DatabaseConnection) -> Vec<Id> {
    due_at(db, Utc::now().naive_utc(), 10).await
}

#[tokio::test]
async fn a_request_pending_past_the_settle_is_due_and_one_inside_it_is_not() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let settled = pair(&db)
            .await
            .asked_ago(&db, Status::Pending, SETTLE + TimeDelta::minutes(1))
            .await;
        pair(&db)
            .await
            .asked_ago(&db, Status::Pending, SETTLE - TimeDelta::minutes(1))
            .await;

        assert_eq!(due(&db).await, vec![settled.id]);
    })
    .await
}

#[tokio::test]
async fn a_request_made_exactly_the_settle_ago_is_due() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let now = Utc::now();
        let request = pair(&db)
            .await
            .asked(&db, Status::Pending, a_month_ahead(), now - SETTLE)
            .await;

        assert_eq!(due_at(&db, now.naive_utc(), 10).await, vec![request.id]);
    })
    .await
}

#[tokio::test]
async fn a_request_is_owed_until_its_coach_is_marked_emailed() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let request = pair(&db)
            .await
            .asked_ago(&db, Status::Pending, TimeDelta::hours(1))
            .await;
        let owed = || async {
            coaching_session_request::is_coach_notice_owed(&db, request.id, Utc::now().naive_utc())
                .await
                .expect("the notice reads")
        };
        assert!(owed().await);

        coaching_session_request::mark_coach_notified(&db, request.id)
            .await
            .expect("the coach is marked emailed");

        assert!(!owed().await);
        assert_eq!(due(&db).await, Vec::<Id>::new());
    })
    .await
}

#[tokio::test]
async fn a_request_whose_requested_start_is_now_or_passed_is_not_due() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let now = Utc::now();
        for start in [now, now - TimeDelta::minutes(1)] {
            pair(&db)
                .await
                .asked(
                    &db,
                    Status::Pending,
                    start.naive_utc(),
                    now - TimeDelta::hours(1),
                )
                .await;
        }

        assert_eq!(due_at(&db, now.naive_utc(), 10).await, Vec::<Id>::new());
    })
    .await
}

#[tokio::test]
async fn a_request_is_not_due_once_either_participant_left_the_organization() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let (coach_left, coachee_left) = (pair(&db).await, pair(&db).await);
        coach_left
            .asked_ago(&db, Status::Pending, TimeDelta::hours(1))
            .await;
        coachee_left
            .asked_ago(&db, Status::Pending, TimeDelta::hours(1))
            .await;

        remove_roles(&db, coach_left.coach, coach_left.organization_id).await;
        remove_roles(&db, coachee_left.coachee, coachee_left.organization_id).await;

        assert_eq!(due(&db).await, Vec::<Id>::new());
    })
    .await
}

#[tokio::test]
async fn due_requests_come_oldest_first_up_to_the_limit() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let mut made = Vec::new();
        for hours_ago in [1, 3, 2] {
            made.push(
                pair(&db)
                    .await
                    .asked_ago(&db, Status::Pending, TimeDelta::hours(hours_ago))
                    .await
                    .id,
            );
        }

        assert_eq!(
            due_at(&db, Utc::now().naive_utc(), 2).await,
            vec![made[1], made[2]]
        );
    })
    .await
}

#[tokio::test]
async fn declining_where_no_email_composes_succeeds_and_writes_none() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        let request = p.ask(&db).await.expect("the ask succeeds");

        let declined = p
            .decline_with(&db, &Config::default(), request.id, None)
            .await
            .expect("the coach declines");

        assert_eq!(declined.status, Status::Declined);
        let written = rows(&db).await;
        assert!(written.is_empty(), "{written:?}");
    })
    .await
}

#[tokio::test]
async fn withdrawing_accepting_and_lapsing_email_no_session_request_email() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        let withdrawn = p.ask(&db).await.expect("the ask succeeds");
        p.withdraw(&db, p.coachee, withdrawn.id)
            .await
            .expect("the coachee withdraws");
        let accepted = p.ask(&db).await.expect("the ask succeeds");
        p.accept(&db, accepted.id).await.expect("the coach accepts");
        let lapsed = p
            .ask_with(
                &db,
                accepted.requested_start + TimeDelta::days(1),
                None,
                None,
            )
            .await
            .expect("an ask clear of the accepted session succeeds");
        p.schedule(&db, lapsed.requested_start + TimeDelta::hours(1), lapsed.id)
            .await
            .expect("the session is created");

        assert_eq!(session_request(&db, lapsed.id).await.status, Status::Lapsed);
        let kinds: Vec<String> = rows(&db).await.into_iter().map(|row| row.kind).collect();
        assert!(
            !kinds.is_empty()
                && kinds
                    .iter()
                    .all(|kind| !kind.starts_with("session_request")),
            "{kinds:?}"
        );
    })
    .await
}

/// The outbox kind of the email the sweep writes to the coach.
const REQUESTED: &str = "session_requested";

impl Pair {
    /// One tick of the pending reschedule sweep under `config`; returns how many it handled of
    /// those it tried.
    async fn sweep_with(&self, db: &DatabaseConnection, config: Config) -> (u64, u64) {
        pending_reschedule_tick(db.clone(), config).await.1
    }

    /// One tick of the pending reschedule sweep on a stack that composes email.
    async fn sweep(&self, db: &DatabaseConnection) -> (u64, u64) {
        self.sweep_with(db, composing()).await
    }

    /// Emails request `request_id`'s coach as the sweep would, past its owed read.
    async fn notify_coach(&self, db: &DatabaseConnection, request_id: Id) {
        notify_coach::<Model>(db, &composing(), request_id)
            .await
            .expect("the coach notice is handled");
    }

    /// The recipient and HTML of each session-requested email in the relationship.
    async fn requested_emails(&self, db: &DatabaseConnection) -> Vec<(Id, String)> {
        relationship_emails(db, self.relationship_id, REQUESTED).await
    }
}

/// When request `request_id`'s coach was recorded emailed.
async fn coach_notified_at(
    db: &DatabaseConnection,
    request_id: Id,
) -> Option<DateTime<FixedOffset>> {
    session_request(db, request_id).await.coach_notified_at
}

#[tokio::test]
async fn a_settled_request_emails_its_coach_once_until_the_requested_start_with_its_review_link() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        let request = p.asked_ago(&db, Status::Pending, PAST_THE_SETTLE).await;

        assert_eq!(p.sweep(&db).await, (1, 1));
        let (recipient, html) = only_relationship_email(&db, p.relationship_id, REQUESTED).await;
        assert_eq!(recipient, p.coach);
        assert!(
            html.contains(&format!("/dashboard?session_request={}", request.id)),
            "{html}"
        );
        assert_eq!(only_row(&db).await.deadline, Some(request.requested_start));
        assert!(coach_notified_at(&db, request.id).await.is_some());

        assert_eq!(p.sweep(&db).await, (0, 0));
        assert_eq!(p.requested_emails(&db).await.len(), 1);
    })
    .await
}

#[tokio::test]
async fn a_request_replaced_quickly_emails_once_about_the_newer_one_once_it_settles() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        let first = p.ask(&db).await.expect("the ask succeeds");
        let second = p
            .ask_with(&db, a_month_ahead(), None, Some(first.id))
            .await
            .expect("the request is replaced");

        assert_eq!(p.sweep(&db).await, (0, 0));
        age_session_request(&db, first.id, PAST_THE_SETTLE).await;
        age_session_request(&db, second.id, PAST_THE_SETTLE).await;
        assert_eq!(p.sweep(&db).await, (1, 1));

        let (_, html) = only_relationship_email(&db, p.relationship_id, REQUESTED).await;
        assert!(html.contains(&second.id.to_string()), "{html}");
        assert_eq!(coach_notified_at(&db, first.id).await, None);
        assert!(coach_notified_at(&db, second.id).await.is_some());
    })
    .await
}

#[tokio::test]
async fn a_request_replaced_after_its_coach_was_emailed_emails_again_once_the_newer_one_settles() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        let first = p.ask(&db).await.expect("the ask succeeds");
        age_session_request(&db, first.id, PAST_THE_SETTLE).await;
        assert_eq!(p.sweep(&db).await, (1, 1));

        let second = p
            .ask_with(&db, a_month_ahead(), None, Some(first.id))
            .await
            .expect("the request is replaced");
        assert_eq!(p.sweep(&db).await, (0, 0));
        age_session_request(&db, second.id, PAST_THE_SETTLE).await;
        assert_eq!(p.sweep(&db).await, (1, 1));

        let emails = p.requested_emails(&db).await;
        assert_eq!(emails.len(), 2, "{emails:?}");
        assert!(emails[1].1.contains(&second.id.to_string()));
    })
    .await
}

#[tokio::test]
async fn a_request_in_an_archived_organization_is_not_emailed() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        let request = p.asked_ago(&db, Status::Pending, PAST_THE_SETTLE).await;
        archive_organization(&db, p.organization_id, p.coach).await;

        p.notify_coach(&db, request.id).await;

        assert_eq!(p.requested_emails(&db).await, Vec::new());
        assert_eq!(coach_notified_at(&db, request.id).await, None);
    })
    .await
}

#[tokio::test]
async fn a_request_whose_relationship_or_self_was_deleted_is_handled() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        let request = p.asked_ago(&db, Status::Pending, PAST_THE_SETTLE).await;
        delete_leaving_orphans::<coaching_relationships::Entity>(&db, p.relationship_id).await;

        p.notify_coach(&db, request.id).await;
        p.notify_coach(&db, Id::new_v4()).await;

        assert!(rows(&db).await.is_empty());
        assert_eq!(coach_notified_at(&db, request.id).await, None);
    })
    .await
}

#[tokio::test]
async fn a_request_whose_email_can_never_be_built_is_recorded_handled_and_holds_back_no_newer_one()
{
    within_time_limit(async {
        let db = mirrored_database().await;
        let (broken, other) = (pair(&db).await, pair(&db).await);
        let orphaned = broken
            .asked_ago(&db, Status::Pending, PAST_THE_SETTLE + TimeDelta::hours(1))
            .await;
        let newer = other.asked_ago(&db, Status::Pending, PAST_THE_SETTLE).await;
        // Orphan the first request's coach so its email names a user that is missing.
        delete_leaving_orphans::<users::Entity>(&db, broken.coach).await;

        assert_eq!(broken.sweep(&db).await, (2, 2));

        let recipients: Vec<Id> = rows(&db)
            .await
            .into_iter()
            .map(|row| row.recipient_user_id)
            .collect();
        assert_eq!(recipients, [other.coach]);
        assert!(coach_notified_at(&db, orphaned.id).await.is_some());
        assert!(coach_notified_at(&db, newer.id).await.is_some());
        assert_eq!(broken.sweep(&db).await, (0, 0));
    })
    .await
}

/// A [`Pair`] in a database of its own, which the tests every request table shares run on.
struct Requests {
    db: DatabaseConnection,
    pair: Pair,
}

/// [`Requests`] of a new pair.
async fn requests() -> Requests {
    let db = mirrored_database().await;
    let pair = pair(&db).await;
    Requests { db, pair }
}

impl shared::Scene for Requests {
    type Request = Model;
    const NOT_PENDING: &'static str = "session_request_not_pending";

    fn db(&self) -> &DatabaseConnection {
        &self.db
    }

    fn organization_id(&self) -> Id {
        self.pair.organization_id
    }

    fn relationship_id(&self) -> Id {
        self.pair.relationship_id
    }

    fn coach(&self) -> Id {
        self.pair.coach
    }

    fn coachee(&self) -> Id {
        self.pair.coachee
    }

    async fn made(&self, status: Status, ago: TimeDelta) -> Id {
        self.pair.asked_ago(&self.db, status, ago).await.id
    }

    async fn asked(&self) -> Id {
        self.pair.ask(&self.db).await.expect("the ask succeeds").id
    }

    async fn decline(&self, id: Id, note: Option<String>) -> Result<Status, Error> {
        self.pair
            .decline(&self.db, id, note)
            .await
            .map(|declined| declined.status)
    }

    async fn withdraw(&self, id: Id) {
        self.pair
            .withdraw(&self.db, self.pair.coachee, id)
            .await
            .expect("the coachee withdraws");
    }

    async fn coach_notified_at(&self, id: Id) -> Option<DateTime<FixedOffset>> {
        coach_notified_at(&self.db, id).await
    }

    async fn set_coach_notified_at(&self, id: Id, at: DateTime<FixedOffset>) {
        change_session_request(
            &self.db,
            id,
            coaching_session_requests::ActiveModel {
                coach_notified_at: Set(Some(at)),
                ..Default::default()
            },
        )
        .await;
    }

    async fn set_status(&self, id: Id, status: Status) {
        change_session_request(
            &self.db,
            id,
            coaching_session_requests::ActiveModel {
                status: Set(status),
                ..Default::default()
            },
        )
        .await;
    }

    async fn set_requested_start(&self, id: Id, start: NaiveDateTime) {
        change_session_request(
            &self.db,
            id,
            coaching_session_requests::ActiveModel {
                requested_start: Set(start),
                ..Default::default()
            },
        )
        .await;
    }
}

#[tokio::test]
async fn a_request_is_not_due_once_its_organization_is_archived() {
    within_time_limit(async {
        shared::a_request_is_not_due_once_its_organization_is_archived(&requests().await).await
    })
    .await;
}

#[tokio::test]
async fn marking_the_coach_emailed_stamps_once() {
    within_time_limit(async {
        shared::marking_the_coach_emailed_stamps_once(&requests().await).await
    })
    .await;
}

#[tokio::test]
async fn marking_the_coach_emailed_refuses_a_request_that_ended() {
    within_time_limit(async {
        shared::marking_the_coach_emailed_refuses_a_request_that_ended(&requests().await).await
    })
    .await;
}

#[tokio::test]
async fn with_no_email_to_compose_no_coach_is_emailed_or_marked() {
    within_time_limit(async {
        shared::with_no_email_to_compose_no_coach_is_emailed_or_marked(&requests().await).await
    })
    .await;
}

#[tokio::test]
async fn a_request_already_marked_handled_is_never_emailed() {
    within_time_limit(async {
        shared::a_request_already_marked_handled_is_never_emailed(&requests().await).await
    })
    .await;
}

#[tokio::test]
async fn a_database_failure_leaves_the_request_owed() {
    within_time_limit(async {
        shared::a_database_failure_leaves_the_request_owed(&requests().await).await
    })
    .await;
}

#[tokio::test]
async fn declining_emails_the_requester_alone_the_note_escaped_with_no_deadline() {
    within_time_limit(async {
        shared::declining_emails_the_requester_alone_the_note_escaped_with_no_deadline(
            &requests().await,
        )
        .await
    })
    .await;
}

#[tokio::test]
async fn declining_with_a_blank_note_emails_no_note() {
    within_time_limit(async {
        shared::declining_with_a_blank_note_emails_no_note(&requests().await).await
    })
    .await;
}

#[tokio::test]
async fn a_refused_decline_emails_nobody() {
    within_time_limit(async { shared::a_refused_decline_emails_nobody(&requests().await).await })
        .await;
}

#[tokio::test]
async fn declining_twice_emails_the_requester_once() {
    within_time_limit(async {
        shared::declining_twice_emails_the_requester_once(&requests().await).await
    })
    .await;
}

#[tokio::test]
async fn a_requester_who_left_the_organization_is_declined_without_an_email() {
    within_time_limit(async {
        shared::a_requester_who_left_the_organization_is_declined_without_an_email(
            &requests().await,
        )
        .await
    })
    .await;
}

#[tokio::test]
async fn an_ended_request_is_not_due() {
    within_time_limit(async { shared::an_ended_request_is_not_due(&requests().await).await }).await;
}

#[tokio::test]
async fn a_request_inside_the_settle_is_not_emailed_yet() {
    within_time_limit(async {
        shared::a_request_inside_the_settle_is_not_emailed_yet(&requests().await).await
    })
    .await;
}

#[tokio::test]
async fn a_request_that_ended_before_its_write_is_not_emailed() {
    within_time_limit(async {
        for status in ended() {
            shared::a_request_that_ended_before_its_write_is_not_emailed(&requests().await, status)
                .await;
        }
    })
    .await;
}

#[tokio::test]
async fn a_request_whose_requested_start_passed_is_not_emailed() {
    within_time_limit(async {
        shared::a_request_whose_requested_start_passed_is_not_emailed(&requests().await).await
    })
    .await;
}

#[tokio::test]
async fn a_request_is_not_emailed_once_either_participant_left_the_organization() {
    within_time_limit(async {
        for left in [Seat::CoachId, Seat::CoacheeId] {
            shared::a_request_is_not_emailed_once_a_participant_left_the_organization(
                &requests().await,
                left,
            )
            .await;
        }
    })
    .await;
}

/// [`a_month_ahead`] on the minute, as a session the coach holds starts.
fn a_month_ahead_on_the_minute() -> NaiveDateTime {
    on_the_minute(a_month_ahead().and_utc())
}

/// REQ-31
#[tokio::test]
async fn asking_for_a_time_the_coach_has_a_session_is_refused_and_keeps_the_pending_request() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        p.set_coach(
            &db,
            users::ActiveModel {
                default_coaching_session_duration_minutes: Set(90),
                ..Default::default()
            },
        )
        .await;
        let kept = p.ask(&db).await.expect("the first ask succeeds");
        let at = a_month_ahead_on_the_minute();
        seed_session(&db, p.relationship_id, None, at).await;

        assert_coach_busy(
            p.ask_with(&db, at + TimeDelta::minutes(30), None, None)
                .await,
        );
        assert_coach_busy(
            p.ask_with(&db, at - TimeDelta::minutes(80), None, None)
                .await,
        );
        assert_eq!(
            statuses(&db).await,
            vec![(kept.id, Status::Pending)],
            "a refused ask replaces nothing"
        );

        for touching in [at - TimeDelta::minutes(90), at + TimeDelta::minutes(60)] {
            p.ask_with(&db, touching, None, None)
                .await
                .expect("a slot touching the session is asked for");
        }
    })
    .await
}

/// REQ-31
#[tokio::test]
async fn the_notice_is_checked_before_the_coachs_sessions_and_a_far_session_still_refuses() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        p.set_coach(
            &db,
            users::ActiveModel {
                reschedule_notice_hours: Set(48),
                ..Default::default()
            },
        )
        .await;
        let soon = on_the_minute(Utc::now() + TimeDelta::hours(47));
        let far = on_the_minute(Utc::now() + TimeDelta::days(120));
        for at in [soon, far] {
            seed_session(&db, p.relationship_id, None, at).await;
        }

        assert_eq!(
            refusal_reason(refused(p.ask_with(&db, soon, None, None).await)),
            (409, "inside_notice_period".to_string())
        );
        assert_coach_busy(p.ask_with(&db, far, None, None).await);
        assert_eq!(statuses(&db).await, vec![]);
    })
    .await
}

/// REQ-32
#[tokio::test]
async fn a_session_in_another_of_the_coachs_organizations_refuses_until_the_coach_leaves_it() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        let elsewhere = seed_organization(&db).await;
        let other = member_relationship(&db, elsewhere, p.coach, seed_user(&db).await).await;
        let at = a_month_ahead_on_the_minute();
        seed_session(&db, other, None, at).await;

        assert_coach_busy(p.ask_with(&db, at, None, None).await);

        remove_roles(&db, p.coach, elsewhere).await;
        p.ask_with(&db, at, None, None)
            .await
            .expect("a session in an organization the coach left is not counted");
    })
    .await
}

/// REQ-32
#[tokio::test]
async fn a_global_super_admin_coachs_session_in_an_organization_they_left_still_refuses() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        seed_role(&db, p.coach, Role::SuperAdmin, None).await;
        let elsewhere = seed_organization(&db).await;
        let other = member_relationship(&db, elsewhere, p.coach, seed_user(&db).await).await;
        remove_roles(&db, p.coach, elsewhere).await;
        let at = a_month_ahead_on_the_minute();
        seed_session(&db, other, None, at).await;

        assert_coach_busy(p.ask_with(&db, at, None, None).await);
    })
    .await
}

/// REQ-33
#[tokio::test]
async fn accepting_a_request_the_coachs_calendar_now_clashes_with_still_schedules_it() {
    within_time_limit(async {
        let db = mirrored_database().await;
        let p = pair(&db).await;
        let at = a_month_ahead_on_the_minute();
        let request = p
            .ask_with(&db, at, None, None)
            .await
            .expect("the ask succeeds");
        seed_session(&db, p.relationship_id, None, at).await;

        let accepted = p.accept(&db, request.id).await.expect("the coach accepts");

        assert_eq!(accepted.status, Status::Accepted);
        assert_eq!(p.sessions(&db).await.len(), 2);
    })
    .await
}
