//! Who relationship emails reach, with membership read from real `user_roles` rows, and
//! what the composed ones leave in the outbox.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use chrono::{NaiveDateTime, TimeDelta, Timelike, Utc};
use entity::coaching_session_series as series_entity;
use entity_api::coaching_session_pending_reschedule::{self, Schedule};
use mockito::{Matcher, Mock, Server, ServerGuard};
use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, Set, TransactionTrait};

use super::*;
use crate::action::Reassignment;
use crate::coaching_session::{Frequency, Recurrence};
use crate::email_composition::ActionAssigned;
use crate::email_outbox::OutgoingEmail;
use crate::events::EventPublisher;
use crate::test_utils::email_outbox::{calendar_part, calendar_parts, emails as outbox};
use crate::test_utils::sqlite::fixture::{move_series_into_the_past, seed_goal};
use crate::test_utils::sqlite::read_back::take_outbox_addressees;
use crate::test_utils::sqlite::{
    database, mirror_migration_defaults, seed_action, seed_membership, seed_organization,
    seed_topic, seed_user, within_time_limit,
};

fn sending(server: &ServerGuard) -> Config {
    Config::from_args([
        "test",
        "--resend-api-key=test_api_key",
        "--frontend-base-url=https://app.example.com",
        &format!("--resend-base-url={}", server.url()),
        "--tiptap-auth-key=test-auth-key",
        &format!("--tiptap-url={}", server.url()),
    ])
}

/// Enough to compose an email, and no provider.
fn composing() -> Config {
    Config::from_args(["test", "--frontend-base-url=https://app.example.com"])
}

/// Each outbox row's addressee and kind, oldest first.
async fn outbox_kinds(db: &DatabaseConnection) -> Vec<(String, String)> {
    outbox(db)
        .await
        .into_iter()
        .map(|(row, email)| (email.to[0].email.clone(), row.kind))
        .collect()
}

/// Each Resend request's addressee and template.
#[derive(Clone, Default)]
struct Sent(Arc<Mutex<Vec<(String, String)>>>);

impl Sent {
    async fn capture(&self, server: &mut ServerGuard) -> Mock {
        let seen = self.0.clone();
        server
            .mock("POST", "/emails")
            .match_request(move |request| {
                let body = request
                    .body()
                    .ok()
                    .and_then(|body| serde_json::from_slice::<serde_json::Value>(body).ok())
                    .unwrap_or_default();
                let to = body["to"][0].as_str().unwrap_or_default();
                let address = to
                    .rsplit_once('<')
                    .and_then(|(_, rest)| rest.strip_suffix('>'))
                    .unwrap_or(to);
                let template = body["template"]["id"].as_str().unwrap_or_default();
                seen.lock()
                    .expect("the capture lock")
                    .push((address.to_string(), template.to_string()));
                true
            })
            .with_status(200)
            .with_body(r#"{"id":"email_test"}"#)
            .create_async()
            .await
    }

    fn addressees(&self) -> BTreeSet<String> {
        self.all().into_iter().map(|(to, _)| to).collect()
    }

    fn all(&self) -> Vec<(String, String)> {
        self.0.lock().expect("the capture lock").clone()
    }
}

/// A coach and coachee in one organization with an upcoming standalone session. Neither
/// holds a role until the test seeds one.
struct Seeded {
    coach: users::Model,
    coachee: users::Model,
    relationship: coaching_relationships::Model,
    session: coaching_sessions::Model,
}

fn last_week() -> NaiveDateTime {
    next_week() - TimeDelta::days(14)
}

fn next_week() -> NaiveDateTime {
    (Utc::now() + TimeDelta::days(7))
        .naive_utc()
        .with_nanosecond(0)
        .expect("whole seconds")
}

async fn user_row(db: &DatabaseConnection, id: Id) -> users::Model {
    users::Entity::find_by_id(id)
        .one(db)
        .await
        .expect("the user reads")
        .expect("the user exists")
}

fn session_row(
    relationship: &coaching_relationships::Model,
    series_id: Option<Id>,
    date: NaiveDateTime,
) -> coaching_sessions::ActiveModel {
    let now = Utc::now();
    coaching_sessions::ActiveModel {
        id: Set(Id::new_v4()),
        coaching_relationship_id: Set(relationship.id),
        coaching_session_series_id: Set(series_id),
        ical_sequence: Set(0),
        ical_recurrence_id: Set(series_id.map(|_| date)),
        collab_document_name: Set(None),
        date: Set(date),
        duration_minutes: Set(60),
        title: Set(None),
        meeting_url: Set(None),
        provider: Set(None),
        created_at: Set(now.into()),
        updated_at: Set(now.into()),
        hydrated_at: Set(None),
        scheduled_by_user_id: Set(relationship.coach_id),
        meeting_url_created_by_user_id: Set(None),
    }
}

async fn seed(db: &DatabaseConnection) -> Seeded {
    let (coach_id, coachee_id) = (seed_user(db).await, seed_user(db).await);
    let organization_id = seed_organization(db).await;
    let now = Utc::now();
    let relationship_id = Id::new_v4();
    let relationship = coaching_relationships::ActiveModel {
        id: Set(relationship_id),
        organization_id: Set(organization_id),
        coach_id: Set(coach_id),
        coachee_id: Set(coachee_id),
        kind: Set(crate::coaching_relationship_kind::Kind::Coaching),
        slug: Set(format!("relationship-{relationship_id}")),
        created_at: Set(now.into()),
        updated_at: Set(now.into()),
    }
    .insert(db)
    .await
    .expect("the relationship is seeded");
    let session = session_row(&relationship, None, next_week())
        .insert(db)
        .await
        .expect("the session is seeded");
    Seeded {
        coach: user_row(db, coach_id).await,
        coachee: user_row(db, coachee_id).await,
        relationship,
        session,
    }
}

impl Seeded {
    async fn grant_role(&self, db: &DatabaseConnection, user_id: Id) {
        seed_membership(db, user_id, self.relationship.organization_id).await;
    }

    fn both(&self) -> BTreeSet<String> {
        BTreeSet::from([self.coach.email.clone(), self.coachee.email.clone()])
    }

