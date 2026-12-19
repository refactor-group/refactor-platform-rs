//! Which reminders a tick writes, against a real SQL engine.

use chrono::{DateTime, TimeDelta, TimeZone, Utc};
use sea_orm::{ActiveModelTrait, DatabaseConnection, Set};

use super::*;
use crate::coaching_relationship_kind::Kind;
use crate::status::Status;
use crate::test_utils::email_outbox::emails;
use crate::test_utils::jobs::job_context_with;
use crate::test_utils::sqlite::{
    database, mirror_migration_defaults, seed_membership, seed_organization, seed_user_as,
    within_time_limit,
};
use crate::user_notification_settings::{upsert, Changes};
use crate::{actions, coaching_relationships, coaching_sessions, users};
use entity::{actions_users, email_outbox};
use sea_orm::EntityTrait;

/// Enough to compose an email.
fn composing() -> Config {
    Config::from_args(["test", "--frontend-base-url=https://app.example.com"])
}

fn utc(y: i32, m: u32, d: u32, h: u32, min: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(y, m, d, h, min, 0)
        .single()
        .expect("a valid instant")
}

/// Monday 2026-12-21, 17:00 in Chicago.
fn due_monday() -> DateTime<Utc> {
    utc(2026, 12, 21, 23, 0)
}

/// Sunday 09:00 in Chicago, when Dee's reminder of Monday's actions opens.
fn opens() -> DateTime<Utc> {
    utc(2026, 12, 20, 15, 0)
}

/// Monday 00:00 in Chicago, when it closes.
fn closes() -> DateTime<Utc> {
    utc(2026, 12, 21, 6, 0)
}

/// Dee Coachee, in Chicago and working from 09:00, coached by Cal Coach; both members.
struct Seeded {
    db: DatabaseConnection,
    coachee_id: Id,
    coach_id: Id,
    session_id: Id,
}

impl Seeded {
    async fn new(coachee_is_member: bool) -> Self {
        let db = database().await;
        mirror_migration_defaults(&db).await;
        let person = |first: &'static str, last: &'static str| {
            let db = &db;
            async move {
                let id = Id::new_v4();
                seed_user_as(db, id, format!("{id}@example.com"), (first, last), None).await
            }
        };
        let (coach_id, coachee_id) = (person("Cal", "Coach").await, person("Dee", "Coachee").await);
        users::ActiveModel {
            id: Set(coachee_id),
            timezone: Set("America/Chicago".to_string()),
            working_hours_start: Set(NaiveTime::from_hms_opt(9, 0, 0).expect("a valid time")),
            ..Default::default()
        }
        .update(&db)
        .await
        .expect("the coachee's hours are set");
        let organization_id = seed_organization(&db).await;
        seed_membership(&db, coach_id, organization_id).await;
        if coachee_is_member {
            seed_membership(&db, coachee_id, organization_id).await;
        }
        let now = Utc::now();
        let relationship_id = Id::new_v4();
        coaching_relationships::ActiveModel {
            id: Set(relationship_id),
            organization_id: Set(organization_id),
            coach_id: Set(coach_id),
            coachee_id: Set(coachee_id),
            kind: Set(Kind::Coaching),
            slug: Set(format!("relationship-{relationship_id}")),
            created_at: Set(now.into()),
            updated_at: Set(now.into()),
        }
        .insert(&db)
        .await
        .expect("the relationship is seeded");
        let session_id = coaching_sessions::ActiveModel {
            id: Set(Id::new_v4()),
            coaching_relationship_id: Set(relationship_id),
            coaching_session_series_id: Set(None),
            ical_sequence: Set(0),
            ical_recurrence_id: Set(None),
            collab_document_name: Set(None),
            date: Set(utc(2026, 12, 10, 16, 0).naive_utc()),
            duration_minutes: Set(60),
            title: Set(None),
            meeting_url: Set(None),
            provider: Set(None),
            created_at: Set(now.into()),
            updated_at: Set(now.into()),
            hydrated_at: Set(None),
            scheduled_by_user_id: Set(coach_id),
            meeting_url_created_by_user_id: Set(None),
        }
        .insert(&db)
        .await
        .expect("the session is seeded")
        .id;
        Self {
            db,
            coachee_id,
            coach_id,
            session_id,
        }
    }

