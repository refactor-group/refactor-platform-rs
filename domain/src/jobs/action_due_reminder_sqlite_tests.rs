//! Which reminders a tick writes, against a real SQL engine.

use chrono::{DateTime, TimeDelta, Utc};
use entity::{action_due_reminders, email_outbox};
use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, Set};

use super::*;
use crate::status::Status;
use crate::test_utils::email_outbox::emails;
use crate::test_utils::jobs::job_context_with;
use crate::test_utils::sqlite::fixture::{assign, seed_relationship, seed_session, set_timezone};
use crate::test_utils::sqlite::{
    database, mirror_migration_defaults, seed_membership, seed_organization, seed_user_as, utc,
    within_time_limit,
};
use crate::user_notification_settings::{upsert, Changes};
use crate::{actions, users};
use entity_api::coaching_session::find_next_dates;

/// Enough to compose an email.
fn composing() -> Config {
    Config::from_args(["test", "--frontend-base-url=https://app.example.com"])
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
    organization_id: Id,
    relationship_id: Id,
    session_id: Id,
}

/// One action to seed: its session (Dee and Cal's when `None`), due date, status, creation
/// and assignees.
struct Due {
    session_id: Option<Id>,
    due_by: DateTime<Utc>,
    status: Status,
    created_at: DateTime<Utc>,
    assignees: Vec<Id>,
}

impl Due {
    /// Not started, due Monday, created well before its reminder, assigned to `assignees`.
    fn for_(assignees: Vec<Id>) -> Self {
        Self {
            session_id: None,
            due_by: due_monday(),
            status: Status::NotStarted,
            created_at: utc(2026, 12, 10, 17, 0),
            assignees,
        }
    }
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
        let organization_id = seed_organization(&db).await;
        seed_membership(&db, coach_id, organization_id).await;
        if coachee_is_member {
            seed_membership(&db, coachee_id, organization_id).await;
        }
        let relationship_id = seed_relationship(&db, organization_id, coach_id, coachee_id).await;
        let date = utc(2026, 12, 10, 16, 0).naive_utc();
        let session_id = seed_session(&db, relationship_id, None, date).await;
        let seeded = Self {
            db,
            coachee_id,
            coach_id,
            organization_id,
            relationship_id,
            session_id,
        };
        seeded.dee_works_from("America/Chicago", 9, 0).await;
        seeded
    }

    /// Puts Dee in the IANA zone `timezone`, working from `hour:minute`.
    async fn dee_works_from(&self, timezone: &str, hour: u32, minute: u32) {
        set_timezone(&self.db, self.coachee_id, timezone).await;
        users::ActiveModel {
            id: Set(self.coachee_id),
            working_hours_start: Set(
                NaiveTime::from_hms_opt(hour, minute, 0).expect("a valid time")
            ),
            ..Default::default()
        }
        .update(&self.db)
        .await
        .expect("Dee's hours are set");
    }

    /// An action reading `body`, as `due` describes it.
    async fn action(&self, body: &str, due: Due) -> Id {
        let id = actions::ActiveModel {
            id: Set(Id::new_v4()),
            coaching_session_id: Set(due.session_id.unwrap_or(self.session_id)),
            goal_id: Set(None),
            user_id: Set(self.coach_id),
            body: Set(Some(body.to_string())),
            due_by: Set(Some(due.due_by.into())),
            status: Set(due.status),
            status_changed_at: Set(due.created_at.into()),
            created_at: Set(due.created_at.into()),
            updated_at: Set(due.created_at.into()),
        }
        .insert(&self.db)
        .await
        .expect("the action is seeded")
        .id;
        for user_id in due.assignees {
            assign(&self.db, id, user_id).await;
        }
        id
    }

    /// An open action of Dee's due Monday, created well before its reminder.
    async fn due_monday(&self, body: &str) -> Id {
        self.action(body, self.dees()).await
    }

    /// [`Due::for_`] Dee.
    fn dees(&self) -> Due {
        Due::for_(vec![self.coachee_id])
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

    /// The actions the sweep's read returns for Dee at `now`.
    async fn read_at(&self, now: DateTime<Utc>) -> Vec<Id> {
        action_due_reminder::find_candidates(&self.db, now.into(), None, PAGE_SIZE)
            .await
            .expect("the candidates read")
            .into_iter()
            .map(|c| c.action_id)
            .collect()
    }

    /// The reminders owed at the window's opening.
    async fn owed(&self) -> Vec<Candidate> {
        find_owed(&self.db, opens(), PAGE_SIZE)
            .await
            .expect("the owed reminders read")
    }

    /// Writes Dee's email of `owed` at the window's opening.
    async fn write_owed(&self, owed: &[Candidate]) {
        let ctx = job_context_with(self.db.clone(), composing());
        let due: Vec<&Candidate> = owed.iter().collect();
        write(&ctx, self.coachee_id, due[0].organization_id, &due, opens())
            .await
            .expect("the reminder writes");
    }
}

