//! Which move requests a reader sees, what lapsing and answering leave behind, the limits on
//! a request, and the rules for asking, answering and moving a session that has one, against
//! a real SQL engine.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, DurationRound, FixedOffset, NaiveDateTime, TimeDelta, Utc};
use entity_api::coaching_session_move_request::{self, Model, Pending, MAX_NOTE_LEN};
use entity_api::coaching_session_move_requests;
use entity_api::error::EntityApiErrorKind;
use entity_api::requests::Status;
use entity_api::{coaching_relationship, coaching_session_pending_reschedule, user};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, QueryFilter,
    Set, Value,
};
use service::config::Config;

use super::{accept, ask, decline, mark_seen, notify_coach, withdraw};
use crate::coaching_relationship::get_relationship_with_user_names_for_caller;
use crate::coaching_relationship_kind::Seat;
use crate::coaching_relationships::{AskPermit, SchedulingPermit};
use crate::coaching_session::with_permit;
use crate::coaching_session_series::{
    create_with_sessions, reschedule_following, FollowingReschedule, Timing,
};
use crate::error::Error;
use crate::events::EventPublisher;
use crate::test_utils::audit_event::MemoryRecorder;
use crate::test_utils::config::composing;
use crate::test_utils::email_outbox::{emails, rows};
use crate::test_utils::jobs::pending_reschedule_tick;
use crate::test_utils::model::weekly;
use crate::test_utils::sqlite::fixture::{
    change_move_request, make_colleagues, member_relationship, permit, record_move, remove_roles,
    request_move, seed_content_free_session, seed_relationship, seed_session,
    seed_session_starting_in, set_requested_start,
};
use crate::test_utils::sqlite::read_back::{
    move_request, session_relationship, shown_move_request,
};
use crate::test_utils::sqlite::{
    a_month_ahead, assert_coach_busy, database, minute, mirrored_database, refusal, refusal_reason,
    seed_coaching_session, seed_membership, seed_organization, seed_user, set, within_time_limit,
    Params,
};
use crate::{coaching_relationships, coaching_sessions, users, Id};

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
        requested_start: Set(a_month_ahead()),
        session_start_at_request: Set(a_month_ahead() - TimeDelta::days(1)),
        note: Set(None),
        status: Set(status),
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

/// `request`, which must be pending, as a [`Pending`].
fn pending(request: Model) -> Pending {
    Pending::verify(request).expect("the request is pending")
}

async fn create(
    db: &DatabaseConnection,
    session_id: Id,
    requester_id: Id,
    note: Option<String>,
) -> Result<Model, entity_api::error::Error> {
    request_move(db, session_id, requester_id, a_month_ahead(), note).await
}

