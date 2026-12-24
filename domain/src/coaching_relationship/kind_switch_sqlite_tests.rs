//! What a confirmed switch writes when the relationship changed after it was first read, and
//! what it does to pending move and session requests.

use sea_orm::{ActiveModelTrait, IntoActiveModel, Set};

use super::*;
use crate::duration::Duration;
use crate::error::EntityErrorKind;
use crate::requests::Status;
use crate::test_utils::audit_event::MemoryRecorder;
use crate::test_utils::events::{recording_publisher, sessions_changed};
use crate::test_utils::sqlite::fixture::{make_colleagues, request_move, seed_session_starting_in};
use crate::test_utils::sqlite::read_back::{
    move_request, pending_invites, relationship_row, reminders_sent, session_request,
    session_schedule, shown_move_request,
};
use crate::test_utils::sqlite::{
    a_month_ahead, database, mirror_migration_defaults, seed_fixture, within_time_limit, Caller,
    Fixture,
};

/// The seeded fixture, and R1 as it stood before the test changed anything.
async fn seeded() -> (DatabaseConnection, Fixture, Model) {
    let db = database().await;
    mirror_migration_defaults(&db).await;
    let fixture = seed_fixture(&db).await;
    let r1 = relationship_row(&db, fixture.r1).await.expect("R1 exists");
    (db, fixture, r1)
}

fn confirmed(kind: Kind, coach_id: Option<Id>) -> Request {
    Request {
        kind,
        coach_id,
        confirmed: true,
    }
}

#[tokio::test]
async fn a_switch_already_made_under_the_lock_writes_nothing() {
    within_time_limit(async {
        let (db, fixture, stale) = seeded().await;
        make_colleagues(&db, fixture.r1).await;
        let current = relationship_row(&db, fixture.r1).await;

        let applied = apply(
            &db,
            &Config::from_args(["test"]),
            &MemoryRecorder::default(),
            Actor::new(Id::new_v4()),
            &stale,
            confirmed(Kind::Colleague, None),
        )
        .await
        .expect("the switch applies");

        assert_eq!(applied, None);
        assert_eq!(relationship_row(&db, fixture.r1).await, current);
        assert_eq!(pending_invites(&db).await, BTreeSet::new());
    })
    .await;
}

#[tokio::test]
async fn a_switch_starts_from_the_relationship_as_it_stands_under_the_lock() {
    within_time_limit(async {
        let (db, fixture, stale) = seeded().await;
        let (coach, coachee) = (fixture.user(Caller::Coach), fixture.user(Caller::Coachee));
        make_colleagues(&db, fixture.r1).await;

        let Switched { before, after, .. } = apply(
            &db,
            &Config::from_args(["test"]),
            &MemoryRecorder::default(),
            Actor::new(Id::new_v4()),
            &stale,
            confirmed(Kind::Coaching, Some(coachee)),
        )
        .await
        .expect("the switch applies")
        .expect("the switch changes the relationship");

        assert_eq!(before.kind, Kind::Colleague, "read under the lock");
        assert_eq!(
            (after.kind, after.coach_id, after.coachee_id),
            (Kind::Coaching, coachee, coach)
        );
    })
    .await;
}

#[tokio::test]
async fn a_switch_suppresses_the_reminders_of_whom_it_newly_reminds_under_the_lock() {
    within_time_limit(async {
        let (db, fixture, _) = seeded().await;
        let coach = fixture.user(Caller::Coach);
        let imminent = seed_session_starting_in(&db, fixture.r1, TimeDelta::hours(2)).await;
        let (start, _) = session_schedule(&db, imminent)
            .await
            .expect("the session reads");
        make_colleagues(&db, fixture.r1).await;
        let stale = relationship_row(&db, fixture.r1).await.expect("R1 exists");
        // Switched back to coaching before the lock: the coach is no longer reminded.
        let mut coaching = stale.clone().into_active_model();
        coaching.kind = Set(Kind::Coaching);
        coaching.update(&db).await.expect("R1 is coaching again");

        apply(
            &db,
            &Config::from_args(["test"]),
            &MemoryRecorder::default(),
            Actor::new(Id::new_v4()),
            &stale,
            confirmed(Kind::Colleague, None),
        )
        .await
        .expect("the switch applies")
        .expect("the switch changes the relationship");

        assert_eq!(
            reminders_sent(&db, imminent).await,
            BTreeMap::from([(coach, start)]),
            "the coach is newly reminded as R1 stands under the lock, though not as first read"
        );
    })
    .await;
}

