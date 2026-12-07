//! What the suggested actions effect writes, and when it writes nothing, against a real SQL
//! engine.

use chrono::{NaiveDate, NaiveDateTime, TimeDelta, Utc};
use entity::coaching_session_suggested_actions_emails;
use entity::coaching_sessions;
use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, Set, TransactionTrait};

use super::*;
use crate::email_outbox::OutgoingEmail;
use crate::test_utils::email_outbox::emails as outbox;
use crate::test_utils::sqlite::fixture::{
    proposal, remove_roles, seed_completed_transcription, seed_relationship, seed_session,
    seed_suggestion, set_timezone,
};
use crate::test_utils::sqlite::{
    database, mirror_migration_defaults, seed_action, seed_membership, seed_organization,
    seed_user, within_time_limit,
};
use crate::transcript_analysis::create_pending;
use crate::transcript_suggestion::{transition, CreatedEntityType, Status};
use crate::user_notification_settings::{upsert, Changes};

/// A coach in New York and a coachee in London, both members, with a session and its
/// completed transcription.
struct Seeded {
    db: DatabaseConnection,
    session: Id,
    relationship: Id,
    coach: Id,
    coachee: Id,
    organization: Id,
    transcription: Id,
    segment: Id,
}

/// One suggestion to store: whom it is for, when it is due, and what it may repeat.
struct Suggested {
    assignees: Vec<Id>,
    due_by: Option<NaiveDateTime>,
    due_phrase: Option<&'static str>,
    duplicate_of: Option<Id>,
}

impl Suggested {
    fn for_(assignees: Vec<Id>) -> Self {
        Self {
            assignees,
            due_by: None,
            due_phrase: None,
            duplicate_of: None,
        }
    }
}

fn utc(date: (i32, u32, u32), time: (u32, u32)) -> NaiveDateTime {
    NaiveDate::from_ymd_opt(date.0, date.1, date.2)
        .and_then(|day| day.and_hms_opt(time.0, time.1, 0))
        .expect("a valid instant")
}

/// A member of `organization` in the IANA zone `timezone`.
async fn seed_member_in(db: &DatabaseConnection, organization: Id, timezone: &str) -> Id {
    let id = seed_user(db).await;
    set_timezone(db, id, timezone).await;
    seed_membership(db, id, organization).await;
    id
}

/// A session on February 10, 2026 at 15:00 UTC.
async fn seed() -> Seeded {
    let db = database().await;
    mirror_migration_defaults(&db).await;
    let organization = seed_organization(&db).await;
    let coach = seed_member_in(&db, organization, "America/New_York").await;
    let coachee = seed_member_in(&db, organization, "Europe/London").await;
    let relationship = seed_relationship(&db, organization, coach, coachee).await;
    let session = seed_session(&db, relationship, None, utc((2026, 2, 10), (15, 0))).await;
    let (transcription, segment) = seed_completed_transcription(&db, session, coach, coachee).await;
    Seeded {
        db,
        session,
        relationship,
        coach,
        coachee,
        organization,
        transcription,
        segment,
    }
}

impl Seeded {
    /// A completed action scan that stored `suggested`, numbered from one, as the pending
    /// effect it owes.
    async fn scan(&self, suggested: Vec<Suggested>) -> PendingEffect {
        let analysis = create_pending(&self.db, self.transcription, Target::Action)
            .await
            .expect("the analysis is created");
        for (index, suggestion) in suggested.into_iter().enumerate() {
            let proposal = proposal(
                self.session,
                &format!("Suggestion {}", index + 1),
                suggestion.assignees,
                suggestion.due_by.map(|due| due.and_utc().fixed_offset()),
                suggestion.due_phrase,
            );
            let duplicate_of = suggestion.duplicate_of;
            seed_suggestion(&self.db, analysis.id, self.segment, proposal, duplicate_of).await;
        }
        PendingEffect {
            id: Id::new_v4(),
            transcript_analysis_id: analysis.id,
            effect: "suggested_actions".to_string(),
            attempts: 1,
            created_at: Utc::now().naive_utc(),
            claim_id: Id::new_v4(),
        }
    }