    /// A weekly two-session series on the relationship, starting next week.
    async fn series(
        &self,
        db: &DatabaseConnection,
    ) -> (series_entity::Model, Vec<coaching_sessions::Model>) {
        let start = next_week();
        let now = Utc::now();
        let series = series_entity::ActiveModel {
            id: Set(Id::new_v4()),
            coaching_relationship_id: Set(self.relationship.id),
            rule: Set(serde_json::json!({
                "start_at": start,
                "recurrence": { "frequency": "weekly", "interval": 1, "count": 2 },
                "duration_minutes": 60,
                "timezone": "UTC",
            })),
            ical_sequence: Set(0),
            created_by_user_id: Set(self.coach.id),
            created_at: Set(now.into()),
            updated_at: Set(now.into()),
        }
        .insert(db)
        .await
        .expect("the series is seeded");
        let mut sessions = Vec::new();
        for week in 0..2 {
            sessions.push(
                session_row(
                    &self.relationship,
                    Some(series.id),
                    start + TimeDelta::weeks(week),
                )
                .insert(db)
                .await
                .expect("the series session is seeded"),
            );
        }
        (series, sessions)
    }
}

/// Writes `seeded.session`'s scheduled emails for the participants holding a role, as its
/// create would; returns who the outbox addressed.
async fn schedule_session(seeded: &Seeded, db: &DatabaseConnection) -> BTreeSet<String> {
    let member_ids = notify_member_ids(db, &seeded.relationship)
        .await
        .expect("membership reads");
    let organization = organization::find_by_id(db, seeded.relationship.organization_id)
        .await
        .expect("the organization reads");
    let notice = SessionNotice::scheduled(
        db,
        &composing(),
        &seeded.relationship,
        &organization,
        &member_ids,
        &seeded.session,
    )
    .await
    .expect("the invite loads");
    let txn = db.begin().await.expect("the transaction begins");
    let scheduled = notice.scheduled_by(&seeded.session, seeded.coach.id);
    notice
        .enqueue(
            &txn,
            &seeded.session,
            &Calendar::Invite(&Agenda::default()),
            scheduled,
        )
        .await
        .expect("the invites are written");
    txn.commit().await.expect("the transaction commits");
    outbox_kinds(db)
        .await
        .into_iter()
        .map(|(to, _)| to)
        .collect()
}

/// Writes the scheduled emails of `series`, holding `sessions`, for the participants holding
/// a role, as its create would; returns who the outbox addressed.
async fn schedule_series(
    seeded: &Seeded,
    db: &DatabaseConnection,
    series: &series_entity::Model,
    sessions: &[coaching_sessions::Model],
) -> BTreeSet<String> {
    let member_ids = notify_member_ids(db, &seeded.relationship)
        .await
        .expect("membership reads");
    let notice = SeriesNotice::scheduled(db, &composing(), &seeded.relationship, member_ids)
        .await
        .expect("the invite loads");
    let txn = db.begin().await.expect("the transaction begins");
    notice
        .enqueue_scheduled(&txn, series, sessions, seeded.coach.id)
        .await
        .expect("the invites are written");
    txn.commit().await.expect("the transaction commits");
    outbox_kinds(db)
        .await
        .into_iter()
        .map(|(to, _)| to)
        .collect()
}

async fn cancel_session(seeded: &Seeded, db: &DatabaseConnection) -> BTreeSet<String> {
    let notice = SessionNotice::cancellation(db, &composing(), &seeded.session)
        .await
        .expect("the cancellation loads");
    let txn = db.begin().await.expect("the transaction begins");
    notice
        .enqueue_cancellation(&txn, &seeded.session, Cancellation::By(seeded.coach.id))
        .await
        .expect("the cancellations are written");
    txn.commit().await.expect("the transaction commits");
    outbox_kinds(db)
        .await
        .into_iter()
        .map(|(to, _)| to)
        .collect()
}

/// M9-01
#[tokio::test]
async fn single_cancel_with_the_coachee_holding_no_role_reaches_both() {
    within_time_limit(async {
        let db = database().await;
        let seeded = seed(&db).await;
        seeded.grant_role(&db, seeded.coach.id).await;

        assert_eq!(cancel_session(&seeded, &db).await, seeded.both());
    })
    .await;
}

/// M9-02
#[tokio::test]
async fn single_cancel_with_the_coach_holding_no_role_reaches_both() {
    within_time_limit(async {
        let db = database().await;
        let seeded = seed(&db).await;
        seeded.grant_role(&db, seeded.coachee.id).await;

        assert_eq!(cancel_session(&seeded, &db).await, seeded.both());
    })
    .await;
}

/// Whether a cancellation is owed comes from the row the removing transaction locked, so a
/// session moved into the future after its notice loaded is still announced.
#[tokio::test]
async fn a_session_moved_into_the_future_before_its_delete_is_announced() {
    within_time_limit(async {
        let db = database().await;
        let seeded = seed(&db).await;
        let as_loaded = coaching_sessions::Model {
            date: last_week(),
            ..seeded.session.clone()
        };

        let written = cancel_with(&db, &seeded, &as_loaded, &seeded.session).await;

        assert_eq!(written, seeded.both());
    })
    .await;
}

/// Removing a session already past is housekeeping, not a cancellation.
#[tokio::test]
async fn a_session_already_past_when_deleted_owes_no_cancellation() {
    within_time_limit(async {
        let db = database().await;
        let seeded = seed(&db).await;
        let locked = coaching_sessions::Model {
            date: last_week(),
            ..seeded.session.clone()
        };

        let written = cancel_with(&db, &seeded, &seeded.session, &locked).await;

        assert!(written.is_empty(), "{written:?}");
    })
    .await;
}

/// Loads the notice from `as_loaded`, then enqueues it for `locked` inside a transaction;
/// returns who the outbox addressed.
async fn cancel_with(
    db: &DatabaseConnection,
    seeded: &Seeded,
    as_loaded: &coaching_sessions::Model,
    locked: &coaching_sessions::Model,
) -> BTreeSet<String> {
    let notice = SessionNotice::cancellation(db, &composing(), as_loaded)
        .await
        .expect("the cancellation loads");
    let txn = db.begin().await.expect("the transaction begins");
    notice
        .enqueue_cancellation(&txn, locked, Cancellation::By(seeded.coach.id))
        .await
        .expect("the cancellations are written");
    txn.commit().await.expect("the transaction commits");
    outbox_kinds(db)
        .await
        .into_iter()
        .map(|(to, _)| to)
        .collect()
}

/// M9-03: deleting a series writes both participants' cancellations with the delete, the
/// coachee holding no role, coachee first, ordered in their relationship, each telling its
/// reader who cancelled and carrying the series `CANCEL` then a legacy member's own.
#[tokio::test]
async fn deleting_a_series_writes_both_cancellations_with_the_delete() {
    within_time_limit(async {
        let db = database().await;
        let seeded = seed(&db).await;
        seeded.grant_role(&db, seeded.coach.id).await;
        let (series, sessions) = seeded.series(&db).await;
        let orphan = legacy_member(&db, &sessions[1]).await;
        let config = composing();
        let organization = organization::find_by_id(&db, seeded.relationship.organization_id)
            .await
            .expect("the organization reads");

        crate::coaching_session_series::delete_with_future_sessions(
            &db,
            &config,
            &series,
            seeded.coach.id,
        )
        .await
        .expect("the delete succeeds");

        let rows = outbox(&db).await;
        let conversation = Subject::CoachingRelationship(seeded.relationship.id).key();
        assert_eq!(
            rows.iter()
                .map(|(row, _)| (
                    row.kind.as_str(),
                    row.subject_key.as_str(),
                    row.recipient_user_id
                ))
                .collect::<Vec<_>>(),
            [
                ("series_cancelled", conversation.as_str(), seeded.coachee.id),
                ("series_cancelled", conversation.as_str(), seeded.coach.id),
            ]
        );
        let brand = Brand::from_config(&config).expect("the brand is configured");
        for ((_, stored), (reader, other, by)) in rows.iter().zip([
            (&seeded.coachee, &seeded.coach, Actor::Other),
            (&seeded.coach, &seeded.coachee, Actor::You),
        ]) {
            let expected = compose(
                &SeriesCancelled {
                    parties: Parties {
                        recipient: Person::from(reader),
                        other: Person::from(other),
                        session_label: "coaching session",
                        session_label_plural: "coaching sessions",
                        organization_name: organization.name.clone(),
                    },
                    by,
                    count: 2,
                    first_date: session_when(sessions[0].date, &reader.timezone).date,
                    last_date: session_when(sessions[1].date, &reader.timezone).date,
                    calendar: Vec::new(),
                },
                &brand,
            )
            .expect("the expected email composes");
            // The calendar parts carry the send's timestamp, so they are checked on their own.
            assert!(
                OutgoingEmail {
                    attachments: Vec::new(),
                    ..stored.clone()
                } == expected,
                "{} got a different email",
                reader.email
            );
            let [cancel, orphan_cancel] = calendar_parts(stored)
                .try_into()
                .unwrap_or_else(|parts: Vec<String>| panic!("two parts: {parts:?}"));
            assert!(cancel.contains("METHOD:CANCEL"), "{cancel}");
            assert!(
                cancel.contains(&format!("UID:{}@myrefactor.com", series.id)),
                "{cancel}"
            );
            assert!(
                cancel.contains("SEQUENCE:1"),
                "outranks the invite: {cancel}"
            );
            assert!(cancel.contains("RRULE:FREQ=WEEKLY"), "{cancel}");
            assert!(
                orphan_cancel.contains(&format!("UID:{}@myrefactor.com", orphan.id)),
                "{orphan_cancel}"
            );
            assert!(
                orphan_cancel.contains("SEQUENCE:2"),
                "outranks its standalone invite: {orphan_cancel}"
            );
        }
    })
    .await;
}

/// `session` as a legacy member: invited under its own `UID` before series invites existed.
async fn legacy_member(
    db: &DatabaseConnection,
    session: &coaching_sessions::Model,
) -> coaching_sessions::Model {
    let mut active: coaching_sessions::ActiveModel = session.clone().into();
    active.ical_recurrence_id = Set(None);
    active.ical_sequence = Set(1);
    active
        .update(db)
        .await
        .expect("the session is a legacy member")
}

/// A series delete with nothing upcoming writes no cancellation: removing it is housekeeping.
#[tokio::test]
async fn deleting_a_series_with_nothing_upcoming_writes_no_cancellation() {
    within_time_limit(async {
        let db = database().await;
        let seeded = seed(&db).await;
        let (series, _) = seeded.series(&db).await;
        move_series_into_the_past(&db, series.id).await;

        crate::coaching_session_series::delete_with_future_sessions(
            &db,
            &composing(),
            &series,
            seeded.coach.id,
        )
        .await
        .expect("the delete succeeds");

        assert!(outbox(&db).await.is_empty());
    })
    .await;
}

/// A series delete the database refuses writes no cancellation.
#[tokio::test]
async fn a_refused_series_delete_writes_no_cancellation() {
    within_time_limit(async {
        let db = database().await;
        let seeded = seed(&db).await;
        let (series, sessions) = seeded.series(&db).await;
        seed_action(&db, sessions[1].id, seeded.coach.id, "Follow up").await;

        crate::coaching_session_series::delete_with_future_sessions(
            &db,
            &composing(),
            &series,
            seeded.coach.id,
        )
        .await
        .expect_err("a series with an action is refused");

        assert!(outbox(&db).await.is_empty());
    })
    .await;
}

/// A series delete whose commit fails, after its cancellations are written, leaves no
/// cancellation and the series in place: the commit is refused by a foreign key the series
/// delete breaks, which SQLite checks only at commit.
#[tokio::test]
async fn a_series_delete_whose_commit_fails_writes_no_cancellation() {
    within_time_limit(async {
        let db = database().await;
        let seeded = seed(&db).await;
        let (series, _) = seeded.series(&db).await;
        for statement in [
            "CREATE TABLE refactor_platform.commit_guard_parent (id TEXT PRIMARY KEY)",
            "CREATE TABLE refactor_platform.commit_guard (parent_id TEXT \
             REFERENCES commit_guard_parent (id) DEFERRABLE INITIALLY DEFERRED)",
            "CREATE TEMP TRIGGER a_series_delete_fails_the_commit \
             AFTER DELETE ON refactor_platform.coaching_session_series \
             BEGIN INSERT INTO commit_guard VALUES ('missing'); END",
        ] {
            db.execute_unprepared(statement)
                .await
                .expect("the commit guard is created");
        }

        crate::coaching_session_series::delete_with_future_sessions(
            &db,
            &composing(),
            &series,
            seeded.coach.id,
        )
        .await
        .expect_err("the commit fails");

        assert!(outbox(&db).await.is_empty());
        assert!(series_entity::Entity::find_by_id(series.id)
            .one(&db)
            .await
            .expect("the series reads")
            .is_some());
    })
    .await;
}

/// M9-04: the seed is a real removal, so a members-only send skips the coachee.
#[tokio::test]
async fn session_scheduled_with_the_coachee_holding_no_role_reaches_only_the_coach() {
    within_time_limit(async {
        let db = database().await;
        let seeded = seed(&db).await;
        seeded.grant_role(&db, seeded.coach.id).await;

        assert_eq!(
            schedule_session(&seeded, &db).await,
            BTreeSet::from([seeded.coach.email.clone()])
        );
    })
    .await;
}

/// M9-05: a series reschedule that strands a legacy standalone event cancels it for a coach
/// holding no role, on its own session-cancelled email, beside the coachee's series email.
#[tokio::test]
async fn a_series_reschedule_cancels_an_orphan_for_a_coach_holding_no_role() {
    within_time_limit(async {
        let (db, seeded) = seeded_with(Members::CoacheeOnly).await;
        let (series, sessions) = seeded.series(&db).await;
        legacy_member(&db, &sessions[1]).await;

        reschedule_series(&db, &seeded, &series)
            .await
            .expect("the series is rescheduled");

        assert_eq!(
            outbox_kinds(&db).await,
            [
                (
                    seeded.coachee.email.clone(),
                    "series_rescheduled".to_string()
                ),
                (seeded.coach.email.clone(), "session_cancelled".to_string()),
            ]
        );
    })
    .await;
}

/// Reschedules `series` as `seeded`'s coach to two weekly sessions starting a day later.
async fn reschedule_series(
    db: &DatabaseConnection,
    seeded: &Seeded,
    series: &series_entity::Model,
) -> Result<crate::coaching_session_series::Rescheduled, Error> {
    crate::coaching_session_series::reschedule(
        db,
        &composing(),
        series.id,
        seeded.coach.id,
        next_week() + TimeDelta::days(1),
        weekly_twice(),
        None,
    )
    .await
}

/// Moves `sessions`, from the first on, an hour later as `seeded`'s coach.
async fn reschedule_series_following(
    db: &DatabaseConnection,
    seeded: &Seeded,
    series: &series_entity::Model,
    sessions: &[coaching_sessions::Model],
) -> Result<crate::coaching_session_series::Rescheduled, Error> {
    crate::coaching_session_series::reschedule_following(
        db,
        &composing(),
        series.id,
        seeded.coach.id,
        crate::coaching_session_series::FollowingReschedule {
            coaching_session_id: sessions[0].id,
            start_at: sessions[0].date + TimeDelta::hours(1),
            duration: None,
            recurrence: None,
        },
    )
    .await
}

/// Rescheduling a series writes both participants' emails with the reschedule, coachee first,
/// each telling its reader who rescheduled it and when it started before, the earliest session
/// it replaced, and carrying the invite at the bumped `SEQUENCE` then a legacy member's
/// `CANCEL` outranking its standalone invite.
#[tokio::test]
async fn rescheduling_a_series_writes_both_emails_with_the_reschedule() {
    within_time_limit(async {
        let (db, seeded) = seeded_with(Members::Both).await;
        let (series, sessions) = seeded.series(&db).await;
        let orphan = legacy_member(&db, &sessions[1]).await;

        let rescheduled = reschedule_series(&db, &seeded, &series)
            .await
            .expect("the series is rescheduled");

        let rows = outbox(&db).await;
        assert_eq!(
            rows.iter()
                .map(|(row, _)| (row.kind.as_str(), row.recipient_user_id))
                .collect::<Vec<_>>(),
            [
                ("series_rescheduled", seeded.coachee.id),
                ("series_rescheduled", seeded.coach.id),
            ]
        );
        let [(_, to_coachee), (_, to_coach)] = [&rows[0], &rows[1]];
        assert_eq!(
            to_coachee.subject,
            format!("{} rescheduled your series", seeded.coach.full_name())
        );
        assert_eq!(
            to_coach.subject,
            format!(
                "You rescheduled your series with {}",
                seeded.coachee.full_name()
            )
        );
        let before = session_when(sessions[0].date, &seeded.coachee.timezone);
        assert!(
            to_coachee.text.contains(&format!(
                "Before:\nStarts: {} at {}",
                before.date, before.time
            )),
            "{}",
            to_coachee.text
        );
        for email in [to_coachee, to_coach] {
            let [invite, orphan_cancel] = calendar_parts(email)
                .try_into()
                .unwrap_or_else(|parts: Vec<String>| panic!("two parts: {parts:?}"));
            assert!(invite.contains("METHOD:REQUEST"), "{invite}");
            assert!(
                invite.contains(&format!("UID:{}@myrefactor.com", series.id)),
                "{invite}"
            );
            assert!(
                invite.contains(&format!("SEQUENCE:{}", rescheduled.series.ical_sequence)),
                "{invite}"
            );
            assert_eq!(rescheduled.series.ical_sequence, series.ical_sequence + 1);
            assert!(orphan_cancel.contains("METHOD:CANCEL"), "{orphan_cancel}");
            assert!(
                orphan_cancel.contains(&format!("UID:{}@myrefactor.com", orphan.id)),
                "{orphan_cancel}"
            );
            assert!(
                orphan_cancel.contains(&format!("SEQUENCE:{}", orphan.ical_sequence + 1)),
                "{orphan_cancel}"
            );
        }
    })
    .await;
}

/// A series reschedule whose commit fails, after its emails are written, leaves no email and
/// the series as it was: the commit is refused by a foreign key the rule's update breaks,
/// which SQLite checks only at commit.
#[tokio::test]
async fn a_series_reschedule_whose_commit_fails_writes_nothing() {
    within_time_limit(async {
        let (db, seeded) = seeded_with(Members::Both).await;
        let (series, _) = seeded.series(&db).await;
        for statement in [
            "CREATE TABLE refactor_platform.commit_guard_parent (id TEXT PRIMARY KEY)",
            "CREATE TABLE refactor_platform.commit_guard (parent_id TEXT \
             REFERENCES commit_guard_parent (id) DEFERRABLE INITIALLY DEFERRED)",
            "CREATE TEMP TRIGGER a_series_update_fails_the_commit \
             AFTER UPDATE ON refactor_platform.coaching_session_series \
             BEGIN INSERT INTO commit_guard VALUES ('missing'); END",
        ] {
            db.execute_unprepared(statement)
                .await
                .expect("the commit guard is created");
        }

        reschedule_series(&db, &seeded, &series)
            .await
            .expect_err("the commit fails");

        assert!(outbox(&db).await.is_empty());
        assert_eq!(
            series_entity::Entity::find_by_id(series.id)
                .one(&db)
                .await
                .expect("the series reads"),
            Some(series)
        );
    })
    .await;
}

/// Enough to compose an email, with a provider configured to send it.
fn resending() -> Config {
    Config::from_args([
        "test",
        "--resend-api-key=test_api_key",
        "--frontend-base-url=https://app.example.com",
    ])
}

/// Records that `session` moved an hour later than participants were last told.
async fn record_move(db: &DatabaseConnection, session: &coaching_sessions::Model) {
    coaching_session_pending_reschedule::record_change(
        db,
        session.id,
        Schedule {
            date: session.date - TimeDelta::hours(1),
            duration_minutes: session.duration_minutes,
        },
        Schedule::from(session),
        Utc::now().naive_utc(),
        coaching_session_pending_reschedule::LEASE,
    )
    .await
    .expect("the change is pending");
}

async fn is_pending(db: &DatabaseConnection, session_id: Id) -> bool {
    coaching_session_pending_reschedule::find(db, session_id)
        .await
        .expect("the pending row reads")
        .is_some()
}

async fn session_by_id(db: &DatabaseConnection, id: Id) -> coaching_sessions::Model {
    coaching_sessions::Entity::find_by_id(id)
        .one(db)
        .await
        .expect("the session reads")
        .expect("the session exists")
}

/// MAIL-04: a session resend skips a coach holding no role. The router refuses that coach,
/// so only a call made here reaches the member filter.
#[tokio::test]
async fn session_resend_with_the_coach_holding_no_role_reaches_only_the_coachee() {
    within_time_limit(async {
        let (db, seeded) = seeded_with(Members::CoacheeOnly).await;

        crate::coaching_session::resend_invite(&db, &resending(), seeded.session.id)
            .await
            .expect("the resend succeeds");

        assert_eq!(
            outbox_kinds(&db).await,
            [(
                seeded.coachee.email.clone(),
                "session_scheduled".to_string()
            )]
        );
    })
    .await;
}

/// MAIL-09: a series resend skips a coach holding no role.
#[tokio::test]
async fn series_resend_with_the_coach_holding_no_role_reaches_only_the_coachee() {
    within_time_limit(async {
        let (db, seeded) = seeded_with(Members::CoacheeOnly).await;
        let (series, _) = seeded.series(&db).await;

        crate::coaching_session_series::resend_invite(&db, &resending(), series.id)
            .await
            .expect("the resend succeeds");

        assert_eq!(
            outbox_kinds(&db).await,
            [(seeded.coachee.email.clone(), "series_scheduled".to_string())]
        );
    })
    .await;
}

/// A session resend writes both participants' invites at the bumped `SEQUENCE`, each under
/// the session's own `UID`, a legacy series member's included, and settles its pending
/// reschedule, which the invite told everyone.
#[tokio::test]
async fn a_session_resend_writes_both_invites_and_settles_its_reschedule() {
    within_time_limit(async {
        let (db, seeded) = seeded_with(Members::Both).await;
        let (_, members) = seeded.series(&db).await;
        let legacy = legacy_member(&db, &members[0]).await;

        for session in [&seeded.session, &legacy] {
            record_move(&db, session).await;

            crate::coaching_session::resend_invite(&db, &resending(), session.id)
                .await
                .expect("the resend succeeds");

            let rows = outbox(&db).await;
            assert_eq!(rows.len(), 2, "{rows:?}");
            let sequence = session_by_id(&db, session.id).await.ical_sequence;
            assert_eq!(sequence, session.ical_sequence + 1);
            for (_, email) in &rows {
                let invite = calendar_part(email);
                assert!(
                    invite.contains(&format!("UID:{}@myrefactor.com", session.id)),
                    "{invite}"
                );
                assert!(invite.contains(&format!("SEQUENCE:{sequence}")), "{invite}");
                assert!(!invite.contains("RECURRENCE-ID"), "{invite}");
            }
            assert!(!is_pending(&db, session.id).await);
            take_outbox_addressees(&db).await;
        }
    })
    .await;
}

/// A series resend writes both participants' invites at the bumped `SEQUENCE`, raises its
/// members to it and settles each upcoming session's pending reschedule.
#[tokio::test]
async fn a_series_resend_writes_both_invites_and_settles_each_reschedule() {
    within_time_limit(async {
        let (db, seeded) = seeded_with(Members::Both).await;
        let (series, sessions) = seeded.series(&db).await;
        for session in &sessions {
            record_move(&db, session).await;
        }

        crate::coaching_session_series::resend_invite(&db, &resending(), series.id)
            .await
            .expect("the resend succeeds");

        assert_eq!(
            outbox_kinds(&db).await,
            [
                (seeded.coachee.email.clone(), "series_scheduled".to_string()),
                (seeded.coach.email.clone(), "series_scheduled".to_string()),
            ]
        );
        let bumped = series_entity::Entity::find_by_id(series.id)
            .one(&db)
            .await
            .expect("the series reads")
            .expect("the series exists");
        assert_eq!(bumped.ical_sequence, series.ical_sequence + 1);
        for session in &sessions {
            assert_eq!(
                session_by_id(&db, session.id).await.ical_sequence,
                bumped.ical_sequence
            );
            assert!(!is_pending(&db, session.id).await);
        }
    })
    .await;
}

/// Without an email provider a resend is refused before it bumps or writes anything.
#[tokio::test]
async fn a_resend_without_an_email_provider_bumps_and_writes_nothing() {
    within_time_limit(async {
        let (db, seeded) = seeded_with(Members::Both).await;
        let (series, sessions) = seeded.series(&db).await;

        for result in [
            crate::coaching_session::resend_invite(&db, &composing(), seeded.session.id).await,
            crate::coaching_session_series::resend_invite(&db, &composing(), series.id).await,
        ] {
            let err = result.expect_err("no email can leave");
            assert_eq!(
                err.error_kind,
                DomainErrorKind::Internal(InternalErrorKind::Config)
            );
        }
        assert!(outbox(&db).await.is_empty());
        for session in sessions.iter().chain([&seeded.session]) {
            assert_eq!(session_by_id(&db, session.id).await.ical_sequence, 0);
        }
    })
    .await;
}

/// The members-only emails a notify entry point sends about a series or its sessions.
#[derive(Clone, Copy, Debug, PartialEq)]
enum MembersOnly {
    SessionScheduled,
    SeriesScheduled,
    SeriesRescheduled,
    SeriesFollowing,
}

/// Which participants hold a role.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Members {
    Both,
    CoachOnly,
    CoacheeOnly,
    Neither,
}

