//! Which users an email lookup finds for each requester, and which attaches write the
//! added-to-organization email, against the access matrix's fixture.

use sea_orm::DatabaseConnection;
use service::config::Config;

use super::{attach_to_organization, can_administer_user, lookup_by_email_scoped, Grant};

use crate::coaching_relationship::InviteeRelationship;
use crate::coaching_relationship_kind::Kind;
use crate::error::Error;
use crate::test_utils::audit_event::MemoryRecorder;
use crate::test_utils::email_outbox::{emails, rows};
use crate::test_utils::sqlite::fixture::{archive_organization, record_removal};
use crate::test_utils::sqlite::{
    database, mirror_migration_defaults, seed_fixture, within_time_limit, Caller, Fixture,
};
use crate::user::Role;
use crate::{users, Id};

/// The fixture, seeded fresh.
async fn seeded() -> (DatabaseConnection, Fixture) {
    let db = database().await;
    mirror_migration_defaults(&db).await;
    let fixture = seed_fixture(&db).await;
    (db, fixture)
}

/// `requester`'s user row with its roles, as the signed-in user is loaded.
async fn requester(db: &DatabaseConnection, fixture: &Fixture, caller: Caller) -> users::Model {
    entity_api::user::find_by_id(db, fixture.user(caller))
        .await
        .expect("the requester reads")
}

/// The ids `requester` finds looking up `target`'s email.
async fn found(
    db: &DatabaseConnection,
    fixture: &Fixture,
    requester_caller: Caller,
    target: Caller,
) -> Vec<Id> {
    let requester = requester(db, fixture, requester_caller).await;
    lookup_by_email_scoped(db, &requester, &target.email())
        .await
        .expect("the lookup runs")
        .into_iter()
        .map(|user| user.id)
        .collect()
}

/// USR-07
#[tokio::test]
async fn an_admin_finds_a_member_of_their_org() {
    within_time_limit(async {
        let (db, fixture) = seeded().await;

        assert_eq!(
            found(&db, &fixture, Caller::Admin, Caller::Member).await,
            vec![fixture.user(Caller::Member)]
        );
    })
    .await;
}

/// USR-08
#[tokio::test]
async fn an_admin_cannot_find_a_member_of_another_org_even_with_history_there() {
    within_time_limit(async {
        let (db, fixture) = seeded().await;
        let outsider = fixture.user(Caller::Outsider);

        assert_eq!(
            found(&db, &fixture, Caller::Admin, Caller::Outsider).await,
            Vec::<Id>::new()
        );
        record_removal(&db, outsider, fixture.o2).await;
        assert_eq!(
            found(&db, &fixture, Caller::Admin, Caller::Outsider).await,
            Vec::<Id>::new()
        );
    })
    .await;
}

/// USR-09
#[tokio::test]
async fn an_admin_finds_and_may_administer_a_former_member_of_their_org() {
    within_time_limit(async {
        let (db, fixture) = seeded().await;
        let removed = fixture.user(Caller::Removed);
        let admin = requester(&db, &fixture, Caller::Admin).await;

        assert_eq!(
            found(&db, &fixture, Caller::Admin, Caller::Removed).await,
            Vec::<Id>::new(),
            "no history yet"
        );
        record_removal(&db, removed, fixture.o1).await;

        assert_eq!(
            found(&db, &fixture, Caller::Admin, Caller::Removed).await,
            vec![removed]
        );
        assert!(can_administer_user(&db, &admin, removed)
            .await
            .expect("the check runs"));
    })
    .await;
}

/// USR-10
#[tokio::test]
async fn a_super_admin_finds_anyone() {
    within_time_limit(async {
        let (db, fixture) = seeded().await;

        for target in Caller::ALL {
            assert_eq!(
                found(&db, &fixture, Caller::Super, target).await,
                vec![fixture.user(target)],
                "{target:?}"
            );
        }
    })
    .await;
}

/// Enough to compose an email, and no provider.
fn composing() -> Config {
    Config::from_args(["test", "--frontend-base-url=https://app.example.com"])
}

/// `inviter` attaches `target` to `organization_id` as a member, with `relationship` if any.
async fn attach(
    db: &DatabaseConnection,
    fixture: &Fixture,
    inviter: Caller,
    target: Caller,
    organization_id: Id,
    relationship: Option<InviteeRelationship>,
) -> Result<users::Model, Error> {
    attach_to_organization(
        db,
        &composing(),
        &MemoryRecorder::default(),
        &requester(db, fixture, inviter).await,
        Grant {
            organization_id,
            user_id: fixture.user(target),
            role: Role::User,
            relationship,
        },
    )
    .await
}