    /// A scan of three suggestions, one for each participant and one for both.
    async fn three(&self) -> PendingEffect {
        self.scan(vec![
            Suggested::for_(vec![self.coach]),
            Suggested::for_(vec![self.coachee]),
            Suggested::for_(vec![self.coach, self.coachee]),
        ])
        .await
    }

    /// Runs the effect for `pending` in one transaction and commits it.
    async fn run(&self, pending: &PendingEffect) -> Result<(), Error> {
        let effect = SuggestedActions::from_config(&Config::from_args([
            "test",
            "--frontend-base-url=https://app.example.com",
        ]))
        .expect("the effect composes");
        let txn = self
            .db
            .begin()
            .await
            .map_err(entity_api::error::Error::from)?;
        effect.run(&txn, pending).await?;
        txn.commit().await.map_err(entity_api::error::Error::from)?;
        Ok(())
    }

    /// Each outbox row's kind, conversation and recipient, with its email, oldest first.
    async fn written(&self) -> Vec<(String, String, Id, OutgoingEmail)> {
        outbox(&self.db)
            .await
            .into_iter()
            .map(|(row, email)| (row.kind, row.subject_key, row.recipient_user_id, email))
            .collect()
    }

    /// The copy written to `recipient`.
    async fn copy_to(&self, recipient: Id) -> OutgoingEmail {
        self.written()
            .await
            .into_iter()
            .find(|(_, _, to, _)| *to == recipient)
            .map(|(_, _, _, email)| email)
            .expect("a copy was written to the recipient")
    }

    async fn recipients(&self) -> Vec<Id> {
        self.written()
            .await
            .into_iter()
            .map(|(_, _, to, _)| to)
            .collect()
    }

    async fn is_claimed(&self) -> bool {
        coaching_session_suggested_actions_emails::Entity::find_by_id(self.session)
            .one(&self.db)
            .await
            .expect("the claim reads")
            .is_some()
    }

    /// Resolves the suggestion whose body is `body` to `to`, as the coach.
    async fn resolve(&self, body: &str, to: Status) {
        let rows = entity::transcript_suggestion::Entity::find()
            .all(&self.db)
            .await
            .expect("the suggestions read");
        let suggestion = rows
            .iter()
            .find(|row| {
                read_proposal(row)
                    .is_ok_and(|proposal| proposal.action.action.body.as_deref() == Some(body))
            })
            .expect("the suggestion is stored");
        let created = (to == Status::Accepted).then(|| (CreatedEntityType::Action, Id::new_v4()));
        transition(
            &self.db,
            suggestion.id,
            Status::Pending,
            to,
            self.coach,
            created,
            Utc::now().fixed_offset(),
        )
        .await
        .expect("the suggestion moves")
        .expect("the suggestion was pending");
    }

    async fn opt_out(&self, user_id: Id) {
        upsert(
            &self.db,
            user_id,
            Changes {
                suggested_actions_email_enabled: Some(false),
            },
        )
        .await
        .expect("the setting is written");
    }
}