    /// An action reading `body`, due at `due_by`, in `status`, created at `created_at`,
    /// assigned to `assignees`.
    async fn action(
        &self,
        body: &str,
        due_by: DateTime<Utc>,
        status: Status,
        created_at: DateTime<Utc>,
        assignees: &[Id],
    ) -> Id {
        let id = actions::ActiveModel {
            id: Set(Id::new_v4()),
            coaching_session_id: Set(self.session_id),
            goal_id: Set(None),
            user_id: Set(self.coach_id),
            body: Set(Some(body.to_string())),
            due_by: Set(Some(due_by.into())),
            status: Set(status),
            status_changed_at: Set(created_at.into()),
            created_at: Set(created_at.into()),
            updated_at: Set(created_at.into()),
        }
        .insert(&self.db)
        .await
        .expect("the action is seeded")
        .id;
        for &user_id in assignees {
            actions_users::ActiveModel {
                id: Set(Id::new_v4()),
                action_id: Set(id),
                user_id: Set(user_id),
                created_at: Set(created_at.into()),
                updated_at: Set(created_at.into()),
            }
            .insert(&self.db)
            .await
            .expect("the assignee is seeded");
        }
        id
    }

    /// An open action of Dee's due Monday, created well before its reminder.
    async fn due_monday(&self, body: &str) -> Id {
        self.action(
            body,
            due_monday(),
            Status::NotStarted,
            utc(2026, 12, 10, 17, 0),
            &[self.coachee_id],
        )
        .await
    }

    async fn move_due(&self, action_id: Id, due_by: DateTime<Utc>) {
        actions::ActiveModel {
            id: Set(action_id),
            due_by: Set(Some(due_by.into())),
            ..Default::default()
        }
        .update(&self.db)
        .await
        .expect("the due date moves");
    }
}

/// Runs one tick of `seeded`'s database at `now`; returns each written email's addressee,
/// kind, conversation, subject and text.
async fn tick_at(seeded: &Seeded, now: DateTime<Utc>) -> Vec<(Id, String, String, String, String)> {
    let ctx = job_context_with(seeded.db.clone(), composing());
    tick(&ctx, now, PAGE_SIZE).await.expect("the tick runs");
    emails(&seeded.db)
        .await
        .into_iter()
        .map(|(row, email)| {
            (
                row.recipient_user_id,
                row.kind,
                row.subject_key,
                email.subject,
                email.text,
            )
        })
        .collect()
}

/// Each written email's subject.
async fn subjects_at(seeded: &Seeded, now: DateTime<Utc>) -> Vec<String> {
    tick_at(seeded, now)
        .await
        .into_iter()
        .map(|(.., subject, _)| subject)
        .collect()
}

#[tokio::test]
async fn one_email_lists_every_action_due_tomorrow_in_the_assignees_own_conversation() {
    within_time_limit(async {
        let seeded = Seeded::new(true).await;
        seeded.due_monday("Draft the hiring plan").await;
        seeded.due_monday("Send the interview rubric").await;

        let written = tick_at(&seeded, opens() + TimeDelta::hours(1)).await;

        let [(recipient, kind, conversation, subject, text)] = written.as_slice() else {
            panic!("one email, not {written:?}");
        };
        assert_eq!(*recipient, seeded.coachee_id);
        assert_eq!(kind, "actions_due");
        assert_eq!(*conversation, format!("user/{}", seeded.coachee_id));
        assert_eq!(subject, "2 actions due tomorrow");
        assert!(
            text.contains("- Draft the hiring plan\n  With Cal Coach"),
            "{text}"
        );
        assert!(text.contains("- Send the interview rubric\n"), "{text}");
        assert!(text.contains("Monday, December 21, 2026"), "{text}");
    })
    .await;
}