/// What `viewer_id` sees on `session_ids`, each read as upcoming: request id by session.
async fn seen_by(db: &DatabaseConnection, session_ids: &[Id], viewer_id: Id) -> BTreeMap<Id, Id> {
    let upcoming: Vec<coaching_sessions::Model> = coaching_sessions::Entity::find()
        .filter(coaching_sessions::Column::Id.is_in(session_ids.iter().copied()))
        .all(db)
        .await
        .expect("the sessions read")
        .into_iter()
        .map(|session| coaching_sessions::Model {
            date: Utc::now().naive_utc() + TimeDelta::days(7),
            ..session
        })
        .collect();
    coaching_session_move_request::find_shown_to(db, viewer_id, &upcoming)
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
async fn an_unseen_answer_shows_only_to_its_requester() {
    within_time_limit(async {
        let db = database().await;
        let other_reader = seed_user(&db).await;
        for status in [Status::Declined, Status::Accepted] {
            let (session_id, requester_id) = seed_coaching_session(&db).await;
            let answered = seed_request(&db, session_id, requester_id, status, minute(0)).await;

            assert_eq!(
                seen_by(&db, &[session_id], requester_id).await,
                BTreeMap::from([(session_id, answered.id)]),
                "{status:?}"
            );
            assert_eq!(
                seen_by(&db, &[session_id], other_reader).await,
                BTreeMap::new(),
                "{status:?}"
            );
        }
    })
    .await;
}

#[tokio::test]
async fn a_seen_answer_no_longer_shows() {
    within_time_limit(async {
        let db = database().await;
        for status in [Status::Declined, Status::Accepted] {
            let (session_id, requester_id) = seed_coaching_session(&db).await;
            let answered = seed_request(&db, session_id, requester_id, status, minute(0)).await;

            coaching_session_move_request::mark_seen(&db, answered.id)
                .await
                .expect("the answer is marked seen");

            assert_eq!(
                seen_by(&db, &[session_id], requester_id).await,
                BTreeMap::new(),
                "{status:?}"
            );
        }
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
async fn an_older_accept_hides_behind_a_newer_withdrawn_request_from_its_requester() {
    within_time_limit(async {
        let db = database().await;
        let (session_id, requester_id) = seed_coaching_session(&db).await;
        seed_request(&db, session_id, requester_id, Status::Accepted, minute(0)).await;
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

        coaching_session_move_request::decline(
            &db,
            pending(to_decline.clone()),
            user_id,
            Some("No".into()),
        )
        .await
        .expect("the request is declined");
        coaching_session_move_request::withdraw(&db, pending(to_withdraw.clone()))
            .await
            .expect("the request is withdrawn");

        let declined = move_request(&db, to_decline.id).await;
        assert_eq!(declined.status, Status::Declined);
        assert_eq!(declined.answered_by_user_id, Some(user_id));
        assert!(declined.answered_at.is_some());
        assert_eq!(declined.answer_note.as_deref(), Some("No"));

        let withdrawn = move_request(&db, to_withdraw.id).await;
        assert_eq!(withdrawn.status, Status::Withdrawn);
        assert_eq!(withdrawn.answered_by_user_id, None);
        assert_eq!(withdrawn.answered_at, None);
        assert_eq!(withdrawn.answer_note, None);
    })
    .await;
}

#[tokio::test]
async fn a_request_that_ended_after_it_was_verified_is_not_ended_again() {
    within_time_limit(async {
        let db = database().await;
        let (session_id, user_id) = seed_coaching_session(&db).await;
        let request = seed_request(&db, session_id, user_id, Status::Pending, minute(0)).await;
        let stale = pending(request.clone());

        coaching_session_move_request::decline(&db, pending(request.clone()), user_id, None)
            .await
            .expect("the request is declined");
        let refused = coaching_session_move_request::withdraw(&db, stale)
            .await
            .expect_err("an ended request is not withdrawn");

        assert_eq!(refused.error_kind, EntityApiErrorKind::RecordNotFound);
        assert_eq!(move_request(&db, request.id).await.status, Status::Declined);
    })
    .await;
}

#[tokio::test]
async fn a_second_pending_request_on_one_session_is_refused() {
    within_time_limit(async {
        let db = mirrored_database().await;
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
async fn an_answer_note_may_be_500_characters_but_not_501() {
    within_time_limit(async {
        let db = database().await;
        let (session_id, requester_id) = seed_coaching_session(&db).await;
        let request = seed_request(&db, session_id, requester_id, Status::Pending, minute(0)).await;

        let refused = coaching_session_move_request::decline(
            &db,
            pending(request.clone()),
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
        assert_eq!(move_request(&db, request.id).await.status, Status::Pending);

        let at_cap = "é".repeat(MAX_NOTE_LEN);
        coaching_session_move_request::decline(
            &db,
            pending(request.clone()),
            requester_id,
            Some(at_cap.clone()),
        )
        .await
        .expect("a 500-character note is accepted");
        assert_eq!(
            move_request(&db, request.id).await.answer_note,
            Some(at_cap)
        );
    })
    .await;
}

#[tokio::test]
async fn blank_notes_are_stored_as_null_and_others_as_sent() {
    within_time_limit(async {
        let s = upcoming().await;
        let session = s.session().await;
        let asked = ask(
            &s.db,
            &EventPublisher::new(),
            &s.ask_permit().await,
            &session,
            session.date + TimeDelta::hours(2),
            Some("   ".into()),
        )
        .await
        .expect("asked");
        s.decline(asked.id, Some(" \n\t ".into()))
            .await
            .expect("declined");

        let row = move_request(&s.db, asked.id).await;
        assert_eq!((row.note, row.answer_note), (None, None));

        let (other_session, _) = seed_coaching_session(&s.db).await;
        let padded = create(&s.db, other_session, s.coachee, Some(" Friday? ".into()))
            .await
            .expect("asked");
        assert_eq!(
            move_request(&s.db, padded.id).await.note.as_deref(),
            Some(" Friday? ")
        );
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

/// A coaching relationship whose coach and coachee are both members of its organization, and
/// one of its sessions.
struct Scene {
    db: DatabaseConnection,
    organization_id: Id,
    relationship_id: Id,
    coach: Id,
    coachee: Id,
    session_id: Id,
}

/// A [`Scene`] whose session starts `starts_in` from now.
async fn scene(starts_in: TimeDelta) -> Scene {
    let db = mirrored_database().await;
    let organization_id = seed_organization(&db).await;
    let (coach, coachee) = (seed_user(&db).await, seed_user(&db).await);
    let relationship_id = member_relationship(&db, organization_id, coach, coachee).await;
    let session_id = seed_session_starting_in(&db, relationship_id, starts_in).await;
    Scene {
        db,
        organization_id,
        relationship_id,
        coach,
        coachee,
        session_id,
    }
}

/// A [`Scene`] whose session starts a week from now.
async fn upcoming() -> Scene {
    scene(TimeDelta::days(7)).await
}

impl Scene {
    async fn session(&self) -> coaching_sessions::Model {
        entity_api::coaching_session::find_by_id(&self.db, self.session_id)
            .await
            .expect("the session reads")
    }

    async fn relationship(&self) -> coaching_relationships::Model {
        coaching_relationship::find_by_id(&self.db, self.relationship_id)
            .await
            .expect("the relationship reads")
    }

    async fn user(&self, id: Id) -> users::Model {
        user::find_by_id(&self.db, id)
            .await
            .expect("the user reads")
    }

    /// The coachee's permit to ask.
    async fn ask_permit(&self) -> AskPermit {
        permit(&self.db, self.relationship_id, self.coachee).await
    }

    /// The coach's permit to answer.
    async fn scheduling_permit(&self) -> SchedulingPermit {
        permit(&self.db, self.relationship_id, self.coach).await
    }

    /// The coachee asks to move the session `later` than it starts.
    async fn ask_later(&self, later: TimeDelta) -> Result<Model, Error> {
        let session = self.session().await;
        ask(
            &self.db,
            &EventPublisher::new(),
            &self.ask_permit().await,
            &session,
            session.date + later,
            None,
        )
        .await
    }

    /// The coach accepts request `request_id`.
    async fn accept(&self, request_id: Id) -> Result<Model, Error> {
        accept(
            &self.db,
            &EventPublisher::new(),
            &self.scheduling_permit().await,
            &self.session().await,
            request_id,
        )
        .await
    }

    /// The coach declines request `request_id` with `note`.
    async fn decline(&self, request_id: Id, note: Option<String>) -> Result<Model, Error> {
        decline(
            &self.db,
            &composing(),
            &EventPublisher::new(),
            &self.scheduling_permit().await,
            &self.session().await,
            request_id,
            note,
        )
        .await
    }

    /// User `by` withdraws request `request_id`.
    async fn withdraw(&self, by: Id, request_id: Id) -> Result<Model, Error> {
        withdraw(
            &self.db,
            &EventPublisher::new(),
            &self.user(by).await,
            &self.session().await,
            request_id,
        )
        .await
    }

    /// User `by` marks the answer to request `request_id` seen.
    async fn mark_seen(&self, by: Id, request_id: Id) -> Result<(), Error> {
        mark_seen(
            &self.db,
            &self.user(by).await,
            &self.session().await,
            request_id,
        )
        .await
    }

    /// The request `viewer` is shown on the session as it stands.
    async fn shown_to(&self, viewer: Id) -> Option<Model> {
        shown_move_request(&self.db, self.session_id, viewer).await
    }

    /// The coach moves the session to `start`.
    async fn coach_moves_to(&self, start: NaiveDateTime) {
        coach_edits(self, set("date", Value::ChronoDateTime(Some(start)))).await;
    }

    /// A weekly series of three sessions the coach creates, starting a week from now.
    async fn weekly_series(&self) -> (Id, Vec<coaching_sessions::Model>) {
        let start = (Utc::now() + TimeDelta::days(7))
            .naive_utc()
            .date()
            .and_hms_opt(15, 0, 0)
            .expect("a valid time");
        let (series, sessions) = create_with_sessions(
            &self.db,
            &Config::default(),
            self.relationship_id,
            self.coach,
            Timing {
                start_at: start,
                recurrence: weekly(3),
                requested_duration: None,
            },
            None,
        )
        .await
        .expect("the series is created");
        (series.id, sessions)
    }

    /// The coachee asks to move `session` `later` than it starts.
    async fn coachee_asks(&self, session: &coaching_sessions::Model, later: TimeDelta) -> Model {
        coaching_session_move_request::create(
            &self.db,
            session,
            self.coachee,
            session.date + later,
            None,
        )
        .await
        .expect("asked")
    }

    /// The coach moves `anchor` and every session of series `series_id` after it `later`.
    async fn coach_reschedules_following(
        &self,
        series_id: Id,
        anchor: &coaching_sessions::Model,
        later: TimeDelta,
    ) {
        reschedule_following(
            &self.db,
            &Config::default(),
            &MemoryRecorder::default(),
            series_id,
            self.coach,
            FollowingReschedule {
                coaching_session_id: anchor.id,
                start_at: anchor.date + later,
                duration: None,
                recurrence: None,
            },
        )
        .await
        .expect("the sessions move");
    }

    /// Another session of the relationship, starting `later` than the scene's session.
    async fn another_session_later(&self, later: TimeDelta) -> Id {
        seed_session(
            &self.db,
            self.relationship_id,
            None,
            self.session().await.date + later,
        )
        .await
    }

    /// The coach's notice, in hours.
    async fn set_coach_notice(&self, hours: i16) {
        users::ActiveModel {
            id: Set(self.coach),
            reschedule_notice_hours: Set(hours),
            ..Default::default()
        }
        .update(&self.db)
        .await
        .expect("the notice is set");
    }
}

/// The coach edits the session with `params` as a direct reschedule.
async fn coach_edits(scene: &Scene, params: Params) {
    with_permit::update(
        &scene.db,
        &EventPublisher::new(),
        &scene.scheduling_permit().await,
        &scene.session().await,
        params,
    )
    .await
    .expect("the edit succeeds");
}

#[tokio::test]
async fn asking_records_a_pending_request_and_asking_again_replaces_it() {
    within_time_limit(async {
        let s = upcoming().await;
        let start = s.session().await.date;

        let first = s
            .ask_later(TimeDelta::hours(2))
            .await
            .expect("the ask succeeds");
        let first_row = move_request(&s.db, first.id).await;
        assert_eq!(first_row.status, Status::Pending);
        assert_eq!(first_row.requester_id, s.coachee);
        assert_eq!(first_row.requested_start, start + TimeDelta::hours(2));

        let second = s
            .ask_later(TimeDelta::hours(3))
            .await
            .expect("the ask replaces");
        assert_ne!(second.id, first.id);
        assert_eq!(
            move_request(&s.db, first.id).await.status,
            Status::Withdrawn
        );
        let second_row = move_request(&s.db, second.id).await;
        assert_eq!(second_row.status, Status::Pending);
        assert_eq!(second_row.requested_start, start + TimeDelta::hours(3));
    })
    .await;
}

#[tokio::test]
async fn asking_on_a_started_session_is_refused() {
    within_time_limit(async {
        let s = scene(-TimeDelta::minutes(5)).await;

        let err = s.ask_later(TimeDelta::days(1)).await.expect_err("refused");

        assert_eq!(refusal_reason(err), (409, "session_started".to_string()));
        assert_eq!(statuses(&s.db).await, BTreeMap::new());
    })
    .await;
}

#[tokio::test]
async fn asking_inside_the_coachs_notice_is_refused_with_the_notice() {
    within_time_limit(async {
        let s = scene(TimeDelta::hours(30)).await;
        s.set_coach_notice(48).await;

        let err = s.ask_later(TimeDelta::days(1)).await.expect_err("refused");

        let (status, details) = refusal(err);
        assert_eq!(status, 409);
        assert_eq!(details["reason"], "inside_notice_period");
        assert_eq!(details["notice_hours"], 48);
        assert_eq!(statuses(&s.db).await, BTreeMap::new());
    })
    .await;
}

#[tokio::test]
async fn a_coach_with_no_notice_can_be_asked_until_the_session_starts() {
    within_time_limit(async {
        let s = scene(TimeDelta::minutes(30)).await;

        let default_notice = s.ask_later(TimeDelta::hours(1)).await.expect_err("refused");
        assert_eq!(
            refusal_reason(default_notice),
            (409, "inside_notice_period".to_string())
        );

        s.set_coach_notice(0).await;
        let asked = s
            .ask_later(TimeDelta::hours(1))
            .await
            .expect("the ask succeeds");
        assert_eq!(move_request(&s.db, asked.id).await.status, Status::Pending);
    })
    .await;
}

#[tokio::test]
async fn asking_for_a_past_or_unchanged_start_is_refused() {
    within_time_limit(async {
        let s = upcoming().await;
        let session = s.session().await;
        let ask_for = |start: NaiveDateTime| {
            let (s, session) = (&s, &session);
            async move {
                ask(
                    &s.db,
                    &EventPublisher::new(),
                    &s.ask_permit().await,
                    session,
                    start,
                    None,
                )
                .await
                .expect_err("refused")
            }
        };

        let past = ask_for(Utc::now().naive_utc() - TimeDelta::hours(1)).await;
        assert_eq!(
            refusal_reason(past),
            (422, "requested_start_in_past".to_string())
        );
        let unchanged = ask_for(session.date).await;
        assert_eq!(
            refusal_reason(unchanged),
            (422, "requested_start_unchanged".to_string())
        );
        assert_eq!(statuses(&s.db).await, BTreeMap::new());
    })
    .await;
}

#[tokio::test]
async fn asking_when_the_coach_left_the_organization_is_refused() {
    within_time_limit(async {
        let s = upcoming().await;
        let permit = s.ask_permit().await;
        remove_roles(&s.db, s.coach, s.organization_id).await;

        let err = ask(
            &s.db,
            &EventPublisher::new(),
            &permit,
            &s.session().await,
            s.session().await.date + TimeDelta::hours(1),
            None,
        )
        .await
        .expect_err("refused");

        let (status, details) = refusal(err);
        assert_eq!(
            (status, details["reason"].clone()),
            (409, "participant_not_a_member".into())
        );
        assert_eq!(details["user_id"], s.coach.to_string());
        assert_eq!(statuses(&s.db).await, BTreeMap::new());
    })
    .await;
}

/// MOVE-26
#[tokio::test]
async fn asking_onto_another_of_the_coachs_sessions_is_refused_but_onto_its_own_time_is_not() {
    within_time_limit(async {
        let s = upcoming().await;
        s.another_session_later(TimeDelta::hours(3)).await;

        assert_coach_busy(s.ask_later(TimeDelta::minutes(150)).await);
        assert_eq!(statuses(&s.db).await, BTreeMap::new());
        let asked = s
            .ask_later(TimeDelta::minutes(30))
            .await
            .expect("a slot overlapping only the session itself is asked for");
        assert_eq!(move_request(&s.db, asked.id).await.status, Status::Pending);
    })
    .await;
}

/// MOVE-26
#[tokio::test]
async fn the_requested_time_is_as_long_as_the_session_not_the_coachs_default() {
    within_time_limit(async {
        let s = upcoming().await;
        coaching_sessions::ActiveModel {
            id: Set(s.session_id),
            duration_minutes: Set(30),
            ..Default::default()
        }
        .update(&s.db)
        .await
        .expect("the session is shortened");
        s.another_session_later(TimeDelta::hours(2)).await;

        s.ask_later(TimeDelta::minutes(90))
            .await
            .expect("a 30-minute slot ending as the other session starts is asked for");
    })
    .await;
}

/// MOVE-27
#[tokio::test]
async fn accepting_a_request_the_coachs_calendar_now_clashes_with_still_moves_the_session() {
    within_time_limit(async {
        let s = upcoming().await;
        let request = s.ask_later(TimeDelta::hours(2)).await.expect("asked");
        s.another_session_later(TimeDelta::hours(2)).await;

        let accepted = s.accept(request.id).await.expect("the request is accepted");

        assert_eq!(accepted.status, Status::Accepted);
        assert_eq!(s.session().await.date, request.requested_start);
    })
    .await;
}

#[tokio::test]
async fn whoever_may_schedule_gets_no_permit_to_ask() {
    within_time_limit(async {
        let s = upcoming().await;
        assert!(AskPermit::verify(s.relationship().await, &s.user(s.coach).await).is_none());

        make_colleagues(&s.db, s.relationship_id).await;
        assert!(AskPermit::verify(s.relationship().await, &s.user(s.coachee).await).is_none());
    })
    .await;
}

#[tokio::test]
async fn a_permit_a_kind_switch_overtook_is_refused_under_the_lock() {
    within_time_limit(async {
        let s = upcoming().await;
        let permit = s.ask_permit().await;
        make_colleagues(&s.db, s.relationship_id).await;

        let err = ask(
            &s.db,
            &EventPublisher::new(),
            &permit,
            &s.session().await,
            s.session().await.date + TimeDelta::hours(1),
            None,
        )
        .await
        .expect_err("refused");

        assert_eq!(refusal(err).0, 403);
        assert_eq!(statuses(&s.db).await, BTreeMap::new());
    })
    .await;
}

#[tokio::test]
async fn accepting_moves_the_session_and_records_the_reschedule_like_a_direct_move() {
    within_time_limit(async {
        let s = upcoming().await;
        let before = s.session().await;
        let request = s.ask_later(TimeDelta::hours(2)).await.expect("asked");

        let accepted = s.accept(request.id).await.expect("the request is accepted");

        let after = s.session().await;
        assert_eq!(after.date, request.requested_start);
        assert_eq!(after.duration_minutes, before.duration_minutes);
        assert_eq!(after.scheduled_by_user_id, s.coach);
        assert_eq!(accepted.status, Status::Accepted);
        let row = move_request(&s.db, request.id).await;
        assert_eq!(row.status, Status::Accepted);
        assert_eq!(row.answered_by_user_id, Some(s.coach));
        let pending = coaching_session_pending_reschedule::find(&s.db, s.session_id)
            .await
            .expect("the pending row reads")
            .expect("the move is pending its email");
        assert_eq!(pending.announced_date, before.date);
    })
    .await;
}

#[tokio::test]
async fn accepting_a_request_whose_time_passed_is_refused() {
    within_time_limit(async {
        let s = upcoming().await;
        let before = s.session().await;
        let request = coaching_session_move_request::create(
            &s.db,
            &before,
            s.coachee,
            Utc::now().naive_utc() - TimeDelta::hours(1),
            None,
        )
        .await
        .expect("the request is seeded");

        let err = s.accept(request.id).await.expect_err("refused");

        assert_eq!(
            refusal_reason(err),
            (409, "requested_time_passed".to_string())
        );
        assert_eq!(s.session().await.date, before.date);
        assert_eq!(
            move_request(&s.db, request.id).await.status,
            Status::Pending
        );
    })
    .await;
}

#[tokio::test]
async fn an_answered_request_cannot_be_answered_again() {
    within_time_limit(async {
        let s = upcoming().await;
        let session = s.session().await;
        let request = s.ask_later(TimeDelta::hours(2)).await.expect("asked");

        let declined = s
            .decline(request.id, None)
            .await
            .expect("the request is declined");
        assert_eq!(declined.status, Status::Declined);
        let row = move_request(&s.db, request.id).await;
        assert_eq!(row.status, Status::Declined);
        assert_eq!(row.answered_by_user_id, Some(s.coach));

        let accepted = s.accept(request.id).await.expect_err("refused");
        assert_eq!(
            refusal_reason(accepted),
            (409, "move_request_not_pending".to_string())
        );
        assert_eq!(s.session().await.date, session.date);
    })
    .await;
}

#[tokio::test]
async fn a_request_on_a_started_session_cannot_be_answered_or_withdrawn() {
    within_time_limit(async {
        let s = scene(-TimeDelta::minutes(5)).await;
        let session = s.session().await;
        let request = coaching_session_move_request::create(
            &s.db,
            &session,
            s.coachee,
            session.date + TimeDelta::days(1),
            None,
        )
        .await
        .expect("the request is seeded");

        for err in [
            s.accept(request.id).await,
            s.decline(request.id, None).await,
            s.withdraw(s.coachee, request.id).await,
        ] {
            assert_eq!(
                refusal_reason(err.expect_err("refused")),
                (409, "session_started".to_string())
            );
        }
        assert_eq!(
            move_request(&s.db, request.id).await.status,
            Status::Pending
        );
    })
    .await;
}

#[tokio::test]
async fn only_the_requester_withdraws() {
    within_time_limit(async {
        let s = upcoming().await;
        let request = s.ask_later(TimeDelta::hours(2)).await.expect("asked");

        let by_coach = s.withdraw(s.coach, request.id).await.expect_err("refused");
        assert_eq!(refusal(by_coach).0, 403);

        let withdrawn = s
            .withdraw(s.coachee, request.id)
            .await
            .expect("the request is withdrawn");
        assert_eq!(withdrawn.status, Status::Withdrawn);
        assert_eq!(
            move_request(&s.db, request.id).await.status,
            Status::Withdrawn
        );
    })
    .await;
}

#[tokio::test]
async fn withdrawing_inside_the_notice_is_allowed() {
    within_time_limit(async {
        let s = scene(TimeDelta::hours(30)).await;
        let request = s.ask_later(TimeDelta::hours(2)).await.expect("asked");
        s.set_coach_notice(48).await;

        s.withdraw(s.coachee, request.id)
            .await
            .expect("the request is withdrawn");

        assert_eq!(
            move_request(&s.db, request.id).await.status,
            Status::Withdrawn
        );
    })
    .await;
}

#[tokio::test]
async fn a_request_of_another_session_is_not_found() {
    within_time_limit(async {
        let s = upcoming().await;
        let request = s.ask_later(TimeDelta::hours(2)).await.expect("asked");
        let other_id = seed_content_free_session(&s.db, s.relationship_id).await;
        let other = entity_api::coaching_session::find_by_id(&s.db, other_id)
            .await
            .expect("the other session reads");
        let (publisher, permit) = (EventPublisher::new(), s.scheduling_permit().await);
        let coachee = s.user(s.coachee).await;

        for err in [
            accept(&s.db, &publisher, &permit, &other, request.id).await,
            decline(
                &s.db,
                &Config::default(),
                &publisher,
                &permit,
                &other,
                request.id,
                None,
            )
            .await,
            withdraw(&s.db, &publisher, &coachee, &other, request.id).await,
        ] {
            assert_eq!(refusal(err.expect_err("refused")).0, 404);
        }
        let seen = mark_seen(&s.db, &coachee, &other, request.id)
            .await
            .expect_err("refused");
        assert_eq!(refusal(seen).0, 404);
        assert_eq!(
            move_request(&s.db, request.id).await.status,
            Status::Pending
        );
    })
    .await;
}

#[tokio::test]
async fn the_requester_marks_an_answer_seen_once() {
    within_time_limit(async {
        let s = upcoming().await;
        let request = s.ask_later(TimeDelta::hours(2)).await.expect("asked");
        s.decline(request.id, None)
            .await
            .expect("the request is declined");

        let by_coach = s.mark_seen(s.coach, request.id).await.expect_err("refused");
        assert_eq!(refusal(by_coach).0, 403);
        assert_eq!(
            move_request(&s.db, request.id).await.requester_seen_at,
            None
        );

        s.mark_seen(s.coachee, request.id)
            .await
            .expect("marked seen");
        let first_seen = move_request(&s.db, request.id).await.requester_seen_at;
        assert!(first_seen.is_some());

        s.mark_seen(s.coachee, request.id)
            .await
            .expect("marked seen again");
        assert_eq!(
            move_request(&s.db, request.id).await.requester_seen_at,
            first_seen
        );
    })
    .await;
}

#[tokio::test]
async fn marking_a_pending_request_seen_does_not_hide_its_later_answer() {
    within_time_limit(async {
        let s = upcoming().await;
        let request = s.ask_later(TimeDelta::hours(2)).await.expect("asked");
        s.mark_seen(s.coachee, request.id)
            .await
            .expect("a pending request marks seen as a no-op");
        s.decline(request.id, Some("That week is full".to_string()))
            .await
            .expect("the request is declined");

        let decline = s.shown_to(s.coachee).await.expect("the decline shows");
        assert_eq!(
            (decline.id, decline.status, decline.answer_note.as_deref()),
            (request.id, Status::Declined, Some("That week is full"))
        );
    })
    .await;
}

/// The recipient and HTML of each outbox row, each a `kind` email in the relationship's
/// conversation.
async fn move_emails(s: &Scene, kind: &str) -> Vec<(Id, String)> {
    emails(&s.db)
        .await
        .into_iter()
        .map(|(row, email)| {
            assert_eq!(
                (row.kind.as_str(), row.subject_key),
                (kind, format!("coaching_relationship/{}", s.relationship_id))
            );
            (row.recipient_user_id, email.html)
        })
        .collect()
}

/// The recipient and HTML of the only outbox row, a `kind` email as [`move_emails`] reads it.
async fn only_email(s: &Scene, kind: &str) -> (Id, String) {
    let [email] = <[_; 1]>::try_from(move_emails(s, kind).await)
        .unwrap_or_else(|emails| panic!("one email, not {emails:?}"));
    email
}

#[tokio::test]
async fn declining_emails_the_requester_the_note_escaped() {
    within_time_limit(async {
        let s = upcoming().await;
        let request = s.ask_later(TimeDelta::hours(2)).await.expect("asked");

        s.decline(request.id, Some("<b>That week</b> is full".into()))
            .await
            .expect("declined");

        let (recipient, html) = only_email(&s, "move_declined").await;
        assert_eq!(recipient, s.coachee);
        assert!(
            html.contains("&lt;b&gt;That week&lt;/b&gt; is full"),
            "{html}"
        );
        assert!(!html.contains("<b>That week"), "{html}");
    })
    .await;
}

#[tokio::test]
async fn declining_with_a_blank_note_emails_no_note() {
    within_time_limit(async {
        let s = upcoming().await;
        let request = s.ask_later(TimeDelta::hours(2)).await.expect("asked");

        s.decline(request.id, Some("  ".into()))
            .await
            .expect("declined");

        let (recipient, html) = only_email(&s, "move_declined").await;
        assert_eq!(recipient, s.coachee);
        assert!(!html.contains("Note from"), "{html}");
    })
    .await;
}

#[tokio::test]
async fn a_refused_decline_emails_nobody() {
    within_time_limit(async {
        let s = upcoming().await;
        let withdrawn = s.ask_later(TimeDelta::hours(2)).await.expect("asked");
        s.withdraw(s.coachee, withdrawn.id)
            .await
            .expect("withdrawn");

        let err = s.decline(withdrawn.id, None).await.expect_err("refused");

        assert_eq!(
            refusal_reason(err),
            (409, "move_request_not_pending".to_string())
        );
        assert_eq!(move_emails(&s, "move_declined").await, Vec::new());
    })
    .await;
}

#[tokio::test]
async fn declining_twice_emails_the_requester_once() {
    within_time_limit(async {
        let s = upcoming().await;
        let request = s.ask_later(TimeDelta::hours(2)).await.expect("asked");

        s.decline(request.id, None).await.expect("declined");
        s.decline(request.id, None)
            .await
            .expect_err("already declined");

        let recipients: Vec<Id> = move_emails(&s, "move_declined")
            .await
            .into_iter()
            .map(|(recipient, _)| recipient)
            .collect();
        assert_eq!(recipients, [s.coachee]);
    })
    .await;
}

#[tokio::test]
async fn a_requester_who_left_the_organization_is_declined_without_an_email() {
    within_time_limit(async {
        let s = upcoming().await;
        let request = s.ask_later(TimeDelta::hours(2)).await.expect("asked");
        remove_roles(&s.db, s.coachee, s.organization_id).await;

        let declined = s.decline(request.id, None).await.expect("declined");

        assert_eq!(declined.status, Status::Declined);
        assert_eq!(move_emails(&s, "move_declined").await, Vec::new());
    })
    .await;
}

#[tokio::test]
async fn a_direct_move_elsewhere_lapses_the_request_and_shows_its_requester_until_seen() {
    within_time_limit(async {
        let s = upcoming().await;
        let request = s.ask_later(TimeDelta::hours(2)).await.expect("asked");
        let elsewhere = s.session().await.date + TimeDelta::hours(5);

        s.coach_moves_to(elsewhere).await;

        let row = move_request(&s.db, request.id).await;
        assert_eq!(row.status, Status::Lapsed);
        assert_eq!(row.answered_by_user_id, None);
        let shown = s.shown_to(s.coachee).await.expect("the requester sees it");
        assert_eq!((shown.id, shown.status), (request.id, Status::Lapsed));
        assert_eq!(s.shown_to(s.coach).await, None);

        s.mark_seen(s.coachee, request.id)
            .await
            .expect("marked seen");
        assert_eq!(s.shown_to(s.coachee).await, None);
    })
    .await;
}

#[tokio::test]
async fn moving_a_started_session_lapses_its_request_without_telling_the_requester() {
    within_time_limit(async {
        let s = scene(-TimeDelta::hours(1)).await;
        let started = s.session().await.date;
        let request = request_move(
            &s.db,
            s.session_id,
            s.coachee,
            started + TimeDelta::days(1),
            None,
        )
        .await
        .expect("asked");

        s.coach_moves_to(started + TimeDelta::days(2)).await;

        assert_eq!(move_request(&s.db, request.id).await.status, Status::Lapsed);
        assert_eq!(s.shown_to(s.coachee).await, None);
    })
    .await;
}

#[tokio::test]
async fn moving_a_started_session_to_its_requested_start_accepts_the_request() {
    within_time_limit(async {
        let s = scene(-TimeDelta::hours(1)).await;
        let started = s.session().await.date;
        let request = request_move(
            &s.db,
            s.session_id,
            s.coachee,
            started + TimeDelta::days(1),
            None,
        )
        .await
        .expect("asked");

        s.coach_moves_to(request.requested_start).await;

        assert_eq!(
            move_request(&s.db, request.id).await.status,
            Status::Accepted
        );
    })
    .await;
}

#[tokio::test]
async fn a_move_undone_back_to_the_asked_start_shows_the_requester_nothing() {
    within_time_limit(async {
        let s = upcoming().await;
        let original = s.session().await.date;
        let request = s.ask_later(TimeDelta::hours(2)).await.expect("asked");

        s.coach_moves_to(original + TimeDelta::hours(5)).await;
        s.coach_moves_to(original).await;

        assert_eq!(move_request(&s.db, request.id).await.status, Status::Lapsed);
        assert_eq!(s.shown_to(s.coachee).await, None);
    })
    .await;
}

#[tokio::test]
async fn a_newer_withdrawn_request_hides_an_older_one_a_move_lapsed() {
    within_time_limit(async {
        let s = upcoming().await;
        let lapsed = s.ask_later(TimeDelta::hours(2)).await.expect("asked");
        s.coach_moves_to(s.session().await.date + TimeDelta::hours(5))
            .await;
        let newer = s.ask_later(TimeDelta::hours(3)).await.expect("asked again");

        s.withdraw(s.coachee, newer.id).await.expect("withdrawn");

        assert_eq!(move_request(&s.db, lapsed.id).await.status, Status::Lapsed);
        assert_eq!(s.shown_to(s.coachee).await, None);
    })
    .await;
}

#[tokio::test]
async fn each_request_records_when_the_session_started_as_it_was_asked() {
    within_time_limit(async {
        let s = upcoming().await;
        let original = s.session().await.date;
        let first = s.ask_later(TimeDelta::hours(2)).await.expect("asked");
        let moved = original + TimeDelta::hours(5);
        s.coach_moves_to(moved).await;

        let second = s.ask_later(TimeDelta::hours(2)).await.expect("asked again");
        let replacing = s.ask_later(TimeDelta::hours(3)).await.expect("replaced");

        assert_eq!(
            move_request(&s.db, first.id).await.session_start_at_request,
            original
        );
        assert_eq!(
            move_request(&s.db, second.id).await.status,
            Status::Withdrawn
        );
        assert_eq!(
            move_request(&s.db, replacing.id)
                .await
                .session_start_at_request,
            moved
        );
    })
    .await;
}

#[tokio::test]
async fn starts_are_stored_on_the_minute_so_a_direct_move_to_the_asked_minute_accepts_it() {
    within_time_limit(async {
        let s = upcoming().await;
        let date = s.session().await.date;
        let on_the_minute = (date + TimeDelta::hours(2))
            .duration_trunc(TimeDelta::minutes(1))
            .expect("truncates");
        let asked = on_the_minute + TimeDelta::seconds(30);

        let request = s.ask_later(asked - date).await.expect("asked");
        assert_eq!(request.requested_start, on_the_minute);
        assert_eq!(
            move_request(&s.db, request.id).await.requested_start,
            on_the_minute
        );

        s.coach_moves_to(asked).await;
        assert_eq!(s.session().await.date, on_the_minute);
        assert_eq!(
            move_request(&s.db, request.id).await.status,
            Status::Accepted
        );
    })
    .await;
}

#[tokio::test]
async fn a_direct_move_to_the_requested_start_accepts_the_request() {
    within_time_limit(async {
        let s = upcoming().await;
        let request = s.ask_later(TimeDelta::hours(2)).await.expect("asked");

        s.coach_moves_to(request.requested_start).await;

        let row = move_request(&s.db, request.id).await;
        assert_eq!(row.status, Status::Accepted);
        assert_eq!(row.answered_by_user_id, Some(s.coach));
        assert_eq!(
            seen_by(&s.db, &[s.session_id], s.coachee).await,
            BTreeMap::from([(s.session_id, request.id)])
        );
        assert_eq!(
            seen_by(&s.db, &[s.session_id], s.coach).await,
            BTreeMap::new()
        );
    })
    .await;
}

#[tokio::test]
async fn changing_only_the_length_keeps_the_request_pending() {
    within_time_limit(async {
        let s = upcoming().await;
        let request = s.ask_later(TimeDelta::hours(2)).await.expect("asked");

        coach_edits(&s, set("duration_minutes", Value::SmallInt(Some(45)))).await;

        assert_eq!(s.session().await.duration_minutes, 45);
        assert_eq!(
            move_request(&s.db, request.id).await.status,
            Status::Pending
        );
    })
    .await;
}

#[tokio::test]
async fn a_following_reschedule_lapses_requests_on_the_sessions_it_moves_only() {
    within_time_limit(async {
        let s = upcoming().await;
        let (series_id, sessions) = s.weekly_series().await;
        let kept = s.coachee_asks(&sessions[0], TimeDelta::days(1)).await;
        let moved = s.coachee_asks(&sessions[2], TimeDelta::days(1)).await;

        s.coach_reschedules_following(series_id, &sessions[1], TimeDelta::hours(1))
            .await;

        assert_eq!(move_request(&s.db, kept.id).await.status, Status::Pending);
        assert_eq!(move_request(&s.db, moved.id).await.status, Status::Lapsed);
        let shown = shown_move_request(&s.db, sessions[2].id, s.coachee).await;
        assert_eq!(
            shown.map(|request| (request.id, request.status)),
            Some((moved.id, Status::Lapsed))
        );
    })
    .await;
}

#[tokio::test]
async fn a_following_reschedule_to_the_asked_starts_accepts_every_request_it_meets() {
    within_time_limit(async {
        let s = upcoming().await;
        let (series_id, sessions) = s.weekly_series().await;
        let met = [
            s.coachee_asks(&sessions[1], TimeDelta::hours(1)).await,
            s.coachee_asks(&sessions[2], TimeDelta::hours(1)).await,
        ];

        s.coach_reschedules_following(series_id, &sessions[1], TimeDelta::hours(1))
            .await;

        for request in met {
            let answered = move_request(&s.db, request.id).await;
            assert_eq!(answered.status, Status::Accepted);
            assert_eq!(answered.answered_by_user_id, Some(s.coach));
        }
    })
    .await;
}

#[tokio::test]
async fn cancelling_a_session_with_a_pending_request_removes_the_request() {
    within_time_limit(async {
        let s = upcoming().await;
        let request = s.ask_later(TimeDelta::hours(2)).await.expect("asked");

        with_permit::delete(
            &s.db,
            &Config::default(),
            &EventPublisher::new(),
            &MemoryRecorder::default(),
            &s.scheduling_permit().await,
            &s.session().await,
        )
        .await
        .expect("the session is cancelled");

        assert_eq!(statuses(&s.db).await, BTreeMap::new());
        assert!(!statuses(&s.db).await.contains_key(&request.id));
    })
    .await;
}

#[tokio::test]
async fn nobody_is_shown_a_pending_request_once_its_session_started() {
    within_time_limit(async {
        let s = upcoming().await;
        s.ask_later(TimeDelta::hours(2)).await.expect("asked");
        let upcoming_session = s.session().await;
        let mut started = upcoming_session.clone();
        started.date = Utc::now().naive_utc() - TimeDelta::minutes(1);
        let seen = |session: &coaching_sessions::Model| {
            let (db, session) = (&s.db, session.clone());
            async move {
                coaching_session_move_request::find_shown_to(db, s.coachee, [&session])
                    .await
                    .expect("the requests read")
                    .into_keys()
                    .collect::<BTreeSet<_>>()
            }
        };

        assert_eq!(
            seen(&upcoming_session).await,
            BTreeSet::from([s.session_id])
        );
        assert_eq!(seen(&started).await, BTreeSet::new());
    })
    .await;
}

#[tokio::test]
async fn an_unseen_accept_still_shows_its_requester_once_the_session_started() {
    within_time_limit(async {
        let db = database().await;
        let (session_id, requester_id) = seed_coaching_session(&db).await;
        let accepted =
            seed_request(&db, session_id, requester_id, Status::Accepted, minute(0)).await;
        let started = coaching_sessions::Model {
            date: Utc::now().naive_utc() - TimeDelta::minutes(1),
            ..entity_api::coaching_session::find_by_id(&db, session_id)
                .await
                .expect("the session reads")
        };

        let shown = coaching_session_move_request::find_shown_to(&db, requester_id, [&started])
            .await
            .expect("the requests read");

        assert_eq!(
            shown.get(&session_id).map(|request| request.id),
            Some(accepted.id)
        );
    })
    .await;
}

#[tokio::test]
async fn the_relationship_read_carries_the_coachs_notice() {
    within_time_limit(async {
        let s = upcoming().await;
        s.set_coach_notice(48).await;

        let read = get_relationship_with_user_names_for_caller(
            &s.db,
            &s.user(s.coachee).await,
            s.relationship_id,
        )
        .await
        .expect("the relationship reads")
        .expect("the relationship exists");

        assert_eq!(read.coach_reschedule_notice_hours, 48);
        let wire = serde_json::to_value(&read).expect("serializes");
        assert_eq!(wire["reschedule_notice_hours"], 48);
    })
    .await;
}

/// Every status a request can end in.
const ENDED: [Status; 4] = [
    Status::Accepted,
    Status::Declined,
    Status::Withdrawn,
    Status::Lapsed,
];

/// How long a request waits before its coach is owed an email, in the coach notice tests.
const SETTLE: TimeDelta = TimeDelta::minutes(10);

impl Scene {
    /// A request on the scene's session by its coachee in `status`, made `ago` before now.
    async fn request_made(&self, status: Status, ago: TimeDelta) -> Model {
        self.request_on(self.session_id, status, ago).await
    }

    /// A request on `session_id` by the scene's coachee in `status`, made `ago` before now.
    async fn request_on(&self, session_id: Id, status: Status, ago: TimeDelta) -> Model {
        seed_request(&self.db, session_id, self.coachee, status, Utc::now() - ago).await
    }

    /// Another session of the scene's relationship, a week out.
    async fn another_session(&self) -> Id {
        seed_session_starting_in(&self.db, self.relationship_id, TimeDelta::days(7)).await
    }

    /// The requests whose coach is owed an email now, at most `limit`.
    async fn due_coach_notices(&self, limit: u64) -> Vec<Id> {
        coaching_session_move_request::find_due_coach_notices(
            &self.db,
            Utc::now().naive_utc(),
            SETTLE,
            limit,
        )
        .await
        .expect("the due notices read")
    }
}

#[tokio::test]
async fn a_request_pending_past_the_settle_is_due_and_a_newer_one_is_not() {
    within_time_limit(async {
        let s = upcoming().await;
        let settled = s
            .request_made(Status::Pending, SETTLE + TimeDelta::minutes(1))
            .await;
        let newer_session = s.another_session().await;
        s.request_on(
            newer_session,
            Status::Pending,
            SETTLE - TimeDelta::minutes(1),
        )
        .await;

        assert_eq!(s.due_coach_notices(10).await, vec![settled.id]);
    })
    .await;
}

#[tokio::test]
async fn a_request_whose_coach_was_emailed_is_not_due() {
    within_time_limit(async {
        let s = upcoming().await;
        let request = s.request_made(Status::Pending, TimeDelta::hours(1)).await;

        coaching_session_move_request::mark_coach_notified(&s.db, request.id)
            .await
            .expect("the coach is marked emailed");

        assert_eq!(s.due_coach_notices(10).await, Vec::<Id>::new());
    })
    .await;
}

#[tokio::test]
async fn an_ended_request_is_not_due() {
    within_time_limit(async {
        let s = upcoming().await;
        for status in ENDED {
            let session_id = s.another_session().await;
            s.request_on(session_id, status, TimeDelta::hours(1)).await;
        }

        assert_eq!(s.due_coach_notices(10).await, Vec::<Id>::new());
    })
    .await;
}

#[tokio::test]
async fn a_request_on_a_started_session_is_not_due() {
    within_time_limit(async {
        let s = scene(-TimeDelta::minutes(5)).await;
        s.request_made(Status::Pending, TimeDelta::hours(1)).await;

        assert_eq!(s.due_coach_notices(10).await, Vec::<Id>::new());
    })
    .await;
}

#[tokio::test]
async fn a_request_is_not_due_once_the_coach_left_the_organization() {
    within_time_limit(async {
        let s = upcoming().await;
        s.request_made(Status::Pending, TimeDelta::hours(1)).await;

        remove_roles(&s.db, s.coach, s.organization_id).await;

        assert_eq!(s.due_coach_notices(10).await, Vec::<Id>::new());
    })
    .await;
}

#[tokio::test]
async fn a_request_is_not_due_once_the_coachee_left_the_organization() {
    within_time_limit(async {
        let s = upcoming().await;
        s.request_made(Status::Pending, TimeDelta::hours(1)).await;

        remove_roles(&s.db, s.coachee, s.organization_id).await;

        assert_eq!(s.due_coach_notices(10).await, Vec::<Id>::new());
    })
    .await;
}

#[tokio::test]
async fn a_request_on_a_session_with_an_untold_schedule_change_is_not_due() {
    within_time_limit(async {
        let s = upcoming().await;
        s.request_made(Status::Pending, TimeDelta::hours(1)).await;

        record_move(&s.db, &s.session().await).await;

        assert_eq!(s.due_coach_notices(10).await, Vec::<Id>::new());
    })
    .await;
}

#[tokio::test]
async fn due_requests_come_oldest_first_up_to_the_limit() {
    within_time_limit(async {
        let s = upcoming().await;
        let mut made = Vec::new();
        for hours_ago in [1, 3, 2] {
            let session_id = s.another_session().await;
            made.push(
                s.request_on(session_id, Status::Pending, TimeDelta::hours(hours_ago))
                    .await
                    .id,
            );
        }

        assert_eq!(s.due_coach_notices(2).await, vec![made[1], made[2]]);
    })
    .await;
}

#[tokio::test]
async fn marking_the_coach_emailed_stamps_once() {
    within_time_limit(async {
        let s = upcoming().await;
        let request = s.request_made(Status::Pending, TimeDelta::hours(1)).await;

        coaching_session_move_request::mark_coach_notified(&s.db, request.id)
            .await
            .expect("the coach is marked emailed");
        let first = move_request(&s.db, request.id).await.coach_notified_at;
        let again = coaching_session_move_request::mark_coach_notified(&s.db, request.id)
            .await
            .expect_err("the coach is marked emailed only once");

        assert!(first.is_some());
        assert_eq!(again.error_kind, EntityApiErrorKind::RecordNotFound);
        assert_eq!(
            move_request(&s.db, request.id).await.coach_notified_at,
            first
        );
    })
    .await;
}

#[tokio::test]
async fn marking_the_coach_emailed_refuses_a_request_that_ended() {
    within_time_limit(async {
        let s = upcoming().await;
        let request = s.request_made(Status::Pending, TimeDelta::hours(1)).await;

        coaching_session_move_request::withdraw(&s.db, pending(request.clone()))
            .await
            .expect("the request is withdrawn");
        let refused = coaching_session_move_request::mark_coach_notified(&s.db, request.id)
            .await
            .expect_err("an ended request is not marked");

        assert_eq!(refused.error_kind, EntityApiErrorKind::RecordNotFound);
        assert_eq!(
            move_request(&s.db, request.id).await.coach_notified_at,
            None
        );
    })
    .await;
}

/// Older than [`SETTLE`] and the sweep's default settle period, so a request made this long
/// ago is owed its email.
const PAST_THE_SETTLE: TimeDelta = TimeDelta::minutes(11);

impl Scene {
    /// One tick of the pending reschedule sweep under `config`; returns how many it handled of
    /// those it tried.
    async fn sweep_with(&self, config: Config) -> (u64, u64) {
        pending_reschedule_tick(self.db.clone(), config).await.1
    }

    /// One tick of the pending reschedule sweep on a stack that composes email.
    async fn sweep(&self) -> (u64, u64) {
        self.sweep_with(composing()).await
    }

    /// Emails request `request_id`'s coach as the sweep would, past its owed read.
    async fn notify_coach(&self, request_id: Id) {
        notify_coach(&self.db, &composing(), request_id)
            .await
            .expect("the coach notice is handled");
    }

    /// When request `request_id`'s coach was recorded emailed.
    async fn coach_notified_at(&self, request_id: Id) -> Option<DateTime<FixedOffset>> {
        move_request(&self.db, request_id).await.coach_notified_at
    }

    /// Writes `changes` to request `request_id`.
    async fn change_request(
        &self,
        request_id: Id,
        changes: coaching_session_move_requests::ActiveModel,
    ) {
        change_move_request(&self.db, request_id, changes).await;
    }

    /// Makes request `request_id` `ago` old.
    async fn age(&self, request_id: Id, ago: TimeDelta) {
        self.change_request(
            request_id,
            coaching_session_move_requests::ActiveModel {
                created_at: Set((Utc::now() - ago).into()),
                ..Default::default()
            },
        )
        .await;
    }
}

/// The move-requested emails' recipients and HTML.
async fn requested_emails(s: &Scene) -> Vec<(Id, String)> {
    move_emails(s, "move_requested").await
}

#[tokio::test]
async fn a_settled_request_emails_its_coach_once_with_the_note_escaped() {
    within_time_limit(async {
        let s = upcoming().await;
        let request = s.request_made(Status::Pending, PAST_THE_SETTLE).await;
        s.change_request(
            request.id,
            coaching_session_move_requests::ActiveModel {
                note: Set(Some("<b>Tuesday</b> works".into())),
                ..Default::default()
            },
        )
        .await;

        assert_eq!(s.sweep().await, (1, 1));
        let (recipient, html) = only_email(&s, "move_requested").await;
        assert_eq!(recipient, s.coach);
        assert!(html.contains("&lt;b&gt;Tuesday&lt;/b&gt; works"), "{html}");
        assert!(!html.contains("<b>Tuesday"), "{html}");
        let deadlines: Vec<_> = rows(&s.db)
            .await
            .into_iter()
            .map(|row| row.deadline)
            .collect();
        assert_eq!(deadlines, [Some(s.session().await.date)]);
        assert!(s.coach_notified_at(request.id).await.is_some());

        assert_eq!(s.sweep().await, (0, 0));
        assert_eq!(requested_emails(&s).await.len(), 1);
    })
    .await;
}

#[tokio::test]
async fn a_request_to_move_earlier_is_never_sent_once_the_requested_start_passes() {
    within_time_limit(async {
        let s = upcoming().await;
        let request = s.request_made(Status::Pending, PAST_THE_SETTLE).await;
        let earlier = s.session().await.date - TimeDelta::days(2);
        set_requested_start(&s.db, request.id, earlier).await;

        assert_eq!(s.sweep().await, (1, 1));

        let deadlines: Vec<_> = rows(&s.db)
            .await
            .into_iter()
            .map(|row| row.deadline)
            .collect();
        assert_eq!(deadlines, [Some(earlier)]);
    })
    .await;
}

#[tokio::test]
async fn a_request_inside_the_settle_is_not_emailed_yet() {
    within_time_limit(async {
        let s = upcoming().await;
        let request = s.request_made(Status::Pending, TimeDelta::seconds(5)).await;

        assert_eq!(s.sweep().await, (0, 0));
        assert_eq!(requested_emails(&s).await, Vec::new());
        assert_eq!(s.coach_notified_at(request.id).await, None);
    })
    .await;
}

#[tokio::test]
async fn a_request_replaced_quickly_emails_once_about_the_newer_one_once_it_settles() {
    within_time_limit(async {
        let s = upcoming().await;
        let first = s.ask_later(TimeDelta::hours(2)).await.expect("asked");
        let second = s.ask_later(TimeDelta::hours(3)).await.expect("asked again");

        assert_eq!(s.sweep().await, (0, 0));
        s.age(second.id, PAST_THE_SETTLE).await;
        s.age(first.id, PAST_THE_SETTLE).await;
        assert_eq!(s.sweep().await, (1, 1));

        assert_eq!(requested_emails(&s).await.len(), 1);
        assert_eq!(s.coach_notified_at(first.id).await, None);
        assert!(s.coach_notified_at(second.id).await.is_some());
    })
    .await;
}

#[tokio::test]
async fn a_request_that_ended_before_its_write_is_not_emailed() {
    within_time_limit(async {
        let s = upcoming().await;
        for _ in ENDED {
            let session_id = s.another_session().await;
            s.request_on(session_id, Status::Pending, PAST_THE_SETTLE)
                .await;
        }
        let due = s.due_coach_notices(10).await;
        assert_eq!(due.len(), ENDED.len());

        for (id, status) in due.iter().zip(ENDED) {
            s.change_request(
                *id,
                coaching_session_move_requests::ActiveModel {
                    status: Set(status),
                    ..Default::default()
                },
            )
            .await;
            s.notify_coach(*id).await;
        }

        assert_eq!(requested_emails(&s).await, Vec::new());
        for id in due {
            assert_eq!(s.coach_notified_at(id).await, None);
        }
    })
    .await;
}

#[tokio::test]
async fn a_request_on_a_started_session_is_not_emailed() {
    within_time_limit(async {
        let s = scene(-TimeDelta::minutes(5)).await;
        let request = s.request_made(Status::Pending, PAST_THE_SETTLE).await;

        s.notify_coach(request.id).await;

        assert_eq!(requested_emails(&s).await, Vec::new());
        assert_eq!(s.coach_notified_at(request.id).await, None);
    })
    .await;
}

#[tokio::test]
async fn a_request_whose_requested_start_passed_is_not_emailed() {
    within_time_limit(async {
        let s = upcoming().await;
        let request = s.request_made(Status::Pending, PAST_THE_SETTLE).await;
        set_requested_start(
            &s.db,
            request.id,
            Utc::now().naive_utc() - TimeDelta::hours(1),
        )
        .await;

        assert_eq!(s.sweep().await, (0, 0));
        s.notify_coach(request.id).await;

        assert_eq!(requested_emails(&s).await, Vec::new());
        assert_eq!(s.coach_notified_at(request.id).await, None);
    })
    .await;
}

#[tokio::test]
async fn a_request_is_not_emailed_once_either_participant_left_the_organization() {
    within_time_limit(async {
        for left in [Seat::CoachId, Seat::CoacheeId] {
            let s = upcoming().await;
            let request = s.request_made(Status::Pending, PAST_THE_SETTLE).await;
            let user_id = match left {
                Seat::CoachId => s.coach,
                Seat::CoacheeId => s.coachee,
            };
            remove_roles(&s.db, user_id, s.organization_id).await;

            s.notify_coach(request.id).await;

            assert_eq!(requested_emails(&s).await, Vec::new(), "{left:?}");
            assert_eq!(s.coach_notified_at(request.id).await, None, "{left:?}");
        }
    })
    .await;
}

#[tokio::test]
async fn a_request_waits_out_an_untold_schedule_change() {
    within_time_limit(async {
        let s = upcoming().await;
        let request = s.request_made(Status::Pending, PAST_THE_SETTLE).await;
        record_move(&s.db, &s.session().await).await;

        s.notify_coach(request.id).await;
        assert_eq!(requested_emails(&s).await, Vec::new());
        assert_eq!(s.coach_notified_at(request.id).await, None);

        coaching_session_pending_reschedule::clear(&s.db, s.session_id)
            .await
            .expect("the change is told");
        s.notify_coach(request.id).await;
        assert_eq!(requested_emails(&s).await.len(), 1);
    })
    .await;
}

#[tokio::test]
async fn a_request_whose_session_was_deleted_is_handled() {
    within_time_limit(async {
        let s = upcoming().await;
        let request = s.request_made(Status::Pending, PAST_THE_SETTLE).await;
        coaching_sessions::Entity::delete_by_id(s.session_id)
            .exec(&s.db)
            .await
            .expect("the session is deleted");

        s.notify_coach(request.id).await;
        notify_coach(&s.db, &composing(), Id::new_v4())
            .await
            .expect("a request that is gone is handled");

        assert_eq!(requested_emails(&s).await, Vec::new());
    })
    .await;
}

#[tokio::test]
async fn with_no_email_to_compose_no_coach_is_emailed_or_marked() {
    within_time_limit(async {
        let s = upcoming().await;
        let request = s.request_made(Status::Pending, PAST_THE_SETTLE).await;

        assert_eq!(s.sweep_with(Config::from_args(["test"])).await, (0, 0));

        assert_eq!(requested_emails(&s).await, Vec::new());
        assert_eq!(s.coach_notified_at(request.id).await, None);
    })
    .await;
}

/// The migration marks every request that existed before it handled, so none is emailed.
#[tokio::test]
async fn a_request_already_marked_handled_is_never_emailed() {
    within_time_limit(async {
        let s = upcoming().await;
        let request = s.request_made(Status::Pending, TimeDelta::days(1)).await;
        let handled_at = (Utc::now() - TimeDelta::hours(1)).fixed_offset();
        s.change_request(
            request.id,
            coaching_session_move_requests::ActiveModel {
                coach_notified_at: Set(Some(handled_at)),
                ..Default::default()
            },
        )
        .await;

        assert_eq!(s.sweep().await, (0, 0));
        s.notify_coach(request.id).await;

        assert_eq!(requested_emails(&s).await, Vec::new());
        assert_eq!(s.coach_notified_at(request.id).await, Some(handled_at));
    })
    .await;
}

#[tokio::test]
async fn a_request_whose_email_can_never_be_built_is_recorded_handled_and_holds_back_no_newer_one()
{
    within_time_limit(async {
        let s = upcoming().await;
        let broken = s
            .request_made(Status::Pending, PAST_THE_SETTLE + TimeDelta::hours(1))
            .await;
        let other_coach = seed_user(&s.db).await;
        seed_membership(&s.db, other_coach, s.organization_id).await;
        let other = seed_relationship(&s.db, s.organization_id, other_coach, s.coachee).await;
        let other_session = seed_session_starting_in(&s.db, other, TimeDelta::days(7)).await;
        let newer = s
            .request_on(other_session, Status::Pending, PAST_THE_SETTLE)
            .await;
        // Orphan the first request's coach so its email names a user that is missing.
        s.db.execute_unprepared("PRAGMA foreign_keys = OFF")
            .await
            .expect("foreign keys are paused");
        users::Entity::delete_by_id(s.coach)
            .exec(&s.db)
            .await
            .expect("the coach is deleted");
        s.db.execute_unprepared("PRAGMA foreign_keys = ON")
            .await
            .expect("foreign keys are restored");

        assert_eq!(s.sweep().await, (2, 2));

        let recipients: Vec<Id> = rows(&s.db)
            .await
            .into_iter()
            .map(|row| row.recipient_user_id)
            .collect();
        assert_eq!(recipients, [other_coach]);
        assert!(s.coach_notified_at(broken.id).await.is_some());
        assert!(s.coach_notified_at(newer.id).await.is_some());
        assert_eq!(s.sweep().await, (0, 0));
    })
    .await;
}

#[tokio::test]
async fn a_database_failure_leaves_the_request_owed() {
    within_time_limit(async {
        let s = upcoming().await;
        let request = s.request_made(Status::Pending, PAST_THE_SETTLE).await;
        s.db.execute_unprepared("DROP TABLE refactor_platform.email_outbox")
            .await
            .expect("the outbox is dropped");

        notify_coach(&s.db, &composing(), request.id)
            .await
            .expect_err("the outbox write fails");

        assert_eq!(s.coach_notified_at(request.id).await, None);
        assert_eq!(s.due_coach_notices(10).await, vec![request.id]);
    })
    .await;
}
