//! One extraction run: transcript in, verified suggestions stored.

use chrono::Utc;
use log::*;
use meeting_ai::traits::analysis;
use meeting_ai::types::analysis::Request;
use sea_orm::{ActiveEnum, ActiveValue::Set, DatabaseConnection, TransactionTrait};

use super::effect::{Completed, Effects};
use super::{
    create_batch, distinct_names, render, verify_output, ActiveModel, Existing, NextSession,
    People, Refs, Session, Status, Suggestible, Timezones, Verified,
};
use crate::error::{DomainErrorKind, EntityErrorKind, Error, InternalErrorKind};
use crate::events::{DomainEvent, EventPublisher};
use crate::transcript_analysis::{self, complete_claimed};
use crate::transcription::{local_session_date, read_segments};
use crate::{
    action, coaching_relationship, coaching_session, cost, transcription, user, users, Id,
};

/// Upper bound on generated tokens for one answer.
const MAX_OUTPUT_TOKENS: u32 = 8192;
/// Model recorded when no model was called.
const NO_MODEL: &str = "none";

/// What one extraction run did.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The run completed its analysis and stored this many suggestions.
    Stored(usize),
    /// Another worker retook the claim, so nothing was stored.
    Superseded,
}

/// Why a run failed, kept apart so the sweep can choose between retrying and giving up.
#[derive(Debug)]
pub enum RunError {
    /// The model call failed.
    Provider(meeting_ai::Error),
    /// The model answered but the answer did not verify.
    Verification(Error),
    /// Loading or storing failed.
    Domain(Error),
}

impl From<Error> for RunError {
    fn from(err: Error) -> Self {
        Self::Domain(err)
    }
}

impl From<entity_api::error::Error> for RunError {
    fn from(err: entity_api::error::Error) -> Self {
        Self::Domain(err.into())
    }
}

/// Runs one claimed analysis end to end for target `S`, and announces it once it completes.
///
/// `analysis` is the row as returned by `claim`. Completion is conditional on that claim, so a
/// worker whose claim was retaken stores nothing and returns `Superseded`. Every completed run
/// sends `TranscriptSuggestionsChanged`, with or without suggestions, so an open page learns the
/// scan finished; a run that fails sends nothing, and its caller announces a final failure. A
/// completed run records the `effects` it owes in the same transaction.
pub async fn run<S: Suggestible>(
    db: &DatabaseConnection,
    provider: &dyn analysis::Provider,
    publisher: &EventPublisher,
    effects: &Effects,
    analysis: &transcript_analysis::Model,
) -> Result<Outcome, RunError> {
    let (outcome, coaching_session_id) = analyze::<S>(db, provider, effects, analysis).await?;
    if let Outcome::Stored(_) = outcome {
        notify::<S>(db, publisher, coaching_session_id).await;
    }
    Ok(outcome)
}

/// Runs one claimed analysis and returns how it ended, with its session's id.
async fn analyze<S: Suggestible>(
    db: &DatabaseConnection,
    provider: &dyn analysis::Provider,
    effects: &Effects,
    analysis: &transcript_analysis::Model,
) -> Result<(Outcome, Id), RunError> {
    let transcription = transcription::find_by_id(db, analysis.transcription_id)
        .await?
        .ok_or_else(not_found)?;
    let session = coaching_session::find_by_id(db, transcription.coaching_session_id).await?;
    let (relationship, coach, coachee) =
        coaching_relationship::find_with_coach_and_coachee(db, session.coaching_relationship_id)
            .await?;
    // The schedule owner's calendar is the one the model reads.
    let anchor = coaching_relationship::schedule_owner(
        &relationship,
        &coach,
        &coachee,
        session.scheduled_by_user_id,
    );

    let segments = read_segments(db, &session, transcription.id).await?;
    if segments.is_empty() {
        debug!("Analysis {} has no segments to read", analysis.id);
        let outcome = store::<S>(
            db,
            effects,
            analysis,
            session.id,
            NO_MODEL.to_string(),
            None,
            vec![],
        )
        .await?;
        return Ok((outcome, session.id));
    }

    let existing = action::find_by_coaching_session(db, session.id)
        .await?
        .into_iter()
        .map(|a| Existing {
            id: a.id,
            text: a.body.unwrap_or_default(),
        })
        .collect();
    let next_session =
        coaching_session::find_next_session(db, session.coaching_relationship_id, session.date)
            .await?
            .map(|next| NextSession {
                date: local_session_date(&next, anchor),
                start: next.date.and_utc().fixed_offset(),
            });

    let preferred = [&coach, &coachee].map(|u| u.preferred_name().into_owned());
    let [coach_name, coachee_name] = if relationship.kind.rules().names_people_in_prompt() {
        distinct_names(preferred, [&coach, &coachee].map(full_name))
    } else {
        preferred
    };

    let input = Session {
        coaching_session_id: session.id,
        people: People {
            coach_id: coach.id,
            coachee_id: coachee.id,
        },
        coach_name,
        coachee_name,
        anchor_timezone: user::timezone(anchor),
        timezones: Timezones {
            coach: user::timezone(&coach),
            coachee: user::timezone(&coachee),
        },
        kind: relationship.kind,
        start: session.date.and_utc().fixed_offset(),
        session_date: local_session_date(&session, anchor),
        next_session,
        week_end: user::week_end(anchor),
        segments: &segments,
        existing,
    };
    let refs = Refs::new(&input);

    let completion = provider
        .complete(request::<S>(&input))
        .await
        .map_err(RunError::Provider)?;
    let verified =
        verify_output::<S>(&completion.output, &input, &refs).map_err(RunError::Verification)?;
    let tokens = (
        completion.usage.input_tokens,
        completion.usage.output_tokens,
    );

    let outcome = store::<S>(
        db,
        effects,
        analysis,
        session.id,
        completion.model,
        Some(tokens),
        verified,
    )
    .await?;

    if let Outcome::Stored(_) = outcome {
        if let Err(e) =
            cost::record_llm_tokens(db, analysis.id, session.id, tokens.0, tokens.1).await
        {
            warn!(
                "Recording the cost of analysis {} failed: {e:?}",
                analysis.id
            );
        }
    }

    Ok((outcome, session.id))
}