/// Runs one tick of `seeded`'s database at `now`, reading `page_size` candidates at a time
/// and starting emails for `budget`; returns what it reports.
async fn tick_limited(
    seeded: &Seeded,
    now: DateTime<Utc>,
    page_size: u64,
    budget: std::time::Duration,
) -> Outcome {
    let ctx = job_context_with(seeded.db.clone(), composing());
    tick(&ctx, now, page_size, budget)
        .await
        .expect("the tick runs")
}

/// Runs one tick of `seeded`'s database at `now`; returns each written email's addressee,
/// kind, conversation, subject and text.
async fn tick_at(seeded: &Seeded, now: DateTime<Utc>) -> Vec<(Id, String, String, String, String)> {
    tick_limited(seeded, now, PAGE_SIZE, TICK_BUDGET).await;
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

/// Each email written so far's subject.
async fn subjects(db: &DatabaseConnection) -> Vec<String> {
    emails(db)
        .await
        .into_iter()
        .map(|(_, email)| email.subject)
        .collect()
}

/// Runs one tick at `now`; returns each written email's subject.
async fn subjects_at(seeded: &Seeded, now: DateTime<Utc>) -> Vec<String> {
    tick_limited(seeded, now, PAGE_SIZE, TICK_BUDGET).await;
    subjects(&seeded.db).await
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
        assert_eq!(subject, "2 actions due tomorrow from your coaching session with Cal Coach");
        assert!(
            text.contains(
                "2 actions are due tomorrow, Monday, December 21, from your coaching sessions with Cal Coach."
            ),
            "{text}"
        );
        assert!(text.contains("- Draft the hiring plan\n"), "{text}");
        assert!(text.contains("- Send the interview rubric\n"), "{text}");
    })
    .await;
}

