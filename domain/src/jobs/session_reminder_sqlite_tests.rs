//! What settling a claimed reminder writes and leaves behind, against a real SQL engine. The
//! claim itself is Postgres-only SQL, so each test seeds the row a claim leaves.

use std::collections::BTreeMap;

use chrono::{NaiveDateTime, TimeDelta, Timelike, Utc};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, QueryFilter,
    Set,
};

use super::*;
use crate::coaching_relationship_kind::Kind;
use crate::jobs::Context;
use crate::test_utils::email_outbox::emails;
use crate::test_utils::jobs::job_context_with;
use crate::test_utils::sqlite::{
    database, mirror_migration_defaults, seed_membership, seed_organization, seed_user_as,
    within_time_limit,
};
use crate::{coaching_relationships, coaching_sessions, Id};
use entity::coaching_session_reminders;

/// Enough to compose an email, and no provider.
fn composing() -> Config {
    Config::from_args(["test", "--frontend-base-url=https://app.example.com"])
}

/// A session two hours out between Cal Coach and Dee Coachee, in a relationship of `kind`;
/// the coach holds a role only when `coach_is_member`, the coachee always.
struct Seeded {
    relationship_id: Id,
    coach_id: Id,
    coachee_id: Id,
    session: coaching_sessions::Model,
}

impl Seeded {
    async fn new(db: &DatabaseConnection, kind: Kind, coach_is_member: bool) -> Self {
        mirror_migration_defaults(db).await;
        let person = |first: &'static str, last: &'static str| async move {
            let id = Id::new_v4();
            seed_user_as(db, id, format!("{id}@example.com"), (first, last), None).await
        };
        let (coach_id, coachee_id) = (person("Cal", "Coach").await, person("Dee", "Coachee").await);
        let organization_id = seed_organization(db).await;
        seed_membership(db, coachee_id, organization_id).await;
        if coach_is_member {
            seed_membership(db, coach_id, organization_id).await;
        }
        let now = Utc::now();
        let relationship_id = Id::new_v4();
        coaching_relationships::ActiveModel {
            id: Set(relationship_id),
            organization_id: Set(organization_id),
            coach_id: Set(coach_id),
            coachee_id: Set(coachee_id),
            kind: Set(kind),
            slug: Set(format!("relationship-{relationship_id}")),
            created_at: Set(now.into()),
            updated_at: Set(now.into()),
        }
        .insert(db)
        .await
        .expect("the relationship is seeded");
        let session = coaching_sessions::ActiveModel {
            id: Set(Id::new_v4()),
            coaching_relationship_id: Set(relationship_id),
            coaching_session_series_id: Set(None),
            ical_sequence: Set(0),
            ical_recurrence_id: Set(None),
            collab_document_name: Set(None),
            date: Set(in_two_hours()),
            duration_minutes: Set(60),
            title: Set(None),
            meeting_url: Set(None),
            provider: Set(None),
            created_at: Set((now - TimeDelta::days(7)).into()),
            updated_at: Set(now.into()),
            hydrated_at: Set(None),
            scheduled_by_user_id: Set(coach_id),
            meeting_url_created_by_user_id: Set(None),
        }
        .insert(db)
        .await
        .expect("the session is seeded");
        Self {
            relationship_id,
            coach_id,
            coachee_id,
            session,
        }
    }

    /// The row a claim of `user_id`'s reminder leaves, and the reminder that claim hands the
    /// sweep.
    async fn claim(&self, db: &DatabaseConnection, user_id: Id) -> DueReminder {
        let claim_id = Id::new_v4();
        insert_claim(db, self.session.id, user_id, self.session.date, claim_id).await;
        DueReminder {
            session: self.session.clone(),
            recipient_id: user_id,
            claimed_for_start: self.session.date,
            claim_id,
        }
    }
}

/// Two hours from now, in whole seconds.
fn in_two_hours() -> NaiveDateTime {
    (Utc::now() + TimeDelta::hours(2))
        .naive_utc()
        .with_nanosecond(0)
        .expect("whole seconds")
}

async fn insert_claim(
    db: &DatabaseConnection,
    session_id: Id,
    user_id: Id,
    start: NaiveDateTime,
    claim_id: Id,
) {
    let now = Utc::now();
    coaching_session_reminders::ActiveModel {
        id: Set(Id::new_v4()),
        user_id: Set(user_id),
        coaching_session_id: Set(session_id),
        sent_for_start: Set(start),
        claim_id: Set(claim_id),
        created_at: Set(now.into()),
        updated_at: Set(now.into()),
    }
    .insert(db)
    .await
    .expect("the claim is seeded");
}

