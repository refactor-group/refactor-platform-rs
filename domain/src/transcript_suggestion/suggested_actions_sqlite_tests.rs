//! What the suggested actions effect writes, and when it writes nothing, against a real SQL
//! engine.

use chrono::{DateTime, NaiveDate, NaiveDateTime, TimeDelta, Utc};
use entity::coaching_session_suggested_actions_emails;
use entity::meeting_recording::{self, MeetingRecordingStatus};
use entity::transcription::TranscriptionStatus;
use entity::{actions, coaching_relationships, coaching_sessions, transcript_segment, users};
use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, Set, TransactionTrait};

use super::*;
use crate::action::ActionWithAssignees;
use crate::email_outbox::OutgoingEmail;
use crate::status::Status as ActionStatus;
use crate::test_utils::email_outbox::emails as outbox;
use crate::test_utils::sqlite::fixture::remove_roles;
use crate::test_utils::sqlite::{
    database, mirror_migration_defaults, seed_action, seed_membership, seed_organization,
    within_time_limit,
};
use crate::transcript_analysis::create_pending;
use crate::transcript_suggestion::{
    create_batch, transition, ActionProposal, ActiveModel, CreatedEntityType, Status,
};
use crate::user_notification_settings::{upsert, Changes};

/// A coach in New York and a coachee in London, both members, with a session and its
/// completed transcription.
struct Seeded {
    db: DatabaseConnection,
    session: coaching_sessions::Model,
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

async fn seed_user_in(db: &DatabaseConnection, timezone: &str) -> Id {
    let id = Id::new_v4();
    let now = Utc::now();
    users::ActiveModel {
        id: Set(id),
        email: Set(format!("{id}@example.com")),
        first_name: Set("Test".to_string()),
        last_name: Set(timezone.to_string()),
        display_name: Set(None),
        password: Set(None),
        github_username: Set(None),
        github_profile_url: Set(None),
        timezone: Set(timezone.to_string()),
        default_coaching_session_duration_minutes: Set(60),
        working_hours_start: Set(crate::working_hours::default_start()),
        working_hours_end: Set(crate::working_hours::default_end()),
        created_at: Set(now.into()),
        updated_at: Set(now.into()),
    }
    .insert(db)
    .await
    .expect("the user is seeded")
    .id
}

/// A session on February 10, 2026 at 15:00 UTC.
async fn seed() -> Seeded {
    let db = database().await;
    mirror_migration_defaults(&db).await;
    let coach = seed_user_in(&db, "America/New_York").await;
    let coachee = seed_user_in(&db, "Europe/London").await;
    let organization = seed_organization(&db).await;
    seed_membership(&db, coach, organization).await;
    seed_membership(&db, coachee, organization).await;
    let now = Utc::now();

    let relationship_id = Id::new_v4();
    coaching_relationships::ActiveModel {
        id: Set(relationship_id),
        organization_id: Set(organization),
        coach_id: Set(coach),
        coachee_id: Set(coachee),
        kind: Set(crate::coaching_relationship_kind::Kind::Coaching),
        slug: Set(format!("relationship-{relationship_id}")),
        created_at: Set(now.into()),
        updated_at: Set(now.into()),
    }
    .insert(&db)
    .await
    .expect("the relationship is seeded");

    let session = coaching_sessions::ActiveModel {
        id: Set(Id::new_v4()),
        coaching_relationship_id: Set(relationship_id),
        coaching_session_series_id: Set(None),
        ical_sequence: Set(0),
        ical_recurrence_id: Set(None),
        collab_document_name: Set(None),
        date: Set(utc((2026, 2, 10), (15, 0))),
        duration_minutes: Set(60),
        title: Set(None),
        meeting_url: Set(None),
        provider: Set(None),
        created_at: Set(now.into()),
        updated_at: Set(now.into()),
        hydrated_at: Set(None),
        scheduled_by_user_id: Set(coach),
        meeting_url_created_by_user_id: Set(None),
    }
    .insert(&db)
    .await
    .expect("the session is seeded");

    let recording_id = Id::new_v4();
    meeting_recording::ActiveModel {
        id: Set(recording_id),
        coaching_session_id: Set(session.id),
        bot_id: Set(Some(format!("bot-{recording_id}"))),
        status: Set(MeetingRecordingStatus::Completed),
        video_url: Set(None),
        audio_url: Set(None),
        duration_seconds: Set(None),
        started_at: Set(None),
        ended_at: Set(None),
        error_message: Set(None),
        created_at: Set(now.into()),
        updated_at: Set(now.into()),
    }
    .insert(&db)
    .await
    .expect("the recording is seeded");

    let transcription = entity::transcription::ActiveModel {
        id: Set(Id::new_v4()),
        coaching_session_id: Set(session.id),
        meeting_recording_id: Set(recording_id),
        external_id: Set(format!("ext-{recording_id}")),
        recall_recording_id: Set(None),
        status: Set(TranscriptionStatus::Completed),
        language_code: Set(None),
        speaker_count: Set(None),
        word_count: Set(None),
        duration_seconds: Set(None),
        confidence: Set(None),
        error_message: Set(None),
        created_at: Set(now.into()),
        updated_at: Set(now.into()),
    }
    .insert(&db)
    .await
    .expect("the transcription is seeded")
    .id;

    let segment = transcript_segment::ActiveModel {
        id: Set(Id::new_v4()),
        transcription_id: Set(transcription),
        participant_id: Set(None),
        speaker_label: Set("A".to_string()),
        text: Set("What will you do next?".to_string()),
        start_ms: Set(0),
        end_ms: Set(900),
        confidence: Set(None),
        sentiment: Set(None),
        created_at: Set(now.into()),
    }
    .insert(&db)
    .await
    .expect("the segment is seeded")
    .id;

    Seeded {
        db,
        session,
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
        let now = Utc::now().fixed_offset();
        let placeholder = DateTime::<Utc>::UNIX_EPOCH.fixed_offset();
        let rows = suggested
            .into_iter()
            .enumerate()
            .map(|(index, s)| {
                let proposal = ActionProposal {
                    action: ActionWithAssignees {
                        action: actions::Model {
                            id: Id::nil(),
                            coaching_session_id: self.session.id,
                            goal_id: None,
                            user_id: Id::nil(),
                            body: Some(format!("Suggestion {}", index + 1)),
                            due_by: s.due_by.map(|due| due.and_utc().fixed_offset()),
                            status: ActionStatus::NotStarted,
                            status_changed_at: placeholder,
                            created_at: placeholder,
                            updated_at: placeholder,
                        },
                        assignee_ids: s.assignees,
                    },
                    due_phrase: s.due_phrase.map(str::to_string),
                };
                ActiveModel {
                    id: Set(Id::new_v4()),
                    coaching_session_id: Set(self.session.id),
                    transcript_analysis_id: Set(analysis.id),
                    target: Set(Target::Action),
                    proposal: Set(serde_json::to_value(proposal).expect("the proposal serializes")),
                    segment_id: Set(self.segment),
                    quote: Set("a quote".to_string()),
                    duplicate_of_id: Set(s.duplicate_of),
                    status: Set(Status::Pending),
                    resolved_by: Set(None),
                    resolved_at: Set(None),
                    created_entity_id: Set(None),
                    created_entity_type: Set(None),
                    created_at: Set(now),
                    updated_at: Set(now),
                }
            })
            .collect();
        create_batch(&self.db, rows)
            .await
            .expect("the suggestions are stored");
        PendingEffect {
            id: Id::new_v4(),
            transcript_analysis_id: analysis.id,
            effect: "suggested_actions".to_string(),
            attempts: 1,
            created_at: now.naive_utc(),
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

    /// The text of the copy written to `recipient`.
    async fn text_to(&self, recipient: Id) -> String {
        self.written()
            .await
            .into_iter()
            .find(|(_, _, to, _)| *to == recipient)
            .map(|(_, _, _, email)| email.text)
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
        coaching_session_suggested_actions_emails::Entity::find_by_id(self.session.id)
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
        let text = seeded.text_to(seeded.coach).await;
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

        let (_, _, _, email) = seeded
            .written()
            .await
            .into_iter()
            .find(|(_, _, to, _)| *to == seeded.coach)
            .expect("a copy was written to the coach");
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
        assert!(claim(&seeded.db, seeded.session.id).await?);

        seeded.run(&pending).await?;

        assert!(seeded.written().await.is_empty());
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_session_is_claimed_the_first_time_only() -> Result<(), Error> {
    within_time_limit(async {
        let seeded = seed().await;

        assert!(
            claim(&seeded.db, seeded.session.id).await?,
            "the first claim takes it"
        );
        assert!(
            !claim(&seeded.db, seeded.session.id).await?,
            "the second finds it taken"
        );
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
        coaching_sessions::Entity::delete_by_id(seeded.session.id)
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
            seeded.text_to(seeded.coach).await,
            seeded.text_to(seeded.coachee).await,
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
            seeded.text_to(seeded.coach).await,
            seeded.text_to(seeded.coachee).await,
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
async fn a_spoken_deadline_is_quoted_when_no_date_was_read() -> Result<(), Error> {
    within_time_limit(async {
        let seeded = seed().await;
        let pending = seeded
            .scan(vec![Suggested {
                due_phrase: Some("before the offsite"),
                ..Suggested::for_(vec![])
            }])
            .await;

        seeded.run(&pending).await?;

        let text = seeded.text_to(seeded.coach).await;
        assert!(text.contains("For: No one yet"), "{text}");
        assert!(text.contains("Due: \"before the offsite\""), "{text}");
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
            seeded.session.id,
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
            let text = seeded.text_to(recipient).await;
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
            id: Set(seeded.session.id),
            date: Set(Utc::now().naive_utc() - TimeDelta::minutes(70)),
            ..Default::default()
        }
        .update(&seeded.db)
        .await
        .expect("the session moves to an hour ago");
        let pending = seeded.three().await;

        seeded.run(&pending).await?;

        let text = seeded.text_to(seeded.coach).await;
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

        let text = seeded.text_to(seeded.coach).await;
        assert!(text.contains("your coaching session with"), "{text}");
        assert!(text.contains("on Tuesday, February 10, 2026."), "{text}");
        assert!(!text.contains("just finished"), "{text}");
        Ok(())
    })
    .await
}