/// Sends `email` to whoever holds a role; returns who the outbox addressed. A reschedule
/// refuses a coachee holding no role, so it writes nothing then.
async fn send_members_only(
    email: MembersOnly,
    seeded: &Seeded,
    db: &DatabaseConnection,
) -> BTreeSet<String> {
    let (series, sessions) = seeded.series(db).await;
    match email {
        MembersOnly::SessionScheduled => return schedule_session(seeded, db).await,
        MembersOnly::SeriesScheduled => {
            return schedule_series(seeded, db, &series, &sessions).await
        }
        MembersOnly::SeriesRescheduled => {
            let _ = reschedule_series(db, seeded, &series).await;
        }
        MembersOnly::SeriesFollowing => {
            let _ = reschedule_series_following(db, seeded, &series, &sessions).await;
        }
    }
    outbox_kinds(db)
        .await
        .into_iter()
        .map(|(to, _)| to)
        .collect()
}

/// A fresh database seeded with `members` holding a role. It carries the migrations'
/// column defaults, which the create calls rely on.
async fn seeded_with(members: Members) -> (DatabaseConnection, Seeded) {
    let db = database().await;
    mirror_migration_defaults(&db).await;
    let seeded = seed(&db).await;
    if matches!(members, Members::Both | Members::CoachOnly) {
        seeded.grant_role(&db, seeded.coach.id).await;
    }
    if matches!(members, Members::Both | Members::CoacheeOnly) {
        seeded.grant_role(&db, seeded.coachee.id).await;
    }
    (db, seeded)
}