/// Each written email's addressee, kind, conversation and subject line.
async fn written(db: &DatabaseConnection) -> Vec<(Id, String, String, String)> {
    emails(db)
        .await
        .into_iter()
        .map(|(row, email)| {
            (
                row.recipient_user_id,
                row.kind,
                row.subject_key,
                email.subject,
            )
        })
        .collect()
}

/// Every claim on `session_id`, by user, with the claim id it holds.
async fn claims(db: &DatabaseConnection, session_id: Id) -> BTreeMap<Id, Id> {
    coaching_session_reminders::Entity::find()
        .filter(coaching_session_reminders::Column::CoachingSessionId.eq(session_id))
        .all(db)
        .await
        .expect("the claims read")
        .into_iter()
        .map(|row| (row.user_id, row.claim_id))
        .collect()
}

/// Settles each of `due` as one tick would; returns the context and whether each was handled.
async fn settle(
    db: DatabaseConnection,
    config: Config,
    due: &[DueReminder],
) -> (Context, Vec<bool>) {
    let ctx = job_context_with(db, config);
    let mut handled = Vec::new();
    for reminder in due {
        handled.push(enqueue(&ctx, reminder).await);
    }
    (ctx, handled)
}

/// MAIL-10: a coaching session reminds its coachee alone, in the relationship's conversation,
/// naming their coach, and the claim stays as the record that it was written.
#[tokio::test]
async fn a_coachees_reminder_is_written_naming_their_coach_and_keeps_its_claim() {
    within_time_limit(async {
        let db = database().await;
        let seeded = Seeded::new(&db, Kind::Coaching, true).await;
        let due = seeded.claim(&db, seeded.coachee_id).await;

        let (ctx, handled) = settle(db, composing(), std::slice::from_ref(&due)).await;

        assert_eq!(handled, [true]);
        assert_eq!(
            written(&ctx.db).await,
            [(
                seeded.coachee_id,
                "session_reminder".to_string(),
                format!("coaching_relationship/{}", seeded.relationship_id),
                "Your coaching session with Cal Coach is coming up".to_string(),
            )]
        );
        assert_eq!(
            claims(&ctx.db, seeded.session.id).await,
            BTreeMap::from([(seeded.coachee_id, due.claim_id)])
        );
    })
    .await;
}

/// JOB-06, MAIL-15 and MAIL-17: both colleagues are reminded once each, each naming the other.
#[tokio::test]
async fn both_colleagues_are_reminded_once_each_naming_the_other() {
    within_time_limit(async {
        let db = database().await;
        let seeded = Seeded::new(&db, Kind::Colleague, true).await;
        let due = [
            seeded.claim(&db, seeded.coachee_id).await,
            seeded.claim(&db, seeded.coach_id).await,
        ];

        let (ctx, handled) = settle(db, composing(), &due).await;

        assert_eq!(handled, [true, true]);
        let subject = format!("coaching_relationship/{}", seeded.relationship_id);
        let kind = "session_reminder".to_string();
        assert_eq!(
            written(&ctx.db).await,
            [
                (
                    seeded.coachee_id,
                    kind.clone(),
                    subject.clone(),
                    "Your session with Cal Coach is coming up".to_string(),
                ),
                (
                    seeded.coach_id,
                    kind,
                    subject,
                    "Your session with Dee Coachee is coming up".to_string(),
                ),
            ]
        );
    })
    .await;
}

/// JOB-06: a coaching relationship does not remind its coach, so a claim for them writes
/// nothing and is kept, since a later tick would only claim it again.
#[tokio::test]
async fn a_coach_is_not_reminded_of_a_coaching_session_and_keeps_the_claim() {
    within_time_limit(async {
        let db = database().await;
        let seeded = Seeded::new(&db, Kind::Coaching, true).await;
        let due = seeded.claim(&db, seeded.coach_id).await;

        let (ctx, handled) = settle(db, composing(), std::slice::from_ref(&due)).await;

        assert_eq!(handled, [true]);
        assert!(written(&ctx.db).await.is_empty());
        assert_eq!(
            claims(&ctx.db, seeded.session.id).await,
            BTreeMap::from([(seeded.coach_id, due.claim_id)])
        );
    })
    .await;
}

