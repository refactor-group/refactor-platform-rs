//! Who can read the other participant's last activity in a relationship, and what it shows.
//!
//! `web/src/test_utils/README.md` describes the people and the database.

use std::collections::BTreeSet;

use axum::http::{Method, StatusCode};
use chrono::{DateTime, FixedOffset};
use domain::test_utils::sqlite::fixture::{make_colleagues, seed_relationship};
use domain::test_utils::sqlite::{at, within_time_limit, Caller};
use domain::user_activity::Activity;
use domain::Id;

use crate::test_utils::sqlite::{
    assert_unknown_api_version_refused, field_names, id_at, seed_activity, seed_super_coaching,
    time, Reply, TestApp, NON_PARTICIPANTS,
};

/// The activity path of `relationship` under `organization_id`.
pub(crate) fn path(organization_id: Id, relationship: Id) -> String {
    format!("/organizations/{organization_id}/coaching_relationships/{relationship}/activity")
}

/// Seeds each caller as seen at the paired hour.
async fn seed_seen(app: &TestApp, seen: &[(Caller, u32)]) {
    let activities: Vec<Activity> = seen
        .iter()
        .map(|&(caller, hour)| Activity::seen(app.fixture.user(caller), at(hour)))
        .collect();
    seed_activity(app, &activities).await;
}

/// `caller` reads `relationship`'s activity under `organization_id`.
async fn read(app: &mut TestApp, caller: Caller, organization_id: Id, relationship: Id) -> Reply {
    app.send(
        caller,
        Method::GET,
        &path(organization_id, relationship),
        None,
    )
    .await
}

/// `caller` reads `relationship`'s activity under `organization_id`, expecting 200; the
/// participant named and their time.
async fn read_ok(
    app: &mut TestApp,
    caller: Caller,
    organization_id: Id,
    relationship: Id,
) -> (Id, Option<DateTime<FixedOffset>>) {
    let reply = read(app, caller, organization_id, relationship).await;
    assert_eq!(reply.status, StatusCode::OK, "{caller:?}: {}", reply.body);
    let data = &reply.body["data"];
    (id_at(data, "user_id"), time(data, "last_active_at"))
}

/// REL-25
#[tokio::test]
async fn participants_read_the_other_participants_activity() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        seed_seen(
            &app,
            &[
                (Caller::Coach, 1),
                (Caller::Coachee, 2),
                (Caller::OtherCoach, 3),
            ],
        )
        .await;
        let (o1, r1, r2) = (app.fixture.o1, app.fixture.r1, app.fixture.r2);
        let user = |caller| app.fixture.user(caller);
        let (coach, coachee, other_coach) = (
            user(Caller::Coach),
            user(Caller::Coachee),
            user(Caller::OtherCoach),
        );

        assert_eq!(
            read_ok(&mut app, Caller::Coach, o1, r1).await,
            (coachee, Some(at(2)))
        );
        assert_eq!(
            read_ok(&mut app, Caller::Coachee, o1, r1).await,
            (coach, Some(at(1)))
        );
        assert_eq!(
            read_ok(&mut app, Caller::Coachee, o1, r2).await,
            (other_coach, Some(at(3)))
        );

        let reply = read(&mut app, Caller::Coach, o1, r1).await;
        assert_eq!(
            field_names(&reply.body["data"]),
            BTreeSet::from(["last_active_at", "user_id"])
        );
    })
    .await;
}

/// REL-26
#[tokio::test]
async fn colleagues_read_each_others_activity() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let (o1, r1) = (app.fixture.o1, app.fixture.r1);
        make_colleagues(app.db(), r1).await;
        seed_seen(&app, &[(Caller::Coach, 1), (Caller::Coachee, 2)]).await;
        let (coach, coachee) = (
            app.fixture.user(Caller::Coach),
            app.fixture.user(Caller::Coachee),
        );

        assert_eq!(
            read_ok(&mut app, Caller::Coach, o1, r1).await,
            (coachee, Some(at(2)))
        );
        assert_eq!(
            read_ok(&mut app, Caller::Coachee, o1, r1).await,
            (coach, Some(at(1)))
        );
    })
    .await;
}