#[tokio::test]
async fn a_later_tick_does_not_send_it_again() {
    within_time_limit(async {
        let seeded = Seeded::new(true).await;
        seeded.due_monday("Draft the hiring plan").await;

        tick_at(&seeded, opens()).await;
        let written = subjects_at(&seeded, opens() + TimeDelta::hours(2)).await;

        assert_eq!(written, ["1 action due tomorrow"]);
    })
    .await;
}

#[tokio::test]
async fn moving_the_due_date_reminds_again_for_the_new_day() {
    within_time_limit(async {
        let seeded = Seeded::new(true).await;
        let action = seeded.due_monday("Draft the hiring plan").await;
        tick_at(&seeded, opens()).await;

        seeded
            .move_due(action, due_monday() + TimeDelta::days(1))
            .await;
        let written = subjects_at(&seeded, opens() + TimeDelta::days(1)).await;

        assert_eq!(written, ["1 action due tomorrow", "1 action due tomorrow"]);
    })
    .await;
}

#[tokio::test]
async fn the_reminder_goes_out_from_the_start_of_working_hours_the_day_before() {
    within_time_limit(async {
        let seeded = Seeded::new(true).await;
        seeded.due_monday("Draft the hiring plan").await;

        let early = subjects_at(&seeded, opens() - TimeDelta::minutes(1)).await;
        let on_time = subjects_at(&seeded, opens()).await;

        assert!(early.is_empty(), "{early:?}");
        assert_eq!(on_time, ["1 action due tomorrow"]);
    })
    .await;
}

#[tokio::test]
async fn an_action_whose_due_day_has_begun_is_not_reminded() {
    within_time_limit(async {
        let seeded = Seeded::new(true).await;
        seeded.due_monday("Draft the hiring plan").await;

        let written = subjects_at(&seeded, closes()).await;

        assert!(written.is_empty(), "{written:?}");
    })
    .await;
}

#[tokio::test]
async fn only_open_actions_are_reminded() {
    within_time_limit(async {
        for (status, reminded) in [
            (Status::NotStarted, true),
            (Status::InProgress, true),
            (Status::OnHold, false),
            (Status::Completed, false),
            (Status::WontDo, false),
        ] {
            let seeded = Seeded::new(true).await;
            seeded
                .action(
                    "Draft the hiring plan",
                    due_monday(),
                    status.clone(),
                    utc(2026, 12, 10, 17, 0),
                    &[seeded.coachee_id],
                )
                .await;

            let written = subjects_at(&seeded, opens()).await;

            assert_eq!(!written.is_empty(), reminded, "{status:?}: {written:?}");
        }
    })
    .await;
}

#[tokio::test]
async fn an_action_created_after_its_reminder_time_is_not_reminded() {
    within_time_limit(async {
        let seeded = Seeded::new(true).await;
        seeded
            .action(
                "Draft the hiring plan",
                due_monday(),
                Status::NotStarted,
                opens() + TimeDelta::minutes(30),
                &[seeded.coachee_id],
            )
            .await;

        let written = subjects_at(&seeded, opens() + TimeDelta::hours(1)).await;

        assert!(written.is_empty(), "{written:?}");
    })
    .await;
}

#[tokio::test]
async fn an_unassigned_action_is_not_reminded() {
    within_time_limit(async {
        let seeded = Seeded::new(true).await;
        seeded
            .action(
                "Draft the hiring plan",
                due_monday(),
                Status::NotStarted,
                utc(2026, 12, 10, 17, 0),
                &[],
            )
            .await;

        let written = subjects_at(&seeded, opens()).await;

        assert!(written.is_empty(), "{written:?}");
    })
    .await;
}

#[tokio::test]
async fn an_assignee_who_turned_the_email_off_is_not_reminded() {
    within_time_limit(async {
        let seeded = Seeded::new(true).await;
        seeded.due_monday("Draft the hiring plan").await;
        upsert(
            &seeded.db,
            seeded.coachee_id,
            Changes {
                action_due_reminder_email_enabled: Some(false),
                ..Default::default()
            },
        )
        .await
        .expect("the setting saves");

        let written = subjects_at(&seeded, opens()).await;

        assert!(written.is_empty(), "{written:?}");
    })
    .await;
}