/// JOB-01 and MAIL-10: someone no longer in the organization is not reminded, and their claim
/// is released so re-adding them before the session restores the reminder.
#[tokio::test]
async fn a_recipient_no_longer_a_member_is_skipped_and_released() {
    within_time_limit(async {
        let db = database().await;
        let seeded = Seeded::new(&db, Kind::Colleague, false).await;
        let due = seeded.claim(&db, seeded.coach_id).await;

        let (ctx, handled) = settle(db, composing(), &[due]).await;

        assert_eq!(handled, [true]);
        assert!(written(&ctx.db).await.is_empty());
        assert!(claims(&ctx.db, seeded.session.id).await.is_empty());
    })
    .await;
}

/// A session that moved after its claim may hold a time nobody was told yet, so nothing is
/// written and the claim is released for a later tick to decide afresh.
#[tokio::test]
async fn a_session_moved_after_its_claim_writes_nothing_and_releases_it() {
    within_time_limit(async {
        let db = database().await;
        let seeded = Seeded::new(&db, Kind::Coaching, true).await;
        let due = seeded.claim(&db, seeded.coachee_id).await;
        coaching_sessions::ActiveModel {
            id: Set(seeded.session.id),
            date: Set(seeded.session.date + TimeDelta::hours(1)),
            ..Default::default()
        }
        .update(&db)
        .await
        .expect("the session moves");

        let (ctx, handled) = settle(db, composing(), &[due]).await;

        assert_eq!(handled, [true]);
        assert!(written(&ctx.db).await.is_empty());
        assert!(claims(&ctx.db, seeded.session.id).await.is_empty());
    })
    .await;
}

/// A claim another sweep has since taken writes nothing and is left to its holder.
#[tokio::test]
async fn a_claim_taken_over_writes_nothing_and_leaves_the_newer_claim() {
    within_time_limit(async {
        let db = database().await;
        let seeded = Seeded::new(&db, Kind::Coaching, true).await;
        let newer = Id::new_v4();
        insert_claim(
            &db,
            seeded.session.id,
            seeded.coachee_id,
            seeded.session.date,
            newer,
        )
        .await;
        let stale = DueReminder {
            session: seeded.session.clone(),
            recipient_id: seeded.coachee_id,
            claimed_for_start: seeded.session.date,
            claim_id: Id::new_v4(),
        };

        let (ctx, handled) = settle(db, composing(), &[stale]).await;

        assert_eq!(handled, [true]);
        assert!(written(&ctx.db).await.is_empty());
        assert_eq!(
            claims(&ctx.db, seeded.session.id).await,
            BTreeMap::from([(seeded.coachee_id, newer)])
        );
    })
    .await;
}

/// A reminder whose write fails writes nothing and releases its claim, so the next tick
/// retries it.
#[tokio::test]
async fn a_failed_write_releases_the_claim_and_writes_nothing() {
    within_time_limit(async {
        let db = database().await;
        let seeded = Seeded::new(&db, Kind::Coaching, true).await;
        let due = seeded.claim(&db, seeded.coachee_id).await;
        db.execute_unprepared("DROP TABLE email_outbox")
            .await
            .expect("the outbox is gone");

        let (ctx, handled) = settle(db, composing(), &[due]).await;

        assert_eq!(handled, [false]);
        assert!(claims(&ctx.db, seeded.session.id).await.is_empty());
    })
    .await;
}

/// A stack that composes no email keeps the claim unsent rather than retrying it forever.
#[tokio::test]
async fn a_reminder_that_cannot_compose_keeps_its_claim_unsent() {
    within_time_limit(async {
        let db = database().await;
        let seeded = Seeded::new(&db, Kind::Coaching, true).await;
        let due = seeded.claim(&db, seeded.coachee_id).await;

        let (ctx, handled) =
            settle(db, Config::from_args(["test"]), std::slice::from_ref(&due)).await;

        assert_eq!(handled, [true]);
        assert!(written(&ctx.db).await.is_empty());
        assert_eq!(
            claims(&ctx.db, seeded.session.id).await,
            BTreeMap::from([(seeded.coachee_id, due.claim_id)])
        );
    })
    .await;
}