/// MAIL-01, MAIL-05, MAIL-06 and MAIL-07: each reaches only the participants holding a
/// role, and nobody when neither does. A series reschedule refuses a coachee holding no role.
#[tokio::test]
async fn members_only_emails_reach_only_participants_holding_a_role() {
    within_time_limit(async {
        // Checked through the calls that send them, in the tests named beside each.
        let elsewhere = [
            // session_scheduled_with_the_coachee_holding_no_role_reaches_only_the_coach
            (MembersOnly::SessionScheduled, Members::CoachOnly),
            // session_create_with_the_coach_holding_no_role_reaches_only_the_coachee
            (MembersOnly::SessionScheduled, Members::CoacheeOnly),
            // series_create_with_the_coach_holding_no_role_reaches_only_the_coachee
            (MembersOnly::SeriesScheduled, Members::CoacheeOnly),
        ];

        for email in [
            MembersOnly::SessionScheduled,
            MembersOnly::SeriesScheduled,
            MembersOnly::SeriesRescheduled,
            MembersOnly::SeriesFollowing,
        ] {
            for members in [
                Members::Both,
                Members::CoachOnly,
                Members::CoacheeOnly,
                Members::Neither,
            ] {
                if elsewhere.contains(&(email, members)) {
                    continue;
                }
                let (db, seeded) = seeded_with(members).await;
                let refused = matches!(
                    email,
                    MembersOnly::SeriesRescheduled | MembersOnly::SeriesFollowing
                ) && matches!(members, Members::CoachOnly | Members::Neither);
                let expected = match members {
                    _ if refused => BTreeSet::new(),
                    Members::Both => seeded.both(),
                    Members::CoachOnly => BTreeSet::from([seeded.coach.email.clone()]),
                    Members::CoacheeOnly => BTreeSet::from([seeded.coachee.email.clone()]),
                    Members::Neither => BTreeSet::new(),
                };

                let mailed = send_members_only(email, &seeded, &db).await;

                assert_eq!(mailed, expected, "{email:?} with {members:?}");
            }
        }
    })
    .await;
}

