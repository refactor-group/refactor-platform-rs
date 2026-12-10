//! Who finds what in search.
//!
//! Each test signs in as one kind of person, calls one of this module's routes against a
//! real database, and checks that the right people get through and everyone else is refused
//! with nothing changed.
//! Content searches that find something need Postgres full-text search, so only content
//! searches that find nothing run here; the rest are checked by hand. People and
//! organizations are matched by name prefix in plain SQL, so those run here in full.
//! `web/src/test_utils/README.md` describes the people and the database.

use std::collections::BTreeSet;

use axum::http::{Method, StatusCode};
use domain::test_utils::sqlite::{seed_membership, within_time_limit, Caller};
use domain::Id;
use serde_json::{json, Value};

use crate::test_utils::sqlite::{assert_signed_out_refused, ids_in, TestApp};

/// Every fixture person's last name, so this finds whoever the caller may see.
const EVERYONE: &str = "/search?q=access&types=users";

/// Asserts each caller's search on `path` answers 200 with no hits.
async fn assert_no_hits(app: &mut TestApp, callers: &[Caller], path: &str) {
    for &caller in callers {
        let reply = app.send(caller, Method::GET, path, None).await;

        assert_eq!(reply.status, StatusCode::OK, "{caller:?}");
        assert_eq!(
            ids_in(&reply.body["data"]["hits"]),
            BTreeSet::new(),
            "{caller:?}"
        );
    }
}

/// SRCH-04
#[tokio::test]
async fn members_outside_every_relationship_find_nothing() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        assert_no_hits(
            &mut app,
            &[Caller::Member, Caller::Admin, Caller::Outsider],
            "/search?q=kumquat&types=actions",
        )
        .await;
    })
    .await;
}

/// SRCH-06
#[tokio::test]
async fn a_removed_coachee_finds_nothing() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        assert_no_hits(
            &mut app,
            &[Caller::Removed],
            "/search?q=kumquat&types=actions",
        )
        .await;
    })
    .await;
}

/// SRCH-08
#[tokio::test]
async fn a_relationship_filter_never_widens_a_members_search() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let path = format!(
            "/search?q=kumquat&types=actions&coaching_relationship_id={}",
            app.fixture.r1
        );
        assert_no_hits(&mut app, &[Caller::Member], &path).await;
    })
    .await;
}

/// The hits of `caller`'s search on `path`, which must answer 200.
async fn hits(app: &mut TestApp, caller: Caller, path: &str) -> Value {
    let reply = app.send(caller, Method::GET, path, None).await;
    assert_eq!(reply.status, StatusCode::OK, "{caller:?}");
    reply.body["data"]["hits"].clone()
}

/// The fixture ids of `callers`.
fn people(app: &TestApp, callers: &[Caller]) -> BTreeSet<Id> {
    callers.iter().map(|&c| app.fixture.user(c)).collect()
}

/// SRCH-12
#[tokio::test]
async fn an_org_admin_finds_their_organizations_members_and_no_one_else() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let found = hits(&mut app, Caller::Admin, EVERYONE).await;

        // Everyone holding an O1 role, relationship or not; not OUTSIDER (O2),
        // REMOVED (no role left) or SUPER (no organization role).
        assert_eq!(
            ids_in(&found),
            people(
                &app,
                &[
                    Caller::Coach,
                    Caller::Coachee,
                    Caller::OtherCoach,
                    Caller::Member,
                    Caller::Admin,
                ]
            )
        );
        let o1 = json!([app.fixture.o1]);
        for hit in found.as_array().expect("hits are a list") {
            assert_eq!(hit["type"], "user", "{hit}");
            assert_eq!(hit["organization_ids"], o1, "{hit}");
            assert_keys(hit, &USER_KEYS);
        }
    })
    .await;
}

/// The fields shared by every hit.
const CORE_KEYS: [&str; 7] = [
    "type",
    "id",
    "score",
    "title",
    "snippet",
    "created_at",
    "updated_at",
];
const USER_KEYS: [&str; 5] = [
    "email",
    "first_name",
    "last_name",
    "display_name",
    "organization_ids",
];
const ORGANIZATION_KEYS: [&str; 2] = ["name", "slug"];

/// A hit has the core keys and `own`, and no others: the frontend rejects a
/// response whose hit shape differs, so neither `organization_id` nor
/// `coaching_relationship_id` may appear on a person or an organization.
fn assert_keys(hit: &Value, own: &[&str]) {
    let expected: BTreeSet<&str> = CORE_KEYS.iter().chain(own).copied().collect();
    let actual: BTreeSet<&str> = hit
        .as_object()
        .expect("a hit is an object")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(actual, expected, "{hit}");
}

/// SRCH-13
#[tokio::test]
async fn a_super_admin_finds_everyone() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let found = hits(&mut app, Caller::Super, EVERYONE).await;
        assert_eq!(ids_in(&found), people(&app, &Caller::ALL));
    })
    .await;
}

/// SRCH-14
#[tokio::test]
async fn callers_who_administer_nothing_find_no_one() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        assert_no_hits(
            &mut app,
            &[
                Caller::Coach,
                Caller::Coachee,
                Caller::Member,
                Caller::Outsider,
                Caller::Removed,
            ],
            EVERYONE,
        )
        .await;
    })
    .await;
}

/// SRCH-15
#[tokio::test]
async fn an_organization_filter_never_widens_an_admins_people_search() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let (o1, o2) = (app.fixture.o1, app.fixture.o2);
        // A member of both: finding them under O2 would reveal that membership.
        let coachee = app.fixture.user(Caller::Coachee);
        seed_membership(app.db(), coachee, o2).await;

        let path = format!("{EVERYONE}&organization_id={o2}");
        assert_no_hits(&mut app, &[Caller::Admin], &path).await;

        let path = format!("{EVERYONE}&organization_id={o1}");
        let found = hits(&mut app, Caller::Admin, &path).await;
        assert!(ids_in(&found).contains(&coachee));
    })
    .await;
}

/// SRCH-16
#[tokio::test]
async fn only_a_super_admin_finds_organizations() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        // The fixture names every organization "Organization <id>".
        let path = "/search?q=organization&types=organizations";

        let found = hits(&mut app, Caller::Super, path).await;
        assert_eq!(
            ids_in(&found),
            BTreeSet::from([app.fixture.o1, app.fixture.o2])
        );
        for hit in found.as_array().expect("hits are a list") {
            assert_keys(hit, &ORGANIZATION_KEYS);
        }

        assert_no_hits(&mut app, &[Caller::Admin, Caller::Member], path).await;
    })
    .await;
}

/// SRCH-17
#[tokio::test]
async fn a_search_scoped_to_a_relationship_finds_no_people() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let path = format!("{EVERYONE}&coaching_relationship_id={}", app.fixture.r1);
        assert_no_hits(&mut app, &[Caller::Admin, Caller::Super], &path).await;
    })
    .await;
}

/// SRCH-11
#[tokio::test]
async fn signed_out_callers_cannot_search() {
    within_time_limit(assert_signed_out_refused(|_| {
        vec![(Method::GET, "/search?q=kumquat&types=actions".to_string())]
    }))
    .await;
}