#[tokio::test]
async fn each_participant_gets_one_copy_in_their_own_conversation() -> Result<(), Error> {
    within_time_limit(async {
        let seeded = seed().await;
        let pending = seeded.three().await;

        seeded.run(&pending).await?;

        let written: Vec<(String, String, Id)> = seeded
            .written()
            .await
            .into_iter()
            .map(|(kind, key, to, _)| (kind, key, to))
            .collect();
        assert_eq!(
            written,
            [seeded.coachee, seeded.coach].map(|id| (
                "suggested_actions".to_string(),
                format!("user/{id}"),
                id
            ))
        );
        let text = seeded.copy_to(seeded.coach).await.text;
        assert!(
            ["Suggestion 1", "Suggestion 2", "Suggestion 3"]
                .iter()
                .all(|body| text.contains(body)),
            "{text}"
        );
        assert!(seeded.is_claimed().await);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn only_suggestions_still_waiting_for_review_are_listed() -> Result<(), Error> {
    within_time_limit(async {
        let seeded = seed().await;
        let pending = seeded.three().await;
        seeded.resolve("Suggestion 1", Status::Accepted).await;
        seeded.resolve("Suggestion 3", Status::Dismissed).await;

        seeded.run(&pending).await?;

        let email = seeded.copy_to(seeded.coach).await;
        assert!(
            email.subject.starts_with("1 suggested action from"),
            "{}",
            email.subject
        );
        assert!(email.text.contains("Suggestion 2"), "{}", email.text);
        assert!(
            ["Suggestion 1", "Suggestion 3"]
                .iter()
                .all(|body| !email.text.contains(body)),
            "{}",
            email.text
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn with_every_suggestion_resolved_nothing_is_sent_but_the_session_is_claimed(
) -> Result<(), Error> {
    within_time_limit(async {
        let seeded = seed().await;
        let pending = seeded.three().await;
        seeded.resolve("Suggestion 1", Status::Accepted).await;
        seeded.resolve("Suggestion 2", Status::Dismissed).await;
        seeded.resolve("Suggestion 3", Status::Accepted).await;

        seeded.run(&pending).await?;

        assert!(seeded.written().await.is_empty());
        assert!(seeded.is_claimed().await);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_session_claimed_before_is_not_emailed_again() -> Result<(), Error> {
    within_time_limit(async {
        let seeded = seed().await;
        let pending = seeded.three().await;
        assert!(claim(&seeded.db, seeded.session).await?);

        seeded.run(&pending).await?;

        assert!(seeded.written().await.is_empty());
        Ok(())
    })
    .await
}

#[tokio::test]
async fn an_opted_out_participant_gets_no_copy() -> Result<(), Error> {
    within_time_limit(async {
        let seeded = seed().await;
        let pending = seeded.three().await;
        seeded.opt_out(seeded.coachee).await;

        seeded.run(&pending).await?;

        assert_eq!(seeded.recipients().await, [seeded.coach]);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn with_both_opted_out_nothing_is_sent_but_the_session_is_claimed() -> Result<(), Error> {
    within_time_limit(async {
        let seeded = seed().await;
        let pending = seeded.three().await;
        seeded.opt_out(seeded.coach).await;
        seeded.opt_out(seeded.coachee).await;

        seeded.run(&pending).await?;

        assert!(seeded.written().await.is_empty());
        assert!(seeded.is_claimed().await);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_participant_who_left_the_organization_gets_no_copy() -> Result<(), Error> {
    within_time_limit(async {
        let seeded = seed().await;
        let pending = seeded.three().await;
        remove_roles(&seeded.db, seeded.coachee, seeded.organization).await;

        seeded.run(&pending).await?;

        assert_eq!(seeded.recipients().await, [seeded.coach]);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_session_deleted_before_the_run_owes_nothing() -> Result<(), Error> {
    within_time_limit(async {
        let seeded = seed().await;
        let pending = seeded.three().await;
        coaching_sessions::Entity::delete_by_id(seeded.session)
            .exec(&seeded.db)
            .await
            .map_err(entity_api::error::Error::from)?;

        seeded.run(&pending).await?;

        assert!(seeded.written().await.is_empty());
        assert!(!seeded.is_claimed().await);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_late_evening_due_date_is_the_next_day_in_london() -> Result<(), Error> {
    within_time_limit(async {
        let seeded = seed().await;
        // 23:59 on the session day in New York (EST).
        let pending = seeded
            .scan(vec![Suggested {
                due_by: Some(utc((2026, 2, 11), (4, 59))),
                ..Suggested::for_(vec![seeded.coach])
            }])
            .await;

        seeded.run(&pending).await?;

        let (coach, coachee) = (
            seeded.copy_to(seeded.coach).await.text,
            seeded.copy_to(seeded.coachee).await.text,
        );
        assert!(coach.contains("Due: Tuesday, February 10, 2026"), "{coach}");
        assert!(
            coachee.contains("Due: Wednesday, February 11, 2026"),
            "{coachee}"
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_due_date_past_a_clock_change_uses_each_recipients_new_offset() -> Result<(), Error> {
    within_time_limit(async {
        let seeded = seed().await;
        // 00:30 EDT on March 9, after New York springs forward; still March 8 in EST.
        // 00:30 BST on March 30, after London springs forward; still March 29 in GMT.
        let pending = seeded
            .scan(vec![
                Suggested {
                    due_by: Some(utc((2026, 3, 9), (4, 30))),
                    ..Suggested::for_(vec![seeded.coach])
                },
                Suggested {
                    due_by: Some(utc((2026, 3, 29), (23, 30))),
                    ..Suggested::for_(vec![seeded.coachee])
                },
            ])
            .await;

        seeded.run(&pending).await?;

        let (coach, coachee) = (
            seeded.copy_to(seeded.coach).await.text,
            seeded.copy_to(seeded.coachee).await.text,
        );
        assert!(coach.contains("Due: Monday, March 9, 2026"), "{coach}");
        assert!(coach.contains("Due: Sunday, March 29, 2026"), "{coach}");
        assert!(coachee.contains("Due: Monday, March 9, 2026"), "{coachee}");
        assert!(coachee.contains("Due: Monday, March 30, 2026"), "{coachee}");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn an_undated_suggestion_is_due_when_the_next_session_starts() -> Result<(), Error> {
    within_time_limit(async {
        let seeded = seed().await;
        let next = utc((2099, 3, 3), (15, 0));
        seed_session(&seeded.db, seeded.relationship, None, next).await;
        let pending = seeded
            .scan(vec![Suggested {
                due_phrase: Some("before the offsite"),
                ..Suggested::for_(vec![])
            }])
            .await;

        seeded.run(&pending).await?;

        let text = seeded.copy_to(seeded.coach).await.text;
        assert!(text.contains("Due: Tuesday, March 3, 2099"), "{text}");
        assert!(!text.contains("before the offsite"), "{text}");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_possible_repeat_names_the_existing_action() -> Result<(), Error> {
    within_time_limit(async {
        let seeded = seed().await;
        let existing = seed_action(
            &seeded.db,
            seeded.session,
            seeded.coach,
            "Pick the first roles to hire",
        )
        .await;
        let pending = seeded
            .scan(vec![Suggested {
                duplicate_of: Some(existing),
                ..Suggested::for_(vec![seeded.coach])
            }])
            .await;

        seeded.run(&pending).await?;

        for recipient in [seeded.coach, seeded.coachee] {
            let text = seeded.copy_to(recipient).await.text;
            assert!(
                text.contains("Possible duplicate of other action: Pick the first roles to hire"),
                "{text}"
            );
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_session_that_just_ended_reads_as_just_finished() -> Result<(), Error> {
    within_time_limit(async {
        let seeded = seed().await;
        coaching_sessions::ActiveModel {
            id: Set(seeded.session),
            date: Set(Utc::now().naive_utc() - TimeDelta::minutes(70)),
            ..Default::default()
        }
        .update(&seeded.db)
        .await
        .expect("the session moves to an hour ago");
        let pending = seeded.three().await;

        seeded.run(&pending).await?;

        let text = seeded.copy_to(seeded.coach).await.text;
        assert!(
            text.contains("the coaching session you just finished with"),
            "{text}"
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_session_that_ended_days_ago_is_named_by_its_date() -> Result<(), Error> {
    within_time_limit(async {
        let seeded = seed().await;
        let pending = seeded.three().await;

        seeded.run(&pending).await?;

        let text = seeded.copy_to(seeded.coach).await.text;
        assert!(text.contains("your coaching session with"), "{text}");
        assert!(text.contains("on Tuesday, February 10, 2026."), "{text}");
        assert!(!text.contains("just finished"), "{text}");
        Ok(())
    })
    .await
}