/// MAIL-01: creating a session skips a coach holding no role. The router refuses that
/// coach, so only a call made here reaches the member filter.
#[tokio::test]
async fn session_create_with_the_coach_holding_no_role_reaches_only_the_coachee() {
    within_time_limit(async {
        let (db, seeded) = seeded_with(Members::CoacheeOnly).await;
        let mut server = Server::new_async().await;
        let sent = Sent::default();
        let _mock = sent.capture(&mut server).await;
        let _tiptap = server
            .mock("POST", Matcher::Regex("^/api/documents/".to_string()))
            .with_status(200)
            .create_async()
            .await;
        let session = coaching_sessions::Model {
            id: Id::new_v4(),
            date: seeded.session.date + TimeDelta::days(1),
            ..seeded.session.clone()
        };

        crate::coaching_session::create(
            &db,
            &sending(&server),
            &EventPublisher::new(),
            session,
            seeded.coach.id,
            None,
        )
        .await
        .expect("the session is created");

        assert_eq!(
            sent.addressees(),
            BTreeSet::new(),
            "nothing is sent directly"
        );
        assert_eq!(
            outbox_kinds(&db).await,
            [(
                seeded.coachee.email.clone(),
                "session_scheduled".to_string()
            )]
        );
    })
    .await;
}

/// Two weekly sessions starting the day after next week.
fn weekly_twice() -> Recurrence {
    Recurrence {
        frequency: Frequency::Weekly,
        interval: 1,
        by_weekdays: None,
        count: Some(2),
        until: None,
    }
}

/// Creates a weekly two-session series as `seeded`'s coach under `config`.
async fn create_series(
    db: &DatabaseConnection,
    config: &Config,
    seeded: &Seeded,
) -> Result<(series_entity::Model, Vec<coaching_sessions::Model>), Error> {
    crate::coaching_session_series::create_with_sessions(
        db,
        config,
        seeded.relationship.id,
        seeded.coach.id,
        next_week() + TimeDelta::days(1),
        weekly_twice(),
        None,
    )
    .await
}

/// MAIL-05: creating a series skips a coach holding no role.
#[tokio::test]
async fn series_create_with_the_coach_holding_no_role_reaches_only_the_coachee() {
    within_time_limit(async {
        let (db, seeded) = seeded_with(Members::CoacheeOnly).await;
        let mut server = Server::new_async().await;
        let sent = Sent::default();
        let _mock = sent.capture(&mut server).await;

        create_series(&db, &sending(&server), &seeded)
            .await
            .expect("the series is created");

        assert_eq!(
            sent.addressees(),
            BTreeSet::new(),
            "nothing is sent directly"
        );
        assert_eq!(
            outbox_kinds(&db).await,
            [(seeded.coachee.email.clone(), "series_scheduled".to_string())]
        );
    })
    .await;
}