#[tokio::test]
async fn an_assignee_no_longer_in_the_organization_is_not_reminded() {
    within_time_limit(async {
        let seeded = Seeded::new(false).await;
        seeded.due_monday("Draft the hiring plan").await;

        let written = subjects_at(&seeded, opens()).await;

        assert!(written.is_empty(), "{written:?}");
    })
    .await;
}

#[tokio::test]
async fn each_assignee_of_a_shared_action_is_reminded_in_their_own_zone() {
    within_time_limit(async {
        let seeded = Seeded::new(true).await;
        seeded
            .action(
                "Agree on the first two roles",
                due_monday(),
                Status::NotStarted,
                utc(2026, 12, 10, 17, 0),
                &[seeded.coachee_id, seeded.coach_id],
            )
            .await;

        // Cal is in UTC, working from 08:00: his window opened Sunday 08:00 UTC.
        let written: Vec<Id> = tick_at(&seeded, opens())
            .await
            .into_iter()
            .map(|(recipient, ..)| recipient)
            .collect();

        assert_eq!(written.len(), 2, "{written:?}");
        assert!(written.contains(&seeded.coachee_id) && written.contains(&seeded.coach_id));
    })
    .await;
}

#[tokio::test]
async fn moving_the_due_time_within_its_day_sends_nothing_more() {
    within_time_limit(async {
        let seeded = Seeded::new(true).await;
        let action = seeded.due_monday("Draft the hiring plan").await;
        tick_at(&seeded, opens()).await;

        // Monday 23:59 in Chicago, still Monday.
        seeded.move_due(action, utc(2026, 12, 22, 5, 59)).await;
        let written = subjects_at(&seeded, opens() + TimeDelta::hours(1)).await;

        assert_eq!(written, ["1 action due tomorrow"]);
    })
    .await;
}

#[tokio::test]
async fn writing_the_same_reminders_twice_sends_one_email() {
    within_time_limit(async {
        let seeded = Seeded::new(true).await;
        seeded.due_monday("Draft the hiring plan").await;
        let ctx = job_context_with(seeded.db.clone(), composing());
        let owed = find_owed(&seeded.db, opens(), PAGE_SIZE)
            .await
            .expect("the owed reminders read");
        let due: Vec<&Candidate> = owed.iter().collect();

        for _ in 0..2 {
            write(
                &ctx,
                seeded.coachee_id,
                due[0].organization_id,
                &due,
                opens(),
            )
            .await
            .expect("the reminder writes");
        }

        assert_eq!(emails(&seeded.db).await.len(), 1);
    })
    .await;
}

#[tokio::test]
async fn an_action_completed_after_it_was_read_is_not_sent() {
    within_time_limit(async {
        let seeded = Seeded::new(true).await;
        let action = seeded.due_monday("Draft the hiring plan").await;
        let ctx = job_context_with(seeded.db.clone(), composing());
        let owed = find_owed(&seeded.db, opens(), PAGE_SIZE)
            .await
            .expect("the owed reminders read");
        actions::ActiveModel {
            id: Set(action),
            status: Set(Status::Completed),
            ..Default::default()
        }
        .update(&seeded.db)
        .await
        .expect("the action completes");

        let due: Vec<&Candidate> = owed.iter().collect();
        write(
            &ctx,
            seeded.coachee_id,
            due[0].organization_id,
            &due,
            opens(),
        )
        .await
        .expect("the reminder writes");

        assert!(emails(&seeded.db).await.is_empty());
        assert!(entity::action_due_reminders::Entity::find()
            .all(&seeded.db)
            .await
            .expect("the records read")
            .is_empty());
    })
    .await;
}