#[tokio::test]
async fn a_later_tick_does_not_send_it_again() {
    within_time_limit(async {
        let seeded = Seeded::new(true).await;
        seeded.due_monday("Draft the hiring plan").await;

        tick_at(&seeded, opens()).await;
        let later = opens() + TimeDelta::hours(2);
        let read = seeded.read_at(later).await;
        let written = subjects_at(&seeded, later).await;

        assert!(read.is_empty(), "a reminded pair is read again: {read:?}");
        assert_eq!(
            written,
            ["1 action due tomorrow from your coaching session with Cal Coach"]
        );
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
        let read = seeded.read_at(opens() + TimeDelta::days(1)).await;

        assert!(
            read.is_empty(),
            "the pair is read again after its new day's reminder: {read:?}"
        );

        assert_eq!(
            written,
            [
                "1 action due tomorrow from your coaching session with Cal Coach",
                "1 action due tomorrow from your coaching session with Cal Coach"
            ]
        );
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
        assert_eq!(
            on_time,
            ["1 action due tomorrow from your coaching session with Cal Coach"]
        );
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
            let due = Due {
                status: status.clone(),
                ..seeded.dees()
            };
            seeded.action("Draft the hiring plan", due).await;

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
        let due = Due {
            created_at: opens() + TimeDelta::minutes(30),
            ..seeded.dees()
        };
        seeded.action("Draft the hiring plan", due).await;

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
            .action("Draft the hiring plan", Due::for_(vec![]))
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
        let shared = Due::for_(vec![seeded.coachee_id, seeded.coach_id]);
        seeded.action("Agree on the first two roles", shared).await;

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
        let first = seeded.due_monday("Draft the hiring plan").await;
        let second = seeded.due_monday("Send the interview rubric").await;
        tick_at(&seeded, opens()).await;

        // Monday 23:58 and 23:59 in Chicago, still Monday.
        let moved = [utc(2026, 12, 22, 5, 58), utc(2026, 12, 22, 5, 59)];
        for (action, due_by) in [first, second].into_iter().zip(moved) {
            seeded.move_due(action, due_by).await;
        }
        let written = subjects_at(&seeded, opens() + TimeDelta::hours(1)).await;
        let read = seeded.read_at(opens() + TimeDelta::hours(2)).await;

        assert_eq!(
            written,
            ["2 actions due tomorrow from your coaching session with Cal Coach"]
        );
        assert!(read.is_empty(), "a moved pair is read again: {read:?}");
        let mut stored: Vec<DateTime<Utc>> = action_due_reminders::Entity::find()
            .all(&seeded.db)
            .await
            .expect("the records read")
            .into_iter()
            .map(|row| row.due_by.with_timezone(&Utc))
            .collect();
        stored.sort();
        assert_eq!(stored, moved);
    })
    .await;
}