/// Creating a series writes both participants' invites with the create, coachee first,
/// ordered in their relationship, each telling its reader who scheduled it and carrying the
/// series' first invite.
#[tokio::test]
async fn creating_a_series_writes_both_invites_with_the_create() {
    within_time_limit(async {
        let (db, seeded) = seeded_with(Members::Both).await;
        let config = composing();
        let organization = organization::find_by_id(&db, seeded.relationship.organization_id)
            .await
            .expect("the organization reads");

        let (series, sessions) = create_series(&db, &config, &seeded)
            .await
            .expect("the series is created");

        let rows = outbox(&db).await;
        let conversation = Subject::CoachingRelationship(seeded.relationship.id).key();
        assert_eq!(
            rows.iter()
                .map(|(row, _)| (
                    row.kind.as_str(),
                    row.subject_key.as_str(),
                    row.recipient_user_id
                ))
                .collect::<Vec<_>>(),
            [
                ("series_scheduled", conversation.as_str(), seeded.coachee.id),
                ("series_scheduled", conversation.as_str(), seeded.coach.id),
            ]
        );
        let brand = Brand::from_config(&config).expect("the brand is configured");
        for ((_, stored), (reader, other, by)) in rows.iter().zip([
            (&seeded.coachee, &seeded.coach, Actor::Other),
            (&seeded.coach, &seeded.coachee, Actor::You),
        ]) {
            let expected = compose(
                &SeriesScheduled {
                    parties: Parties {
                        recipient: Person::from(reader),
                        other: Person::from(other),
                        session_label: "coaching session",
                        session_label_plural: "coaching sessions",
                        organization_name: organization.name.clone(),
                    },
                    by,
                    first: session_when(sessions[0].date, &reader.timezone),
                    last_date: session_when(sessions[1].date, &reader.timezone).date,
                    duration: "1 hour".to_string(),
                    cadence: weekly_twice().summary(),
                    count: 2,
                    url: format!(
                        "https://app.example.com/coaching-sessions/{}",
                        sessions[0].id
                    ),
                    calendar: Vec::new(),
                },
                &brand,
            )
            .expect("the expected email composes");
            // The calendar part carries the send's timestamp, so it is checked on its own.
            assert!(
                OutgoingEmail {
                    attachments: Vec::new(),
                    ..stored.clone()
                } == expected,
                "{} got a different email",
                reader.email
            );
            let invite = calendar_part(stored);
            assert!(invite.contains("METHOD:REQUEST"), "{invite}");
            assert!(
                invite.contains(&format!("UID:{}@myrefactor.com", series.id)),
                "{invite}"
            );
            assert!(invite.contains("SEQUENCE:0"), "{invite}");
            assert!(invite.contains("RRULE:FREQ=WEEKLY"), "{invite}");
        }
    })
    .await;
}

/// A series create whose commit fails, after its invites are written, leaves no invite and
/// no series: the commit is refused by a foreign key the series insert breaks, which SQLite
/// checks only at commit.
#[tokio::test]
async fn a_series_create_whose_commit_fails_writes_no_invite() {
    within_time_limit(async {
        let (db, seeded) = seeded_with(Members::Both).await;
        for statement in [
            "CREATE TABLE refactor_platform.commit_guard_parent (id TEXT PRIMARY KEY)",
            "CREATE TABLE refactor_platform.commit_guard (parent_id TEXT \
             REFERENCES commit_guard_parent (id) DEFERRABLE INITIALLY DEFERRED)",
            "CREATE TEMP TRIGGER a_series_fails_the_commit \
             AFTER INSERT ON refactor_platform.coaching_session_series \
             BEGIN INSERT INTO commit_guard VALUES ('missing'); END",
        ] {
            db.execute_unprepared(statement)
                .await
                .expect("the commit guard is created");
        }

        create_series(&db, &composing(), &seeded)
            .await
            .expect_err("the commit fails");

        assert!(outbox(&db).await.is_empty());
        assert!(series_entity::Entity::find()
            .all(&db)
            .await
            .expect("the series read")
            .is_empty());
    })
    .await;
}

/// Creates an action in `seeded`'s session as its coach, assigned to `assignees`, serving
/// `goal_id`, due at `due_by`.
async fn create_action(
    db: &DatabaseConnection,
    seeded: &Seeded,
    assignees: &[Id],
    goal_id: Option<Id>,
    due_by: Option<chrono::DateTime<chrono::FixedOffset>>,
) -> Result<crate::action::ActionWithAssignees, Error> {
    let now = Utc::now().fixed_offset();
    crate::action::create_with_assignees(
        db,
        &EventPublisher::new(),
        &composing(),
        &seeded.relationship,
        actions::Model {
            id: Id::new_v4(),
            coaching_session_id: seeded.session.id,
            goal_id,
            user_id: seeded.coach.id,
            body: Some("Write it down".into()),
            due_by,
            status: entity::status::Status::NotStarted,
            status_changed_at: now,
            created_at: now,
            updated_at: now,
        },
        &seeded.coach,
        Some(assignees.to_vec()),
    )
    .await
}

/// Creating an action writes each assignee's email with the create, coachee first, in their
/// relationship's conversation, each naming its reader's due day, the goal and who assigned it.
#[tokio::test]
async fn creating_an_action_writes_each_assignees_email_with_the_create() {
    within_time_limit(async {
        let (db, seeded) = seeded_with(Members::Both).await;
        let goal_id = seed_goal(
            &db,
            seeded.relationship.id,
            seeded.session.id,
            seeded.coach.id,
        )
        .await;
        let goal_title = goal::find_by_id(&db, goal_id)
            .await
            .expect("the goal reads")
            .title;
        let organization = organization::find_by_id(&db, seeded.relationship.organization_id)
            .await
            .expect("the organization reads");
        let due_by = (Utc::now() + TimeDelta::days(3)).fixed_offset();

        create_action(
            &db,
            &seeded,
            &[seeded.coach.id, seeded.coachee.id],
            Some(goal_id),
            Some(due_by),
        )
        .await
        .expect("the action is created");

        let rows = outbox(&db).await;
        let conversation = |user: Id| Subject::User(user).key();
        assert_eq!(
            rows.iter()
                .map(|(row, _)| (
                    row.kind.as_str(),
                    row.subject_key.as_str(),
                    row.recipient_user_id
                ))
                .collect::<Vec<_>>(),
            [
                (
                    "action_assigned",
                    conversation(seeded.coachee.id).as_str(),
                    seeded.coachee.id
                ),
                (
                    "action_assigned",
                    conversation(seeded.coach.id).as_str(),
                    seeded.coach.id
                ),
            ]
        );
        let brand = Brand::from_config(&composing()).expect("the brand is configured");
        for ((_, stored), (reader, other, by)) in rows.iter().zip([
            (&seeded.coachee, &seeded.coach, Actor::Other),
            (&seeded.coach, &seeded.coachee, Actor::You),
        ]) {
            let expected = compose(
                &ActionAssigned {
                    parties: Parties {
                        recipient: Person::from(reader),
                        other: Person::from(other),
                        session_label: "coaching session",
                        session_label_plural: "coaching sessions",
                        organization_name: organization.name.clone(),
                    },
                    by,
                    body: "Write it down".into(),
                    due: Some(session_when(due_by.naive_utc(), &reader.timezone)),
                    goal: goal_title.clone(),
                    url: format!(
                        "https://app.example.com/coaching-sessions/{}?tab=actions",
                        seeded.session.id
                    ),
                },
                &brand,
            )
            .expect("the expected email composes");
            assert!(
                *stored == expected,
                "{} got a different email",
                reader.email
            );
        }
    })
    .await;
}

/// MAIL-11: an action assigned to both participants writes an email only for the one holding
/// a role.
#[tokio::test]
async fn an_assignee_holding_no_role_gets_no_action_assigned_email() {
    within_time_limit(async {
        let (db, seeded) = seeded_with(Members::CoachOnly).await;

        create_action(
            &db,
            &seeded,
            &[seeded.coach.id, seeded.coachee.id],
            None,
            None,
        )
        .await
        .expect("the action is created");

        assert_eq!(
            outbox_kinds(&db).await,
            [(seeded.coach.email.clone(), "action_assigned".to_string())]
        );
    })
    .await;
}