#[tokio::test]
async fn a_relationship_gone_under_the_lock_is_not_found() {
    within_time_limit(async {
        let (db, _, stale) = seeded().await;
        let gone = Model {
            id: Id::new_v4(),
            ..stale
        };

        let applied = apply(
            &db,
            &Config::from_args(["test"]),
            &MemoryRecorder::default(),
            Actor::new(Id::new_v4()),
            &gone,
            confirmed(Kind::Colleague, None),
        )
        .await;

        assert!(
            applied.as_ref().is_err_and(|e| e.error_kind
                == DomainErrorKind::Internal(InternalErrorKind::Entity(EntityErrorKind::NotFound))),
            "{applied:?}"
        );
        assert_eq!(pending_invites(&db).await, BTreeSet::new());
    })
    .await;
}

#[tokio::test]
async fn a_switch_lapses_its_relationships_pending_move_requests_only() {
    within_time_limit(async {
        let (db, fixture, r1) = seeded().await;
        let coachee = fixture.user(Caller::Coachee);
        let ten_days_out = (Utc::now() + TimeDelta::days(10)).naive_utc();
        let in_r1 = request_move(&db, fixture.s1, coachee, ten_days_out, None)
            .await
            .expect("asked in R1");
        let in_r2 = request_move(&db, fixture.s2, coachee, ten_days_out, None)
            .await
            .expect("asked in R2");

        let switched = apply(
            &db,
            &Config::from_args(["test"]),
            &MemoryRecorder::default(),
            Actor::new(Id::new_v4()),
            &r1,
            confirmed(Kind::Colleague, None),
        )
        .await
        .expect("the switch applies")
        .expect("the switch changes the relationship");

        assert_eq!(switched.lapsed_session_ids, vec![fixture.s1]);
        assert_eq!(move_request(&db, in_r1.id).await.status, Status::Lapsed);
        assert_eq!(move_request(&db, in_r2.id).await.status, Status::Pending);
        assert_eq!(
            shown_move_request(&db, fixture.s1, coachee).await,
            None,
            "a kind switch's lapse stays hidden"
        );

        coaching_sessions::ActiveModel {
            id: Set(fixture.s1),
            date: Set(ten_days_out + TimeDelta::hours(1)),
            ..Default::default()
        }
        .update(&db)
        .await
        .expect("S1 moves");
        assert_eq!(
            shown_move_request(&db, fixture.s1, coachee).await,
            None,
            "and stays hidden once the session moves"
        );
    })
    .await;
}

/// REQ-29, REQ-30
#[tokio::test]
async fn a_switch_silently_lapses_its_relationships_session_request_and_tells_the_members() {
    within_time_limit(async {
        let (db, fixture, _) = seeded().await;
        let coachee = fixture.user(Caller::Coachee);
        let request = coaching_session_request::create(
            &db,
            fixture.r1,
            coachee,
            a_month_ahead(),
            Duration::default(),
            None,
        )
        .await
        .expect("asked in R1");
        let admin = entity_api::user::find_by_id(&db, fixture.user(Caller::Admin))
            .await
            .expect("the admin reads");
        let (event_publisher, events) = recording_publisher();

        switch_for_caller(
            &db,
            &Config::from_args(["test"]),
            Reporters {
                recorder: &MemoryRecorder::default(),
                event_publisher: &event_publisher,
            },
            &admin,
            fixture.o1,
            fixture.r1,
            confirmed(Kind::Colleague, None),
        )
        .await
        .expect("the switch applies");

        let lapsed = session_request(&db, request.id).await;
        assert_eq!(lapsed.status, Status::Lapsed);
        assert!(lapsed.requester_seen_at.is_some(), "a silent lapse is seen");
        assert_eq!(
            sessions_changed(&events),
            vec![(fixture.r1, vec![fixture.user(Caller::Coach), coachee], true)]
        );
    })
    .await;
}