/// REL-27
#[tokio::test]
async fn a_participant_never_seen_reads_as_null() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        seed_seen(&app, &[(Caller::Coach, 1)]).await;
        let (o1, r1) = (app.fixture.o1, app.fixture.r1);
        let coachee = app.fixture.user(Caller::Coachee);

        assert_eq!(
            read_ok(&mut app, Caller::Coach, o1, r1).await,
            (coachee, None)
        );
    })
    .await;
}

/// REL-28
#[tokio::test]
async fn non_participants_cannot_read_a_relationships_activity() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        seed_seen(&app, &[(Caller::Coach, 1), (Caller::Coachee, 2)]).await;
        let (o1, r1) = (app.fixture.o1, app.fixture.r1);

        for caller in NON_PARTICIPANTS {
            let reply = read(&mut app, caller, o1, r1).await;
            assert_eq!(reply.status, StatusCode::FORBIDDEN, "{caller:?}");
        }
    })
    .await;
}

/// REL-29
#[tokio::test]
async fn a_removed_participant_cannot_read_the_activity() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        seed_seen(&app, &[(Caller::Coach, 1)]).await;
        let (o1, r3) = (app.fixture.o1, app.fixture.r3);

        let reply = read(&mut app, Caller::Removed, o1, r3).await;

        assert_eq!(reply.status, StatusCode::FORBIDDEN);
    })
    .await;
}

/// REL-30
#[tokio::test]
async fn a_removed_participant_reads_as_null() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        seed_seen(&app, &[(Caller::Removed, 4)]).await;
        let (o1, r3) = (app.fixture.o1, app.fixture.r3);
        let removed = app.fixture.user(Caller::Removed);

        assert_eq!(
            read_ok(&mut app, Caller::Coach, o1, r3).await,
            (removed, None)
        );
    })
    .await;
}

/// REL-31
#[tokio::test]
async fn a_relationship_not_at_the_path_is_not_found() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let (o1, o2, r1) = (app.fixture.o1, app.fixture.o2, app.fixture.r1);

        let reply = read(&mut app, Caller::Coach, o2, r1).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "R1 under O2");

        let reply = read(&mut app, Caller::Coach, o1, Id::new_v4()).await;
        assert_eq!(
            reply.status,
            StatusCode::NOT_FOUND,
            "an unknown relationship"
        );
    })
    .await;
}

/// REL-32
#[tokio::test]
async fn a_self_coach_reads_their_own_activity() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let (o1, coach) = (app.fixture.o1, app.fixture.user(Caller::Coach));
        let relationship = seed_relationship(app.db(), o1, coach, coach).await;
        seed_seen(&app, &[(Caller::Coach, 5)]).await;

        assert_eq!(
            read_ok(&mut app, Caller::Coach, o1, relationship).await,
            (coach, Some(at(5)))
        );
    })
    .await;
}

/// REL-33
#[tokio::test]
async fn a_super_admin_participant_reads_the_other_participant() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let super_coaching = seed_super_coaching(&app).await;
        seed_seen(&app, &[(Caller::Outsider, 6)]).await;
        let (o2, outsider) = (app.fixture.o2, app.fixture.user(Caller::Outsider));

        assert_eq!(
            read_ok(&mut app, Caller::Super, o2, super_coaching.relationship).await,
            (outsider, Some(at(6)))
        );
    })
    .await;
}

/// A relationship id that is not a UUID is a bad request.
#[tokio::test]
async fn a_malformed_relationship_id_is_a_bad_request() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let path = format!(
            "/organizations/{}/coaching_relationships/not-a-uuid/activity",
            app.fixture.o1
        );

        let reply = app.send(Caller::Coach, Method::GET, &path, None).await;

        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert_eq!(&reply.bytes[..], b"Invalid relationship id");
    })
    .await;
}

/// An organization id that is not a UUID is not found.
#[tokio::test]
async fn a_malformed_organization_id_is_not_found() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let path = format!(
            "/organizations/not-a-uuid/coaching_relationships/{}/activity",
            app.fixture.r1
        );

        let reply = app.send(Caller::Coach, Method::GET, &path, None).await;

        assert_eq!(reply.status, StatusCode::NOT_FOUND);
    })
    .await;
}

/// A request for an API version the server does not serve is a bad request.
#[tokio::test]
async fn an_unknown_api_version_is_a_bad_request() {
    within_time_limit(assert_unknown_api_version_refused(Caller::Coach, |app| {
        path(app.fixture.o1, app.fixture.r1)
    }))
    .await;
}