/// An update writes emails only for the assignees it adds, with the update.
#[tokio::test]
async fn updating_an_action_writes_emails_only_for_the_assignees_it_adds() {
    within_time_limit(async {
        let (db, seeded) = seeded_with(Members::Both).await;
        let created = create_action(&db, &seeded, &[seeded.coach.id], None, None)
            .await
            .expect("the action is created");

        crate::action::update_with_assignees(
            &db,
            &EventPublisher::new(),
            &composing(),
            created.action.id,
            created.action.clone(),
            &seeded.coach,
            Some(Reassignment {
                relationship: &seeded.relationship,
                assignee_ids: vec![seeded.coach.id, seeded.coachee.id],
            }),
        )
        .await
        .expect("the action is updated");

        assert_eq!(
            outbox_kinds(&db).await,
            [
                (seeded.coach.email.clone(), "action_assigned".to_string()),
                (seeded.coachee.email.clone(), "action_assigned".to_string()),
            ]
        );
    })
    .await;
}

/// An update repeating an action's assignees writes no email: who was added is read under the
/// action's row lock.
#[tokio::test]
async fn updating_an_action_with_the_assignees_it_has_writes_no_email() {
    within_time_limit(async {
        let (db, seeded) = seeded_with(Members::Both).await;
        let assignees = vec![seeded.coach.id, seeded.coachee.id];
        let created = create_action(&db, &seeded, &assignees, None, None)
            .await
            .expect("the action is created");
        let written = outbox(&db).await.len();

        crate::action::update_with_assignees(
            &db,
            &EventPublisher::new(),
            &composing(),
            created.action.id,
            created.action.clone(),
            &seeded.coach,
            Some(Reassignment {
                relationship: &seeded.relationship,
                assignee_ids: assignees.clone(),
            }),
        )
        .await
        .expect("the action is updated");

        assert_eq!(outbox(&db).await.len(), written);
    })
    .await;
}

/// An action create whose commit fails, after its emails are written, leaves no email and no
/// action: the commit is refused by a foreign key the action insert breaks, which SQLite
/// checks only at commit.
#[tokio::test]
async fn an_action_create_whose_commit_fails_writes_no_email() {
    within_time_limit(async {
        let (db, seeded) = seeded_with(Members::Both).await;
        for statement in [
            "CREATE TABLE refactor_platform.commit_guard_parent (id TEXT PRIMARY KEY)",
            "CREATE TABLE refactor_platform.commit_guard (parent_id TEXT \
             REFERENCES commit_guard_parent (id) DEFERRABLE INITIALLY DEFERRED)",
            "CREATE TEMP TRIGGER an_action_fails_the_commit \
             AFTER INSERT ON refactor_platform.actions \
             BEGIN INSERT INTO commit_guard VALUES ('missing'); END",
        ] {
            db.execute_unprepared(statement)
                .await
                .expect("the commit guard is created");
        }

        create_action(&db, &seeded, &[seeded.coachee.id], None, None)
            .await
            .expect_err("the commit fails");

        assert!(outbox(&db).await.is_empty());
        assert!(actions::Entity::find()
            .all(&db)
            .await
            .expect("the actions read")
            .is_empty());
    })
    .await;
}

/// Writes, as the coach's whole reschedule would, the emails of `series` having moved onto
/// `moved` and replaced `replaced`, for the participants holding a role, in a transaction of
/// their own.
async fn write_rescheduled(
    db: &DatabaseConnection,
    seeded: &Seeded,
    series: &series_entity::Model,
    moved: &[coaching_sessions::Model],
    replaced: &[coaching_sessions::Model],
) {
    let member_ids = notify_member_ids(db, &seeded.relationship)
        .await
        .expect("membership reads");
    let notice =
        SeriesNotice::rescheduled(db, &composing(), &seeded.relationship, member_ids, None)
            .await
            .expect("the emails load");
    let txn = db.begin().await.expect("the transaction begins");
    notice
        .enqueue_rescheduled(
            &txn,
            &SeriesRescheduling {
                series,
                shape: SeriesInviteShape::Master,
                moved,
                replaced,
                previous: PreviousSchedule::WholeSeries {
                    start: None,
                    cadence: None,
                },
                by: seeded.coach.id,
            },
        )
        .await
        .expect("the emails are written");
    txn.commit().await.expect("the transaction commits");
}

/// A reschedule that leaves no future sessions still cancels a legacy member's standalone
/// event for both participants, under a `SEQUENCE` that outranks the invite that placed it.
#[tokio::test]
async fn a_reschedule_to_no_future_sessions_still_cancels_the_standalone_events() {
    within_time_limit(async {
        let db = database().await;
        let seeded = seed(&db).await;
        let (series, sessions) = seeded.series(&db).await;
        let orphan = coaching_sessions::Model {
            ical_recurrence_id: None,
            ical_sequence: 3,
            ..sessions[0].clone()
        };

        write_rescheduled(&db, &seeded, &series, &[], std::slice::from_ref(&orphan)).await;

        let rows = outbox(&db).await;
        assert_eq!(
            rows.iter()
                .map(|(row, email)| (row.kind.as_str(), email.to[0].email.as_str()))
                .collect::<Vec<_>>(),
            [
                ("session_cancelled", seeded.coachee.email.as_str()),
                ("session_cancelled", seeded.coach.email.as_str()),
            ]
        );
        let (_, email) = &rows[0];
        assert!(
            email.subject.starts_with("Old calendar event removed for "),
            "a replaced event, not a cancelled session: {}",
            email.subject
        );
        let cancel = calendar_part(email);
        assert!(
            cancel.contains(&format!("UID:{}@myrefactor.com", orphan.id)),
            "{cancel}"
        );
        assert!(cancel.contains("METHOD:CANCEL"), "{cancel}");
        assert!(cancel.contains("SEQUENCE:4"), "{cancel}");
    })
    .await;
}

/// Deleting an upcoming session writes both participants' cancellations with the delete,
/// coachee first, ordered in their relationship, each telling its reader who cancelled.
#[tokio::test]
async fn deleting_a_session_writes_both_cancellations_with_the_delete() {
    within_time_limit(async {
        let db = database().await;
        let seeded = seed(&db).await;
        let config = composing();
        let organization = organization::find_by_id(&db, seeded.relationship.organization_id)
            .await
            .expect("the organization reads");

        crate::coaching_session::delete(&db, &config, seeded.session.id, seeded.coach.id)
            .await
            .expect("the delete succeeds");

        let rows = outbox(&db).await;
        let conversation = Subject::CoachingRelationship(seeded.relationship.id).key();
        assert_eq!(
            rows.iter()
                .map(|(row, _)| (
                    row.kind.as_str(),
                    row.subject_key.as_str(),
                    row.recipient_user_id
                ))
                .collect::<Vec<_>>(),
            [
                (
                    "session_cancelled",
                    conversation.as_str(),
                    seeded.coachee.id
                ),
                ("session_cancelled", conversation.as_str(), seeded.coach.id),
            ]
        );
        let brand = Brand::from_config(&config).expect("the brand is configured");
        for ((_, stored), (reader, other, by)) in rows.iter().zip([
            (&seeded.coachee, &seeded.coach, Actor::Other),
            (&seeded.coach, &seeded.coachee, Actor::You),
        ]) {
            let expected = compose(
                &SessionCancelled {
                    parties: Parties {
                        recipient: Person::from(reader),
                        other: Person::from(other),
                        session_label: "coaching session",
                        session_label_plural: "coaching sessions",
                        organization_name: organization.name.clone(),
                    },
                    when: session_when(seeded.session.date, &reader.timezone),
                    reason: CancelReason::Cancelled { by },
                    calendar: Vec::new(),
                },
                &brand,
            )
            .expect("the expected email composes");
            // The calendar part carries the send's timestamp, so it is checked on its own.
            assert!(
                OutgoingEmail {
                    attachments: Vec::new(),
                    ..stored.clone()
                } == expected,
                "{} got a different email",
                reader.email
            );
            let cancel = calendar_part(stored);
            assert!(cancel.contains("METHOD:CANCEL"), "{cancel}");
            assert!(
                cancel.contains("SEQUENCE:1"),
                "outranks the invite: {cancel}"
            );
        }
    })
    .await;
}

