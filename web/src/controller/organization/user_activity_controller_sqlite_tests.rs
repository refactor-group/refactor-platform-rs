//! Who can read an organization's member activity, and which members it lists.
//!
//! `web/src/test_utils/README.md` describes the people and the database.

use std::collections::{BTreeMap, BTreeSet};

use axum::http::{Method, StatusCode};
use chrono::{DateTime, FixedOffset, TimeZone, Utc};
use domain::test_utils::sqlite::fixture::set_role;
use domain::test_utils::sqlite::read_back::holds_role;
use domain::test_utils::sqlite::{within_time_limit, Caller};
use domain::user_activity::{record, Activity};
use domain::users::Role;
use domain::Id;
use serde_json::Value;

use crate::test_utils::sqlite::{assert_signed_out_refused, field_ids, Reply, TestApp};

/// A fixed instant `hour` hours into 2026-12-01, UTC.
fn at(hour: u32) -> DateTime<FixedOffset> {
    Utc.with_ymd_and_hms(2026, 12, 1, hour, 0, 0)
        .single()
        .expect("the instant is valid")
        .into()
}

/// O1's activity path.
fn path(app: &TestApp) -> String {
    format!("/organizations/{}/user_activity", app.fixture.o1)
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
                user_id: app.fixture.user(Caller::Coach),
                active_at: at(2),
                logged_in_at: Some(at(1)),
            },
            Activity {
                user_id: app.fixture.user(Caller::Coachee),
                active_at: at(3),
                logged_in_at: None,
            },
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
        .map(|entry| {
            let id = entry["user_id"]
                .as_str()
                .and_then(|id| id.parse().ok())
                .unwrap_or_else(|| panic!("a valid `user_id`, got {entry}"));
            (id, entry)
        })
        .collect()
}

/// The instant `entry` holds under `field`, or `None` when it is `null`.
fn time(entry: &Value, field: &str) -> Option<DateTime<FixedOffset>> {
    match &entry[field] {
        Value::Null => None,
        Value::String(text) => Some(
            DateTime::parse_from_rfc3339(text)
                .unwrap_or_else(|_| panic!("an RFC 3339 `{field}`, got {entry}")),
        ),
        other => panic!("a string or null `{field}`, got {other}"),
    }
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

            let reply = app.send(caller, Method::GET, &path(&app), None).await;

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
        let path = path(&app);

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
        vec![(Method::GET, path(app))]
    }))
    .await;
}

/// ORG-57
#[tokio::test]
async fn an_unknown_organization_has_no_activity_to_list() {
    within_time_limit(async {
        let mut app = TestApp::new().await;

        let reply = app
            .send(
                Caller::Super,
                Method::GET,
                &format!("/organizations/{}/user_activity", Id::new_v4()),
                None,
            )
            .await;

        assert_eq!(reply.status, StatusCode::NOT_FOUND);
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
                user_id,
                active_at: at(2),
                logged_in_at: Some(at(1)),
            })
            .collect();
        seed(&app, &seen).await;

        let reply = app
            .send(Caller::Admin, Method::GET, &path(&app), None)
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
            .send(Caller::Admin, Method::GET, &path(&app), None)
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