/// The model request for one session.
pub(super) fn request<S: Suggestible>(session: &Session) -> Request {
    Request {
        instructions: S::instructions(session).into_owned(),
        content: render(session),
        schema_name: S::schema_name().to_string(),
        output_schema: S::output_schema(session),
        max_output_tokens: MAX_OUTPUT_TOKENS,
    }
}

/// Completes the claim, stores the verified rows and records the effects they owe in one
/// transaction, or none of it; wakes the effects job once that commits.
async fn store<S: Suggestible>(
    db: &DatabaseConnection,
    effects: &Effects,
    analysis: &transcript_analysis::Model,
    coaching_session_id: Id,
    model: String,
    tokens: Option<(u32, u32)>,
    verified: Vec<Verified<S::Proposal>>,
) -> Result<Outcome, RunError> {
    let now = Utc::now().fixed_offset();
    let rows = verified
        .into_iter()
        .map(|v| {
            serde_json::to_value(&v.proposal).map(|proposal| ActiveModel {
                id: Set(Id::new_v4()),
                coaching_session_id: Set(coaching_session_id),
                transcript_analysis_id: Set(analysis.id),
                target: Set(S::TARGET),
                proposal: Set(proposal),
                segment_id: Set(v.segment_id),
                quote: Set(v.quote),
                duplicate_of_id: Set(v.duplicate_of_id),
                status: Set(Status::Pending),
                resolved_by: Set(None),
                resolved_at: Set(None),
                created_entity_id: Set(None),
                created_entity_type: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
            })
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| RunError::Domain(internal(format!("Serializing a proposal failed: {e}"))))?;
    let count = rows.len();
    let token_count = |n: u32| i32::try_from(n).unwrap_or(i32::MAX);

    let txn = db.begin().await.map_err(entity_api::error::Error::from)?;
    let completed = complete_claimed(
        &txn,
        analysis,
        model,
        tokens.map(|(input, _)| token_count(input)),
        tokens.map(|(_, output)| token_count(output)),
        now,
    )
    .await?;
    if completed.is_none() {
        txn.rollback()
            .await
            .map_err(entity_api::error::Error::from)?;
        info!("Analysis {} was retaken by another worker", analysis.id);
        return Ok(Outcome::Superseded);
    }
    let suggestions = create_batch(&txn, rows).await?;
    let enqueued = effects
        .enqueue(
            &txn,
            &Completed {
                transcript_analysis_id: analysis.id,
                coaching_session_id,
                target: S::TARGET,
                suggestions: &suggestions,
            },
        )
        .await?;
    txn.commit().await.map_err(entity_api::error::Error::from)?;
    if enqueued > 0 {
        effects.wake();
    }

    info!("Analysis {} stored {count} suggestion(s)", analysis.id);
    Ok(Outcome::Stored(count))
}

/// Tells the session's participants new suggestions exist; a failed lookup only skips the event.
pub(crate) async fn notify<S: Suggestible>(
    db: &DatabaseConnection,
    publisher: &EventPublisher,
    coaching_session_id: Id,
) {
    match coaching_session::find_participant_ids(db, coaching_session_id).await {
        Ok(notify_user_ids) => {
            publisher
                .publish(DomainEvent::TranscriptSuggestionsChanged {
                    coaching_session_id,
                    target: S::TARGET.to_value(),
                    notify_user_ids,
                })
                .await
        }
        Err(e) => warn!(
            "Suggestions for session {coaching_session_id}: loading participants failed: {e:?}"
        ),
    }
}

/// `first_name last_name`.
fn full_name(user: &users::Model) -> String {
    format!("{} {}", user.first_name, user.last_name)
}

fn not_found() -> Error {
    Error {
        source: None,
        error_kind: DomainErrorKind::Internal(InternalErrorKind::Entity(EntityErrorKind::NotFound)),
    }
}

fn internal(message: String) -> Error {
    Error {
        source: None,
        error_kind: DomainErrorKind::Internal(InternalErrorKind::Other(message)),
    }
}

#[cfg(test)]
#[path = "extract_sqlite_tests.rs"]
mod sqlite_tests;