#[tokio::test]
async fn an_owed_reminder_behind_a_page_of_unowed_ones_is_still_sent() {
    within_time_limit(async {
        let seeded = Seeded::new(true).await;
        // Due earlier on Monday, but created after the reminder time: never owed.
        for body in ["One", "Two", "Three"] {
            seeded
                .action(
                    body,
                    utc(2026, 12, 21, 16, 0),
                    Status::NotStarted,
                    opens() + TimeDelta::minutes(1),
                    &[seeded.coachee_id],
                )
                .await;
        }
        seeded.due_monday("Draft the hiring plan").await;
        let ctx = job_context_with(seeded.db.clone(), composing());

        tick(&ctx, opens() + TimeDelta::hours(1), 2)
            .await
            .expect("the tick runs");

        let subjects: Vec<String> = emails(&seeded.db)
            .await
            .into_iter()
            .map(|(_, email)| email.subject)
            .collect();
        assert_eq!(subjects, ["1 action due tomorrow"]);
    })
    .await;
}

#[tokio::test]
async fn the_email_is_never_sent_once_the_due_day_begins() {
    within_time_limit(async {
        let seeded = Seeded::new(true).await;
        seeded.due_monday("Draft the hiring plan").await;

        tick_at(&seeded, opens()).await;

        let rows = email_outbox::Entity::find()
            .all(&seeded.db)
            .await
            .expect("the outbox reads");
        let deadlines: Vec<_> = rows.into_iter().map(|row| row.deadline).collect();
        assert_eq!(deadlines, [Some(closes().naive_utc())]);
    })
    .await;
}

/// Seeds Dee's actions from before the relationship's only past session, on 2026-12-10:
/// one of each status due 2026-12-05, one on hold due after that session, and Cal's.
async fn seed_earlier(seeded: &Seeded) {
    let created = utc(2026, 11, 1, 12, 0);
    let before = utc(2026, 12, 5, 18, 0);
    for (body, status) in [
        ("Still not started", Status::NotStarted),
        ("Still in progress", Status::InProgress),
        ("Still on hold", Status::OnHold),
        ("Already completed", Status::Completed),
        ("Decided against", Status::WontDo),
    ] {
        seeded
            .action(body, before, status, created, &[seeded.coachee_id])
            .await;
    }
    seeded
        .action(
            "Due since the session",
            utc(2026, 12, 12, 18, 0),
            Status::OnHold,
            created,
            &[seeded.coachee_id],
        )
        .await;
    seeded
        .action(
            "Cal's own",
            before,
            Status::NotStarted,
            created,
            &[seeded.coach_id],
        )
        .await;
}

#[tokio::test]
async fn the_email_lists_the_assignees_actions_still_open_from_before_the_last_session() {
    within_time_limit(async {
        let seeded = Seeded::new(true).await;
        seed_earlier(&seeded).await;
        seeded.due_monday("Draft the hiring plan").await;

        let written = tick_at(&seeded, opens()).await;

        let [(.., text)] = written.as_slice() else {
            panic!("one email, not {written:?}");
        };
        let earlier = text
            .split_once("Still open from before your last session:")
            .map(|(_, earlier)| earlier)
            .unwrap_or_else(|| panic!("no earlier section: {text}"));
        for (body, status) in [
            ("Still not started", "Not started"),
            ("Still in progress", "In progress"),
            ("Still on hold", "On hold"),
        ] {
            assert!(
                earlier.contains(&format!(
                    "- {body}\n  {status} · Due Sat, Dec 5 · With Cal Coach"
                )),
                "{body}: {text}"
            );
        }
        for absent in [
            "Already completed",
            "Decided against",
            "Due since the session",
            "Cal's own",
        ] {
            assert!(!text.contains(absent), "{absent}: {text}");
        }
    })
    .await;
}

#[tokio::test]
async fn earlier_actions_alone_send_no_email() {
    within_time_limit(async {
        let seeded = Seeded::new(true).await;
        seed_earlier(&seeded).await;

        let written = subjects_at(&seeded, opens()).await;

        assert!(written.is_empty(), "{written:?}");
    })
    .await;
}