/// A Tiptap that accepts every document call, and `config` sending it there.
async fn tiptap() -> (ServerGuard, Config) {
    let mut server = Server::new_async().await;
    server
        .mock("POST", Matcher::Regex("^/api/documents/".to_string()))
        .with_status(200)
        .create_async()
        .await;
    server
        .mock("DELETE", Matcher::Regex("^/api/documents/".to_string()))
        .with_status(200)
        .create_async()
        .await;
    let config = Config::from_args([
        "test",
        "--frontend-base-url=https://app.example.com",
        "--tiptap-auth-key=test-auth-key",
        &format!("--tiptap-url={}", server.url()),
    ]);
    (server, config)
}

/// Creating a session writes both participants' invites with the create, coachee first,
/// ordered in their relationship, each listing the goal and topic the create carried in.
#[tokio::test]
async fn creating_a_session_writes_both_invites_with_the_create() {
    within_time_limit(async {
        let (db, seeded) = seeded_with(Members::Both).await;
        let (_server, config) = tiptap().await;
        let topic = seed_topic(
            &db,
            seeded.session.id,
            seeded.coach.id,
            "Carried topic",
            0,
            false,
        )
        .await;
        crate::coaching_session_topics::ActiveModel {
            id: Set(topic),
            status: Set(crate::topic_status::Status::Deferred),
            ..Default::default()
        }
        .update(&db)
        .await
        .expect("the topic is deferred");
        let goal = seed_goal(
            &db,
            seeded.relationship.id,
            seeded.session.id,
            seeded.coach.id,
        )
        .await;
        let goal_title = crate::goals::Entity::find_by_id(goal)
            .one(&db)
            .await
            .expect("the goal reads")
            .and_then(|goal| goal.title)
            .expect("the goal has a title");
        let organization = organization::find_by_id(&db, seeded.relationship.organization_id)
            .await
            .expect("the organization reads");

        let created = crate::coaching_session::create(
            &db,
            &config,
            &EventPublisher::new(),
            coaching_sessions::Model {
                id: Id::new_v4(),
                date: seeded.session.date + TimeDelta::days(1),
                ..seeded.session.clone()
            },
            seeded.coachee.id,
            None,
        )
        .await
        .expect("the session is created");

        let rows = outbox(&db).await;
        let conversation = Subject::CoachingRelationship(seeded.relationship.id).key();
        assert_eq!(
            rows.iter()
                .map(|(row, _)| (
                    row.kind.as_str(),
                    row.subject_key.as_str(),
                    row.recipient_user_id
                ))
                .collect::<Vec<_>>(),
            [
                (
                    "session_scheduled",
                    conversation.as_str(),
                    seeded.coachee.id
                ),
                ("session_scheduled", conversation.as_str(), seeded.coach.id),
            ]
        );
        let brand = Brand::from_config(&config).expect("the brand is configured");
        for ((_, stored), (reader, other, by)) in rows.iter().zip([
            (&seeded.coachee, &seeded.coach, Actor::You),
            (&seeded.coach, &seeded.coachee, Actor::Other),
        ]) {
            let expected = compose(
                &SessionScheduled {
                    parties: Parties {
                        recipient: Person::from(reader),
                        other: Person::from(other),
                        session_label: "coaching session",
                        session_label_plural: "coaching sessions",
                        organization_name: organization.name.clone(),
                    },
                    by,
                    when: session_when(created.date, &reader.timezone),
                    duration: "1 hour".to_string(),
                    url: format!("https://app.example.com/coaching-sessions/{}", created.id),
                    calendar: Vec::new(),
                },
                &brand,
            )
            .expect("the expected email composes");
            // The calendar part carries the send's timestamp, so it is checked on its own.
            assert!(
                OutgoingEmail {
                    attachments: Vec::new(),
                    ..stored.clone()
                } == expected,
                "{} got a different email",
                reader.email
            );
            let invite = calendar_part(stored);
            assert!(invite.contains("METHOD:REQUEST"), "{invite}");
            assert!(
                invite.contains(&format!("UID:{}@myrefactor.com", created.id)),
                "{invite}"
            );
            assert!(invite.contains("Carried topic"), "{invite}");
            assert!(invite.contains(&goal_title), "{invite}");
        }
    })
    .await;
}

/// A create whose commit fails, after its invites are written, leaves no invite and no
/// session: the commit is refused by a foreign key the session insert breaks, which SQLite
/// checks only at commit.
#[tokio::test]
async fn a_create_whose_commit_fails_writes_no_invite() {
    within_time_limit(async {
        let (db, seeded) = seeded_with(Members::Both).await;
        let (_server, config) = tiptap().await;
        for statement in [
            "CREATE TABLE refactor_platform.commit_guard_parent (id TEXT PRIMARY KEY)",
            "CREATE TABLE refactor_platform.commit_guard (parent_id TEXT \
             REFERENCES commit_guard_parent (id) DEFERRABLE INITIALLY DEFERRED)",
            "CREATE TEMP TRIGGER a_session_fails_the_commit \
             AFTER INSERT ON refactor_platform.coaching_sessions \
             BEGIN INSERT INTO commit_guard VALUES ('missing'); END",
        ] {
            db.execute_unprepared(statement)
                .await
                .expect("the commit guard is created");
        }
        let id = Id::new_v4();

        crate::coaching_session::create(
            &db,
            &config,
            &EventPublisher::new(),
            coaching_sessions::Model {
                id,
                date: seeded.session.date + TimeDelta::days(1),
                ..seeded.session.clone()
            },
            seeded.coach.id,
            None,
        )
        .await
        .expect_err("the commit fails");

        assert!(outbox(&db).await.is_empty());
        assert!(coaching_sessions::Entity::find_by_id(id)
            .one(&db)
            .await
            .expect("the session reads")
            .is_none());
    })
    .await;
}

/// A delete the database refuses writes no email.
#[tokio::test]
async fn a_refused_delete_writes_no_cancellation() {
    within_time_limit(async {
        let db = database().await;
        let seeded = seed(&db).await;
        seed_action(&db, seeded.session.id, seeded.coach.id, "Follow up").await;

        crate::coaching_session::delete(&db, &composing(), seeded.session.id, seeded.coach.id)
            .await
            .expect_err("a session with an action is refused");

        assert!(outbox(&db).await.is_empty());
    })
    .await;
}

/// A series reschedule that skips a coachee holding no role writes her no cancellation for a
/// standalone event already past: that is housekeeping, not a change to announce.
#[tokio::test]
async fn a_series_reschedule_writes_no_cancellation_for_a_past_orphan() {
    within_time_limit(async {
        let db = database().await;
        let seeded = seed(&db).await;
        seeded.grant_role(&db, seeded.coach.id).await;
        let (series, sessions) = seeded.series(&db).await;
        let past_orphan = coaching_sessions::Model {
            ical_recurrence_id: None,
            ical_sequence: 1,
            date: Utc::now().naive_utc() - TimeDelta::days(1),
            ..sessions[0].clone()
        };

        write_rescheduled(
            &db,
            &seeded,
            &series,
            &sessions,
            std::slice::from_ref(&past_orphan),
        )
        .await;

        assert_eq!(
            outbox_kinds(&db).await,
            [(seeded.coach.email.clone(), "series_rescheduled".to_string())]
        );
    })
    .await;
}