#[tokio::test]
async fn writing_the_same_reminders_twice_sends_one_email() {
    within_time_limit(async {
        let seeded = Seeded::new(true).await;
        seeded.due_monday("Draft the hiring plan").await;
        let owed = seeded.owed().await;

        for _ in 0..2 {
            seeded.write_owed(&owed).await;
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
        let owed = seeded.owed().await;
        actions::ActiveModel {
            id: Set(action),
            status: Set(Status::Completed),
            ..Default::default()
        }
        .update(&seeded.db)
        .await
        .expect("the action completes");

        seeded.write_owed(&owed).await;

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
            let unowed = Due {
                due_by: utc(2026, 12, 21, 16, 0),
                created_at: opens() + TimeDelta::minutes(1),
                ..seeded.dees()
            };
            seeded.action(body, unowed).await;
        }
        seeded.due_monday("Draft the hiring plan").await;

        tick_limited(&seeded, opens() + TimeDelta::hours(1), 2, TICK_BUDGET).await;

        assert_eq!(
            subjects(&seeded.db).await,
            ["1 action due tomorrow from your coaching session with Cal Coach"]
        );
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
    let earlier = |status, assignee| Due {
        session_id: None,
        due_by: utc(2026, 12, 5, 18, 0),
        status,
        created_at: utc(2026, 11, 1, 12, 0),
        assignees: vec![assignee],
    };
    for (body, status) in [
        ("Still not started", Status::NotStarted),
        ("Still in progress", Status::InProgress),
        ("Still on hold", Status::OnHold),
        ("Already completed", Status::Completed),
        ("Decided against", Status::WontDo),
    ] {
        seeded
            .action(body, earlier(status, seeded.coachee_id))
            .await;
    }
    let since = Due {
        due_by: utc(2026, 12, 12, 18, 0),
        ..earlier(Status::OnHold, seeded.coachee_id)
    };
    seeded.action("Due since the session", since).await;
    seeded
        .action("Cal's own", earlier(Status::NotStarted, seeded.coach_id))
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
                    "{status}:\n\n- {body}\n  Due Sat, Dec 5 · With Cal Coach"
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

#[tokio::test]
async fn a_tick_out_of_time_never_splits_an_email_and_the_next_resumes() {
    within_time_limit(async {
        let seeded = Seeded::new(true).await;
        // Cal's action sorts between Dee's two; Cal's window opened Sunday 08:00 UTC, before
        // Dee's at 15:00.
        for (body, hour, assignee) in [
            ("Dee's first", 20, seeded.coachee_id),
            ("Cal's", 21, seeded.coach_id),
            ("Dee's second", 22, seeded.coachee_id),
        ] {
            let due = Due {
                due_by: utc(2026, 12, 21, hour, 0),
                ..Due::for_(vec![assignee])
            };
            seeded.action(body, due).await;
        }

        let outcome = tick_limited(&seeded, opens(), 1, std::time::Duration::ZERO).await;
        let first = subjects(&seeded.db).await;
        tick_limited(&seeded, opens(), 1, std::time::Duration::ZERO).await;
        tick_limited(&seeded, opens(), 1, std::time::Duration::ZERO).await;

        assert_eq!((outcome.processed, outcome.attempted), (1, 1));
        assert_eq!(
            first,
            ["1 action due tomorrow from your coaching session with Dee Coachee"]
        );
        assert_eq!(
            subjects(&seeded.db).await,
            [
                "1 action due tomorrow from your coaching session with Dee Coachee",
                "2 actions due tomorrow from your coaching session with Cal Coach",
            ]
        );
    })
    .await;
}

#[tokio::test]
async fn the_email_whose_window_opened_first_goes_first() {
    within_time_limit(async {
        let seeded = Seeded::new(true).await;
        // Ann's id sorts after every other, and her window opened first: Sunday 00:00 UTC.
        let ann = Id::from_u128(u128::MAX);
        seed_user_as(
            &seeded.db,
            ann,
            "ann@example.com".to_string(),
            ("Ann", "Early"),
            None,
        )
        .await;
        set_timezone(&seeded.db, ann, "UTC").await;
        users::ActiveModel {
            id: Set(ann),
            working_hours_start: Set(NaiveTime::MIN),
            ..Default::default()
        }
        .update(&seeded.db)
        .await
        .expect("Ann's hours are set");
        seed_membership(&seeded.db, ann, seeded.organization_id).await;
        let with_ann =
            seed_relationship(&seeded.db, seeded.organization_id, seeded.coach_id, ann).await;
        let date = utc(2026, 12, 10, 16, 0).naive_utc();
        let session_id = seed_session(&seeded.db, with_ann, None, date).await;
        seeded.due_monday("Dee's").await;
        let anns = Due {
            session_id: Some(session_id),
            ..Due::for_(vec![ann])
        };
        seeded.action("Ann's", anns).await;

        tick_limited(&seeded, opens(), PAGE_SIZE, std::time::Duration::ZERO).await;

        let written: Vec<Id> = emails(&seeded.db)
            .await
            .into_iter()
            .map(|(row, _)| row.recipient_user_id)
            .collect();
        assert_eq!(written, [ann]);
    })
    .await;
}

#[tokio::test]
async fn a_due_day_after_a_fall_back_is_reminded_in_one_email() {
    within_time_limit(async {
        let seeded = Seeded::new(true).await;
        seeded.dee_works_from("America/New_York", 0, 0).await;
        // Monday 2026-11-02 at 10:00 and 23:59 EST; the window opens Sunday 00:00 EDT,
        // 48h59m before the later one, the longest a due date can be ahead when owed.
        for (body, due_by) in [
            ("Morning", utc(2026, 11, 2, 15, 0)),
            ("Late", utc(2026, 11, 3, 4, 59)),
        ] {
            let due = Due {
                due_by,
                created_at: utc(2026, 10, 1, 12, 0),
                ..seeded.dees()
            };
            seeded.action(body, due).await;
        }

        let written = subjects_at(&seeded, utc(2026, 11, 1, 4, 0)).await;

        assert_eq!(
            written,
            ["2 actions due tomorrow from your coaching session with Cal Coach"]
        );
    })
    .await;
}

#[tokio::test]
async fn an_assignee_who_turns_the_email_off_before_the_write_gets_nothing() {
    within_time_limit(async {
        let seeded = Seeded::new(true).await;
        seeded.due_monday("Draft the hiring plan").await;
        let owed = seeded.owed().await;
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

        seeded.write_owed(&owed).await;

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
async fn each_status_lists_five_counts_the_rest_and_is_left_out_when_empty() {
    within_time_limit(async {
        let seeded = Seeded::new(true).await;
        let statuses = std::iter::repeat_n(Status::InProgress, 7)
            .chain(std::iter::repeat_n(Status::NotStarted, 2));
        for (day, status) in (1..).zip(statuses) {
            let due = Due {
                due_by: utc(2026, 11, day, 18, 0),
                status,
                created_at: utc(2026, 10, 1, 12, 0),
                ..seeded.dees()
            };
            seeded.action(&format!("Earlier {day:02}"), due).await;
        }
        seeded.due_monday("Draft the hiring plan").await;

        let written = tick_at(&seeded, opens()).await;

        let [(.., text)] = written.as_slice() else {
            panic!("one email, not {written:?}");
        };
        let (in_progress, not_started) = text
            .split_once("In progress:")
            .and_then(|(_, rest)| rest.split_once("Not started:"))
            .unwrap_or_else(|| panic!("both sections, in order: {text}"));
        let listed = |section: &str| -> Vec<String> {
            section
                .lines()
                .filter_map(|line| line.strip_prefix("- Earlier "))
                .map(str::to_owned)
                .collect()
        };
        assert_eq!(listed(in_progress), ["01", "02", "03", "04", "05"]);
        assert!(
            in_progress.contains("And 2 more in your actions."),
            "{text}"
        );
        assert_eq!(listed(not_started), ["08", "09"]);
        assert!(!not_started.contains("more in your actions"), "{text}");
        assert!(!text.contains("On hold:"), "{text}");
    })
    .await;
}

#[tokio::test]
async fn the_next_session_is_each_relationships_earliest_one_after_now() {
    within_time_limit(async {
        let seeded = Seeded::new(true).await;
        // Dee coaching Cal: a second relationship between the same two people.
        let (coach, coachee) = (seeded.coachee_id, seeded.coach_id);
        let other = seed_relationship(&seeded.db, seeded.organization_id, coach, coachee).await;
        let at = |day| utc(2026, 12, day, 16, 0).naive_utc();
        for day in [29, 22] {
            seed_session(&seeded.db, seeded.relationship_id, None, at(day)).await;
        }
        seed_session(&seeded.db, other, None, at(1)).await;

        let next = find_next_dates(
            &seeded.db,
            &[seeded.relationship_id, other],
            opens().naive_utc(),
        )
        .await
        .expect("the next sessions read");

        assert_eq!(next, [(seeded.relationship_id, at(22))]);
    })
    .await;
}

#[tokio::test]
async fn actions_with_one_person_across_two_relationships_form_one_group() {
    within_time_limit(async {
        let seeded = Seeded::new(true).await;
        // Dee coaching Cal: a second relationship between the same two people.
        let (coach, coachee) = (seeded.coachee_id, seeded.coach_id);
        let other = seed_relationship(&seeded.db, seeded.organization_id, coach, coachee).await;
        let at = |day| utc(2026, 12, day, 16, 0).naive_utc();
        seed_session(&seeded.db, seeded.relationship_id, None, at(29)).await;
        let other_session = seed_session(&seeded.db, other, None, at(22)).await;
        seeded.due_monday("Draft the hiring plan").await;
        let in_other = Due {
            session_id: Some(other_session),
            ..seeded.dees()
        };
        seeded.action("Send the interview rubric", in_other).await;

        let written = tick_at(&seeded, opens()).await;

        let [(.., subject, text)] = written.as_slice() else {
            panic!("one email, not {written:?}");
        };
        assert_eq!(
            subject,
            "2 actions due tomorrow from your coaching session with Cal Coach"
        );
        assert_eq!(text.matches("with Cal Coach is").count(), 1, "{text}");
        assert!(
            text.contains(
                "Your next coaching session with Cal Coach is Tuesday, December 22 at 10:00 AM. \
                 Before then, 2 actions are due tomorrow, Monday, December 21."
            ),
            "{text}"
        );
    })
    .await;
}

#[tokio::test]
async fn each_group_opens_with_its_relationships_next_session() {
    within_time_limit(async {
        let seeded = Seeded::new(true).await;
        // Tuesday 10:00 in Chicago.
        let date = utc(2026, 12, 22, 16, 0).naive_utc();
        seed_session(&seeded.db, seeded.relationship_id, None, date).await;
        seeded.due_monday("Draft the hiring plan").await;

        let written = tick_at(&seeded, opens()).await;

        let [(.., text)] = written.as_slice() else {
            panic!("one email, not {written:?}");
        };
        assert!(
            text.contains(
                "Your next coaching session with Cal Coach is Tuesday, December 22 at 10:00 AM. \
                 Before then, 1 action is due tomorrow, Monday, December 21."
            ),
            "{text}"
        );
    })
    .await;
}

#[tokio::test]
async fn a_next_session_at_the_due_time_is_named() {
    within_time_limit(async {
        let seeded = Seeded::new(true).await;
        // Monday 17:00 in Chicago, when the action falls due, as an accepted suggestion sets it.
        seed_session(
            &seeded.db,
            seeded.relationship_id,
            None,
            due_monday().naive_utc(),
        )
        .await;
        seeded.due_monday("Draft the hiring plan").await;

        let written = tick_at(&seeded, opens()).await;

        let [(.., text)] = written.as_slice() else {
            panic!("one email, not {written:?}");
        };
        assert!(
            text.contains(
                "Your next coaching session with Cal Coach is Monday, December 21 at 5:00 PM. \
                 Before then, 1 action is due tomorrow, Monday, December 21."
            ),
            "{text}"
        );
    })
    .await;
}

#[tokio::test]
async fn a_next_session_before_the_last_due_time_is_not_named() {
    within_time_limit(async {
        let seeded = Seeded::new(true).await;
        // Monday 10:00 in Chicago: after one action falls due at 08:00, before the other at
        // 17:00.
        let date = utc(2026, 12, 21, 16, 0).naive_utc();
        seed_session(&seeded.db, seeded.relationship_id, None, date).await;
        let morning = Due {
            due_by: utc(2026, 12, 21, 14, 0),
            ..seeded.dees()
        };
        seeded.action("Send the interview rubric", morning).await;
        seeded.due_monday("Draft the hiring plan").await;

        let written = tick_at(&seeded, opens()).await;

        let [(.., text)] = written.as_slice() else {
            panic!("one email, not {written:?}");
        };
        assert!(
            text.contains(
                "2 actions are due tomorrow, Monday, December 21, from your coaching sessions \
                 with Cal Coach."
            ),
            "{text}"
        );
    })
    .await;
}

#[tokio::test]
async fn groups_are_ordered_by_their_next_session_then_by_name() {
    within_time_limit(async {
        let seeded = Seeded::new(true).await;
        let zed = Id::new_v4();
        seed_user_as(
            &seeded.db,
            zed,
            format!("{zed}@example.com"),
            ("Zed", "Zephyr"),
            None,
        )
        .await;
        seed_membership(&seeded.db, zed, seeded.organization_id).await;
        let with_zed =
            seed_relationship(&seeded.db, seeded.organization_id, zed, seeded.coachee_id).await;
        let next = utc(2026, 12, 22, 16, 0).naive_utc();
        let session_id = seed_session(&seeded.db, with_zed, None, next).await;
        seeded.due_monday("For Cal").await;
        let for_zed = Due {
            session_id: Some(session_id),
            ..seeded.dees()
        };
        seeded.action("For Zed", for_zed).await;

        let written = tick_at(&seeded, opens()).await;

        let [(.., subject, text)] = written.as_slice() else {
            panic!("one email, not {written:?}");
        };
        assert_eq!(
            subject,
            "2 actions due tomorrow from your coaching sessions with Zed Zephyr and Cal Coach"
        );
        let zed_at = text.find("with Zed Zephyr is").expect("Zed's group");
        let cal_at = text.find("with Cal Coach.").expect("Cal's group");
        assert!(zed_at < cal_at, "{text}");
    })
    .await;
}
