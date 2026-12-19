//! Who can read an organization's member activity, and which members it lists.
//!
//! `web/src/test_utils/README.md` describes the people and the database.

use std::collections::{BTreeMap, BTreeSet};

use axum::body::Body;
use axum::http::{Method, StatusCode};
use chrono::{DateTime, FixedOffset};
use domain::test_utils::sqlite::fixture::set_role;
use domain::test_utils::sqlite::read_back::holds_role;
use domain::test_utils::sqlite::{at, within_time_limit, Caller};
use domain::user_activity::{record, Activity};
use domain::users::Role;
use domain::Id;
use serde_json::Value;

use crate::test_utils::sqlite::{
    assert_signed_out_refused, field_ids, id_at, instant, Reply, TestApp,
};

/// The organization's activity path.
fn path(organization_id: Id) -> String {
    format!("/organizations/{organization_id}/user_activity")
}

/// Records `activities` straight to the table, as a flush would.
async fn seed(app: &TestApp, activities: &[Activity]) {
    record(app.db(), activities)
        .await
        .expect("the activity is recorded");
}

/// Seeds COACH as seen at 2:00 after a login at 1:00, and COACHEE as seen at 3:00 with no login.
async fn seed_coach_and_coachee(app: &TestApp) {
    seed(
        app,
        &[
            Activity {
                logged_in_at: Some(at(1)),
                ..Activity::seen(app.fixture.user(Caller::Coach), at(2))
            },
            Activity::seen(app.fixture.user(Caller::Coachee), at(3)),
        ],
    )
    .await;
}

/// Every fixture person holding a role in O1, by id.
async fn o1_members(app: &TestApp) -> Vec<Id> {
    let mut members = Vec::new();
    for caller in Caller::ALL {
        let user = app.fixture.user(caller);
        if holds_role(app.db(), user, app.fixture.o1).await {
            members.push(user);
        }
    }
    members.sort();
    members
}

/// The reply's entries, in order, by `user_id`.
fn entries(reply: &Reply) -> Vec<(Id, &Value)> {
    reply.body["data"]
        .as_array()
        .unwrap_or_else(|| panic!("an array, got {}", reply.body))
        .iter()
        .map(|entry| (id_at(entry, "user_id"), entry))
        .collect()
}

/// The instant `entry` holds under `field`, or `None` when it is `null`.
fn time(entry: &Value, field: &str) -> Option<DateTime<FixedOffset>> {
    let value = &entry[field];
    (!value.is_null()).then(|| instant(value))
}

/// ORG-55
#[tokio::test]
async fn admins_and_super_admins_list_each_members_activity() {
    within_time_limit(async {
        for caller in [Caller::Admin, Caller::Super] {
            let mut app = TestApp::new().await;
            seed_coach_and_coachee(&app).await;
            let (coach, coachee) = (
                app.fixture.user(Caller::Coach),
                app.fixture.user(Caller::Coachee),
            );
            let members = o1_members(&app).await;

            let reply = app
                .send(caller, Method::GET, &path(app.fixture.o1), None)
                .await;

            assert_eq!(reply.status, StatusCode::OK, "{caller:?}");
            let listed = entries(&reply);
            assert_eq!(
                listed.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
                members,
                "{caller:?}"
            );
            let by_user: BTreeMap<Id, &Value> = listed.into_iter().collect();
            let times = |user: Id| {
                (
                    time(by_user[&user], "last_login_at"),
                    time(by_user[&user], "last_active_at"),
                )
            };
            assert_eq!(times(coach), (Some(at(1)), Some(at(2))), "{caller:?}");
            assert_eq!(times(coachee), (None, Some(at(3))), "{caller:?}");
            members
                .iter()
                .filter(|user| ![coach, coachee].contains(user))
                .for_each(|user| assert_eq!(times(*user), (None, None), "{caller:?} {user}"));
        }
    })
    .await;
}