/// The tail of the added-to-organization email's switcher line.
const SWITCHER: &str = "from the organization switcher.";

#[tokio::test]
async fn attaching_writes_the_email_to_the_attached_user_in_their_own_conversation() {
    within_time_limit(async {
        let (db, fixture) = seeded().await;
        let removed = fixture.user(Caller::Removed);

        attach(
            &db,
            &fixture,
            Caller::Admin,
            Caller::Removed,
            fixture.o1,
            None,
        )
        .await
        .expect("the attach succeeds");

        let written = emails(&db).await;
        assert_eq!(written.len(), 1, "{written:?}");
        let (row, email) = &written[0];
        assert_eq!(row.kind, "added_to_organization");
        assert_eq!(row.subject_key, format!("user/{removed}"));
        assert_eq!(row.recipient_user_id, removed);
        assert_eq!(email.to[0].email, Caller::Removed.email());
    })
    .await;
}

#[tokio::test]
async fn a_refused_attach_writes_no_email() {
    within_time_limit(async {
        let (db, fixture) = seeded().await;
        let colleague_of_their_coach = Some(InviteeRelationship {
            with_user_id: fixture.user(Caller::Coach),
            kind: Kind::Colleague,
            role: None,
        });

        attach(
            &db,
            &fixture,
            Caller::Admin,
            Caller::Member,
            fixture.o1,
            None,
        )
        .await
        .expect_err("a member is refused");
        // COACH already coaches REMOVED (R3), so a colleague relationship is refused.
        attach(
            &db,
            &fixture,
            Caller::Admin,
            Caller::Removed,
            fixture.o1,
            colleague_of_their_coach,
        )
        .await
        .expect_err("the relationship is refused");
        archive_organization(&db, fixture.o1, fixture.user(Caller::Admin)).await;
        attach(
            &db,
            &fixture,
            Caller::Admin,
            Caller::Removed,
            fixture.o1,
            None,
        )
        .await
        .expect_err("an archived organization is refused");

        assert!(rows(&db).await.is_empty());
    })
    .await;
}

#[tokio::test]
async fn attaching_yourself_writes_no_email() {
    within_time_limit(async {
        let (db, fixture) = seeded().await;

        attach(
            &db,
            &fixture,
            Caller::Super,
            Caller::Super,
            fixture.o1,
            None,
        )
        .await
        .expect("the attach succeeds");

        assert!(rows(&db).await.is_empty());
    })
    .await;
}

#[tokio::test]
async fn the_switcher_is_named_only_to_a_user_in_several_organizations() {
    within_time_limit(async {
        let (db, fixture) = seeded().await;

        // OUTSIDER already belongs to O2; REMOVED belongs nowhere.
        for (target, several) in [(Caller::Outsider, true), (Caller::Removed, false)] {
            attach(&db, &fixture, Caller::Admin, target, fixture.o1, None)
                .await
                .expect("the attach succeeds");
            let (_, email) = emails(&db)
                .await
                .into_iter()
                .find(|(row, _)| row.recipient_user_id == fixture.user(target))
                .expect("their email is written");

            assert_eq!(email.text.contains(SWITCHER), several, "{}", email.text);
            assert_eq!(email.html.contains(SWITCHER), several, "{}", email.html);
        }
    })
    .await;
}

/// The switcher lists active organizations only, so an archived one does not count.
#[tokio::test]
async fn an_archived_organization_does_not_name_the_switcher() {
    within_time_limit(async {
        let (db, fixture) = seeded().await;
        archive_organization(&db, fixture.o2, fixture.user(Caller::Admin)).await;

        attach(
            &db,
            &fixture,
            Caller::Admin,
            Caller::Outsider,
            fixture.o1,
            None,
        )
        .await
        .expect("the attach succeeds");
        let (_, email) = emails(&db)
            .await
            .into_iter()
            .find(|(row, _)| row.recipient_user_id == fixture.user(Caller::Outsider))
            .expect("their email is written");

        assert!(!email.text.contains(SWITCHER), "{}", email.text);
    })
    .await;
}