/// ORG-56
#[tokio::test]
async fn only_the_organizations_admins_list_its_activity() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        seed_coach_and_coachee(&app).await;
        let path = path(app.fixture.o1);

        for caller in [
            Caller::Coach,
            Caller::Coachee,
            Caller::OtherCoach,
            Caller::Member,
            Caller::Outsider,
            Caller::Removed,
        ] {
            let reply = app.send(caller, Method::GET, &path, None).await;
            assert_eq!(reply.status, StatusCode::FORBIDDEN, "{caller:?}");
        }

        // OUTSIDER now administers O2, which grants nothing in O1.
        set_role(
            app.db(),
            app.fixture.user(Caller::Outsider),
            Role::Admin,
            app.fixture.o2,
        )
        .await;
        let reply = app.send(Caller::Outsider, Method::GET, &path, None).await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN);
    })
    .await;
}

/// ORG-28
#[tokio::test]
async fn signed_out_callers_cannot_list_activity() {
    within_time_limit(assert_signed_out_refused(|app| {
        vec![(Method::GET, path(app.fixture.o1))]
    }))
    .await;
}

/// ORG-57
#[tokio::test]
async fn an_unknown_organization_has_no_activity_to_list() {
    within_time_limit(async {
        let mut app = TestApp::new().await;

        let reply = app
            .send(Caller::Super, Method::GET, &path(Id::new_v4()), None)
            .await;

        assert_eq!(reply.status, StatusCode::NOT_FOUND);
    })
    .await;
}

/// A path id that is not a UUID is a bad request.
#[tokio::test]
async fn a_malformed_organization_id_is_a_bad_request() {
    within_time_limit(async {
        let mut app = TestApp::new().await;

        let reply = app
            .send(
                Caller::Super,
                Method::GET,
                "/organizations/not-a-uuid/user_activity",
                None,
            )
            .await;

        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert_eq!(&reply.bytes[..], b"Invalid organization_id");
    })
    .await;
}

/// A request for an API version the server does not serve is a bad request.
#[tokio::test]
async fn an_unknown_api_version_is_a_bad_request() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let path = path(app.fixture.o1);

        let reply = app
            .send_with(
                Caller::Super,
                Method::GET,
                &path,
                &[("x-version", "9.9.9")],
                Body::empty(),
            )
            .await;

        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert_eq!(
            &reply.bytes[..],
            b"`x-version` header is not a valid API version"
        );
    })
    .await;
}

/// ORG-58
#[tokio::test]
async fn a_non_members_activity_is_never_listed() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let strangers = [
            app.fixture.user(Caller::Outsider),
            app.fixture.user(Caller::Removed),
            app.fixture.user(Caller::Super),
        ];
        let seen: Vec<Activity> = strangers
            .iter()
            .map(|&user_id| Activity {
                logged_in_at: Some(at(1)),
                ..Activity::seen(user_id, at(2))
            })
            .collect();
        seed(&app, &seen).await;

        let reply = app
            .send(Caller::Admin, Method::GET, &path(app.fixture.o1), None)
            .await;

        assert_eq!(reply.status, StatusCode::OK);
        let listed = field_ids(&reply.body["data"], "user_id");
        assert!(listed.is_disjoint(&BTreeSet::from(strangers)), "{listed:?}");
    })
    .await;
}

/// Each entry carries exactly `user_id`, `last_login_at` and `last_active_at`.
#[tokio::test]
async fn each_entry_names_only_the_user_and_their_two_times() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        seed_coach_and_coachee(&app).await;

        let reply = app
            .send(Caller::Admin, Method::GET, &path(app.fixture.o1), None)
            .await;

        assert_eq!(reply.status, StatusCode::OK);
        let expected = BTreeSet::from(["last_active_at", "last_login_at", "user_id"]);
        entries(&reply).into_iter().for_each(|(_, entry)| {
            let fields: BTreeSet<&str> = entry
                .as_object()
                .unwrap_or_else(|| panic!("an object, got {entry}"))
                .keys()
                .map(String::as_str)
                .collect();
            assert_eq!(fields, expected, "{entry}");
        });
    })
    .await;
}
