//! Reviewing action suggestions: list, accept as an action or an agreement, dismiss and
//! restore, and scanning for them.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Duration, Utc};
use log::warn;
use sea_orm::prelude::DateTimeWithTimeZone;
use sea_orm::{ConnectionTrait, DatabaseConnection, DatabaseTransaction, TransactionTrait};
use serde::{Deserialize, Serialize};
use service::config::Config;
use utoipa::ToSchema;

use super::actions::checked_body;
use super::due_date::names_next_session;
use super::extract::notify;
use super::{
    find_by_session, transition, validation, ActionProposal, Actions, CreatedEntityType, Model,
    People, Status, Suggestible, Target,
};
use crate::action::{self, ActionForViewer, ActionWithAssignees};
use crate::agreement;
use crate::coaching_relationship::{self, ensure_assignees_are_members};
use crate::coaching_relationship_kind::Seat;
use crate::coaching_session::unless_cancelled_in;
use crate::emails::AssignmentNotice;
use crate::error::{DomainErrorKind, EntityErrorKind, Error, InternalErrorKind};
use crate::events::EventPublisher;
use crate::status::Status as ActionStatus;
use crate::transcript_analysis::Status as AnalysisStatus;
use crate::transcript_export::LabeledSegment;
use crate::{
    actions, agreements, coaching_relationship_kind, coaching_relationships, coaching_session,
    coaching_sessions, goal, transcript_analysis, transcription, users, Id,
};

/// Most suggestions one list returns: a database bound well above what real sessions collect (at
/// most 50 per scan).
pub(crate) const MAX_LISTED: u64 = 200;

/// Days after the session, or after now once it has started, until a suggestion without a due
/// date is due when no later session is scheduled.
const FALLBACK_DUE_DAYS: i64 = 7;

/// A participant reviewing the session's suggestions, as the relationship's rules see them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reviewer {
    pub user_id: Id,
    /// The relationship's other participant.
    pub other_id: Id,
    pub sees_all_actions: bool,
}

/// Where a default due date came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = domain::transcript_suggestion::review::DueSource)]
pub enum DueSource {
    NextSession,
    /// A week after a session that has not started yet.
    WeekAfterSession,
    /// A week from now.
    SevenDays,
}

/// Why a spoken deadline gave no due date.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = domain::transcript_suggestion::review::UndatedReason)]
pub enum UndatedReason {
    /// It names the next session, and none is scheduled.
    NoNextSession,
    /// It is vague or ambiguous, such as "soon" or "next week".
    NotADate,
}

/// The due date accept applies when a suggestion has none.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[schema(as = domain::transcript_suggestion::review::DefaultDue)]
pub struct DefaultDue {
    #[schema(value_type = String, format = DateTime)]
    pub at: DateTimeWithTimeZone,
    pub source: DueSource,
}

/// What a reviewer may change on an action suggestion.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = domain::transcript_suggestion::review::ActionEdits)]
pub struct ActionEdits {
    pub body: String,
    #[schema(value_type = Option<String>, format = DateTime)]
    pub due_by: Option<DateTimeWithTimeZone>,
    pub assignee_ids: Vec<Id>,
    /// The goal to link the action to; `null` or absent for none.
    #[serde(default)]
    pub goal_id: Option<Id>,
}

impl ActionEdits {
    /// `stored` with its body, due date, goal and assignees replaced by these edits.
    pub fn onto(&self, stored: &ActionProposal) -> ActionProposal {
        ActionProposal {
            action: ActionWithAssignees {
                action: actions::Model {
                    body: Some(self.body.clone()),
                    due_by: self.due_by,
                    goal_id: self.goal_id,
                    ..stored.action.action.clone()
                },
                assignee_ids: self.assignee_ids.clone(),
            },
            due_phrase: stored.due_phrase.clone(),
        }
    }
}

/// What a reviewer may change when accepting a suggestion as an agreement.
#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = domain::transcript_suggestion::review::AgreementEdits)]
pub struct AgreementEdits {
    /// The agreement's text; absent for the suggestion's own text.
    #[serde(default)]
    pub body: Option<String>,
}

/// The entity to create when accepting a suggestion, with the reviewer's edits.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(tag = "as", rename_all = "snake_case")]
#[schema(as = domain::transcript_suggestion::review::AcceptAs)]
pub enum AcceptAs {
    Action(ActionEdits),
    Agreement(AgreementEdits),
}

/// The entity accepting a suggestion created, tagged by `type`. An action carries the accepting
/// user's review marker, as every other action write does.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
#[schema(as = domain::transcript_suggestion::review::Accepted)]
pub enum Accepted {
    Action(ActionForViewer),
    Agreement(agreements::Model),
}

/// The agreement accepting `stored` creates in session `coaching_session_id`, with `edits` applied.
pub struct AgreementRevision<'a> {
    pub coaching_session_id: Id,
    pub stored: &'a ActionProposal,
    pub edits: AgreementEdits,
}

impl TryFrom<AgreementRevision<'_>> for agreements::Model {
    type Error = Error;

    /// The edited body, or the suggestion's own, trimmed; refused when blank or over 2000 characters.
    fn try_from(revision: AgreementRevision<'_>) -> Result<Self, Self::Error> {
        let body = checked_body(
            revision
                .edits
                .body
                .as_deref()
                .or(revision.stored.action.action.body.as_deref()),
            "Agreement",
        )?;
        let placeholder = DateTime::<Utc>::UNIX_EPOCH.fixed_offset();
        Ok(agreements::Model {
            id: Id::nil(),
            coaching_session_id: revision.coaching_session_id,
            body: Some(body.to_string()),
            user_id: Id::nil(),
            created_at: placeholder,
            updated_at: placeholder,
        })
    }
}

/// An action suggestion as reviewers see it.
#[derive(Clone, Debug, PartialEq, Serialize, ToSchema)]
#[schema(as = domain::transcript_suggestion::review::ActionSuggestion)]
pub struct ActionSuggestion {
    pub id: Id,
    pub coaching_session_id: Id,
    /// The action accept will create, with `due_phrase` as the spoken deadline.
    pub proposal: ActionProposal,
    pub quote: String,
    pub segment: SourceSegment,
    /// The existing action this may repeat; `null` when not flagged or that action is gone.
    pub duplicate_of: Option<DuplicateOf>,
    pub default_due: DefaultDue,
    /// Why the spoken `due_phrase` gave no due date; `null` when it did, or when none was spoken.
    pub undated_reason: Option<UndatedReason>,
    #[schema(value_type = String, format = DateTime)]
    pub created_at: DateTimeWithTimeZone,
    /// Who dismissed or accepted the suggestion; `null` while pending.
    pub resolved_by: Option<Id>,
    /// When it was dismissed or accepted; `null` while pending.
    #[schema(value_type = Option<String>, format = DateTime)]
    pub resolved_at: Option<DateTimeWithTimeZone>,
}

/// The transcript segment a suggestion came from.
#[derive(Clone, Debug, PartialEq, Serialize, ToSchema)]
#[schema(as = domain::transcript_suggestion::review::SourceSegment)]
pub struct SourceSegment {
    pub id: Id,
    pub start_ms: i32,
    pub speaker_role: Option<coaching_relationship_kind::Role>,
    pub speaker_label: String,
}

/// An existing action a suggestion may repeat.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[schema(as = domain::transcript_suggestion::review::DuplicateOf)]
pub struct DuplicateOf {
    pub action_id: Id,
    pub body: Option<String>,
}

/// Where scanning the session's latest transcript for suggested actions stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = domain::transcript_suggestion::review::ScanStatus)]
pub enum ScanStatus {
    /// Suggestions are not configured, its relationship suggests no actions, or the session
    /// has no completed transcript.
    Unavailable,
    /// The latest completed transcript was never scanned.
    None,
    Pending,
    Processing,
    Completed,
    Failed,
}

impl From<AnalysisStatus> for ScanStatus {
    fn from(status: AnalysisStatus) -> Self {
        match status {
            AnalysisStatus::Pending => Self::Pending,
            AnalysisStatus::Processing => Self::Processing,
            AnalysisStatus::Completed => Self::Completed,
            AnalysisStatus::Failed => Self::Failed,
        }
    }
}

/// A session's scan state as clients see it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[schema(as = domain::transcript_suggestion::review::Scan)]
pub struct Scan {
    pub status: ScanStatus,
}

/// `user_id` as a reviewer of `relationship`; `None` when they aren't in it.
pub fn reviewer_of(user_id: Id, relationship: &coaching_relationships::Model) -> Option<Reviewer> {
    relationship.seat(user_id).map(|seat| Reviewer {
        user_id,
        other_id: match seat {
            Seat::CoachId => relationship.coachee_id,
            Seat::CoacheeId => relationship.coach_id,
        },
        sees_all_actions: relationship.kind.rules().sees_all_actions(seat),
    })
}

/// Whether `reviewer` may act on a suggestion assigned to `stored`, optionally changing it to `requested`.
///
/// One who sees all actions may always act. Anyone else may not touch a suggestion assigned only
/// to the other participant, nor add or remove the other participant.
pub fn may_act(reviewer: Reviewer, stored: &[Id], requested: Option<&[Id]>) -> bool {
    let has_other = |ids: &[Id]| ids.contains(&reviewer.other_id);
    let others_only = has_other(stored) && !stored.contains(&reviewer.user_id);
    let moves_other = requested.is_some_and(|r| has_other(r) != has_other(stored));
    reviewer.sees_all_actions || (!others_only && !moves_other)
}

/// The due date accept applies when a suggestion has none.
///
/// The next session's start when it has not started yet, otherwise seven days after the later of
/// this session's start and `now`.
pub async fn default_due(
    db: &impl ConnectionTrait,
    session: &coaching_sessions::Model,
    now: DateTime<Utc>,
) -> Result<DefaultDue, Error> {
    let next =
        coaching_session::find_next_session(db, session.coaching_relationship_id, session.date)
            .await?;
    Ok(next
        .map(|n| n.date.and_utc())
        .filter(|start| *start > now)
        .map(|start| DefaultDue {
            at: start.fixed_offset(),
            source: DueSource::NextSession,
        })
        .unwrap_or_else(|| {
            let start = session.date.and_utc();
            let (from, source) = if start > now {
                (start, DueSource::WeekAfterSession)
            } else {
                (now, DueSource::SevenDays)
            };
            DefaultDue {
                at: (from + Duration::days(FALLBACK_DUE_DAYS)).fixed_offset(),
                source,
            }
        }))
}

/// The session's action suggestions in `status`, oldest first.
///
/// A row whose proposal or segment cannot be read is skipped with a warning.
pub async fn list_actions(
    db: &DatabaseConnection,
    session: &coaching_sessions::Model,
    status: Status,
    now: DateTime<Utc>,
) -> Result<Vec<ActionSuggestion>, Error> {
    let rows = find_by_session(db, session.id, Target::Action, status, MAX_LISTED).await?;
    if rows.len() as u64 == MAX_LISTED {
        warn!(
            "Session {} lists the first {MAX_LISTED} {status:?} suggestions; any more are not shown",
            session.id
        );
    }
    if rows.is_empty() {
        return Ok(vec![]);
    }

    let default_due = default_due(db, session, now).await?;
    let segments = segments_of(db, session, &rows).await?;
    let duplicates = duplicates_of(db, session.id, &rows).await?;

    Ok(rows
        .into_iter()
        .filter_map(|row| {
            let proposal = read_proposal(&row)
                .inspect_err(|_| warn!("Suggestion {} has an unreadable proposal", row.id))
                .ok()?;
            let Some(segment) = segments.get(&row.segment_id) else {
                warn!("Suggestion {} has no readable segment", row.id);
                return None;
            };
            Some(ActionSuggestion {
                undated_reason: undated_reason(&proposal, &default_due),
                id: row.id,
                coaching_session_id: row.coaching_session_id,
                proposal,
                quote: row.quote,
                segment: SourceSegment {
                    id: segment.id,
                    start_ms: segment.start_ms,
                    speaker_role: segment.speaker_role,
                    speaker_label: segment.speaker_label.clone(),
                },
                duplicate_of: row
                    .duplicate_of_id
                    .and_then(|id| duplicates.get(&id).cloned()),
                default_due: default_due.clone(),
                created_at: row.created_at,
                resolved_by: row.resolved_by,
                resolved_at: row.resolved_at,
            })
        })
        .collect())
}

/// Why a spoken deadline gave no due date; `None` when it did, or nothing was spoken.
///
/// A phrase naming the next session resolves once one is scheduled, so it then has no reason.
fn undated_reason(proposal: &ActionProposal, default_due: &DefaultDue) -> Option<UndatedReason> {
    let phrase = proposal
        .due_phrase
        .as_deref()
        .filter(|_| proposal.action.action.due_by.is_none())?;
    match (names_next_session(phrase), default_due.source) {
        (true, DueSource::NextSession) => None,
        (true, _) => Some(UndatedReason::NoNextSession),
        (false, _) => Some(UndatedReason::NotADate),
    }
}

/// Accepts a pending suggestion as the entity `accept_as` names, or as its own target, unedited,
/// when `None`.
pub async fn accept(
    db: &DatabaseConnection,
    publisher: &EventPublisher,
    config: &Config,
    user: &users::Model,
    suggestion: Model,
    accept_as: Option<AcceptAs>,
    now: DateTime<Utc>,
) -> Result<Accepted, Error> {
    let edits = match accept_as {
        Some(AcceptAs::Agreement(edits)) => {
            return accept_agreement(db, publisher, user, suggestion, edits, now)
                .await
                .map(Accepted::Agreement);
        }
        Some(AcceptAs::Action(edits)) => Some(edits),
        None => None,
    };
    accept_action(db, publisher, config, user, suggestion, edits, now)
        .await
        .map(Accepted::Action)
}

/// Creates the suggested action, applying `edits` when given, and marks the suggestion accepted.
///
/// The accepting user owns the action. Without a due date it gets `default_due`. The action and
/// the transition commit together, so a suggestion accepted twice creates one action, and with
/// them each assignee's assignment email. An assignee no longer in the organization refuses it
/// with a 409.
pub async fn accept_action(
    db: &DatabaseConnection,
    publisher: &EventPublisher,
    config: &Config,
    user: &users::Model,
    suggestion: Model,
    edits: Option<ActionEdits>,
    now: DateTime<Utc>,
) -> Result<ActionForViewer, Error> {
    let stored = read_proposal(&suggestion)?;
    let requested = edits.as_ref().map(|e| e.assignee_ids.as_slice());
    let (session, relationship) = authorize(db, user, &suggestion, &stored, requested).await?;
    let proposed = match edits {
        Some(edits) => revise(edits.onto(&stored), &stored, people_of(&relationship))?,
        None => stored.action,
    };
    goal::ensure_in_relationship(
        db,
        proposed.action.goal_id,
        session.coaching_relationship_id,
    )
    .await?;
    ensure_assignees_are_members(db, &relationship, &proposed.assignee_ids).await?;

    let due_by = match proposed.action.due_by {
        Some(due_by) => due_by,
        None => default_due(db, &session, now).await?.at,
    };
    let model = actions::Model {
        coaching_session_id: suggestion.coaching_session_id,
        due_by: Some(due_by),
        status: ActionStatus::NotStarted,
        ..proposed.action
    };
    let notice = AssignmentNotice::of(
        db,
        config,
        &relationship,
        model.goal_id,
        &proposed.assignee_ids,
    )
    .await;

    let txn = db.begin().await.map_err(entity_api::error::Error::from)?;
    let created = entity_api::action::create_with_assignees(
        &txn,
        model,
        user.id,
        Some(proposed.assignee_ids),
    )
    .await;
    let (created, txn) =
        unless_cancelled_in(db, suggestion.coaching_session_id, created, txn).await?;
    let marker = entity_api::action_review::mark_written(&txn, user.id, &created.action).await?;
    let txn = mark_accepted(
        txn,
        suggestion.id,
        user.id,
        (CreatedEntityType::Action, created.action.id),
        now,
    )
    .await?;
    AssignmentNotice::enqueue(
        notice.as_ref(),
        &txn,
        &created.action,
        &created.assignee_ids,
        user.id,
    )
    .await?;
    txn.commit().await.map_err(entity_api::error::Error::from)?;

    action::publish_action_changed(db, publisher, &created, true).await;
    notify::<Actions>(db, publisher, suggestion.coaching_session_id).await;
    Ok(ActionForViewer {
        action: created,
        viewer_last_reviewed_at: Some(marker),
    })
}

/// Creates an agreement from the suggestion's text, or `edits`' body, and marks the suggestion
/// accepted.
///
/// The same reviewers who may accept it as an action may accept it as an agreement. The accepting
/// user owns the agreement; assignees, due date and goal are not carried over.
async fn accept_agreement(
    db: &DatabaseConnection,
    publisher: &EventPublisher,
    user: &users::Model,
    suggestion: Model,
    edits: AgreementEdits,
    now: DateTime<Utc>,
) -> Result<agreements::Model, Error> {
    let stored = read_proposal(&suggestion)?;
    authorize(db, user, &suggestion, &stored, None).await?;
    let model = agreements::Model::try_from(AgreementRevision {
        coaching_session_id: suggestion.coaching_session_id,
        stored: &stored,
        edits,
    })?;

    let txn = db.begin().await.map_err(entity_api::error::Error::from)?;
    let created = entity_api::agreement::create(&txn, model, user.id).await;
    let (created, txn) =
        unless_cancelled_in(db, suggestion.coaching_session_id, created, txn).await?;
    mark_accepted(
        txn,
        suggestion.id,
        user.id,
        (CreatedEntityType::Agreement, created.id),
        now,
    )
    .await?
    .commit()
    .await
    .map_err(entity_api::error::Error::from)?;

    agreement::publish_agreement_changed(db, publisher, &created, true).await;
    notify::<Actions>(db, publisher, suggestion.coaching_session_id).await;
    Ok(created)
}

/// Marks a pending suggestion accepted as having created `created`, handing `txn` back; one no
/// longer pending rolls `txn` back and is a 409, so a suggestion creates at most one entity.
async fn mark_accepted(
    txn: DatabaseTransaction,
    suggestion_id: Id,
    user_id: Id,
    created: (CreatedEntityType, Id),
    now: DateTime<Utc>,
) -> Result<DatabaseTransaction, Error> {
    let accepted = transition(
        &txn,
        suggestion_id,
        Status::Pending,
        Status::Accepted,
        user_id,
        Some(created),
        now.fixed_offset(),
    )
    .await?;
    if accepted.is_none() {
        txn.rollback()
            .await
            .map_err(entity_api::error::Error::from)?;
        return Err(conflict("Only a pending suggestion can be accepted."));
    }
    Ok(txn)
}

/// Dismisses a pending suggestion.
pub async fn dismiss(
    db: &DatabaseConnection,
    publisher: &EventPublisher,
    user: &users::Model,
    suggestion: Model,
    now: DateTime<Utc>,
) -> Result<Model, Error> {
    resolve(
        db,
        publisher,
        user,
        suggestion,
        (Status::Pending, Status::Dismissed),
        now,
        "Only a pending suggestion can be dismissed.",
    )
    .await
}

/// Returns a dismissed suggestion to pending.
pub async fn restore(
    db: &DatabaseConnection,
    publisher: &EventPublisher,
    user: &users::Model,
    suggestion: Model,
    now: DateTime<Utc>,
) -> Result<Model, Error> {
    resolve(
        db,
        publisher,
        user,
        suggestion,
        (Status::Dismissed, Status::Pending),
        now,
        "Only a dismissed suggestion can be restored.",
    )
    .await
}

/// Moves a suggestion between statuses after the permission check.
async fn resolve(
    db: &DatabaseConnection,
    publisher: &EventPublisher,
    user: &users::Model,
    suggestion: Model,
    (from, to): (Status, Status),
    now: DateTime<Utc>,
    refusal: &str,
) -> Result<Model, Error> {
    let stored = read_proposal(&suggestion)?;
    authorize(db, user, &suggestion, &stored, None).await?;

    let moved = transition(
        db,
        suggestion.id,
        from,
        to,
        user.id,
        None,
        now.fixed_offset(),
    )
    .await?
    .ok_or_else(|| conflict(refusal))?;
    notify::<Actions>(db, publisher, suggestion.coaching_session_id).await;
    Ok(moved)
}

/// Where scanning the session's latest completed transcript for suggested actions stands.
pub async fn scan_status(
    db: &DatabaseConnection,
    config: &Config,
    session: &coaching_sessions::Model,
) -> Result<ScanStatus, Error> {
    Ok(match scannable(db, config, session).await? {
        None => ScanStatus::Unavailable,
        Some((_, None)) => ScanStatus::None,
        Some((_, Some(analysis))) => analysis.status.into(),
    })
}

/// Queues a scan of the session's latest completed transcript that never ran or failed.
///
/// A scan that is running or already completed is never repeated.
pub async fn start_scan(
    db: &DatabaseConnection,
    publisher: &EventPublisher,
    config: &Config,
    session: &coaching_sessions::Model,
) -> Result<ScanStatus, Error> {
    let (transcription_id, analysis) = scannable(db, config, session)
        .await?
        .ok_or_else(|| validation("Transcript suggestions are not available for this session."))?;

    match analysis.map(|a| (a.id, a.status)) {
        None => queue_scan(db, transcription_id).await?,
        Some((id, AnalysisStatus::Failed)) => {
            transcript_analysis::restart_failed(db, id, Utc::now().fixed_offset())
                .await?
                .ok_or_else(|| conflict(SCAN_RUNNING))?;
        }
        Some((_, AnalysisStatus::Pending | AnalysisStatus::Processing)) => {
            return Err(conflict(SCAN_RUNNING))
        }
        Some((_, AnalysisStatus::Completed)) => {
            return Err(conflict("Transcript already scanned for actions."))
        }
    }

    notify::<Actions>(db, publisher, session.id).await;
    Ok(ScanStatus::Pending)
}

const SCAN_RUNNING: &str = "A scan is already running.";

/// The latest transcription's id and its action analysis, or `None` when nothing can be
/// scanned: suggestions are not configured, the relationship's rules suggest no actions, or
/// no transcript completed.
async fn scannable(
    db: &DatabaseConnection,
    config: &Config,
    session: &coaching_sessions::Model,
) -> Result<Option<(Id, Option<transcript_analysis::Model>)>, Error> {
    if config.assembly_ai_api_key().is_none() {
        return Ok(None);
    }
    let relationship =
        coaching_relationship::find_by_id(db, session.coaching_relationship_id).await?;
    if !relationship.kind.rules().suggests_actions() {
        return Ok(None);
    }
    let Some(latest) = transcription::find_by_coaching_session(db, session.id)
        .await?
        .filter(|t| t.status == transcription::TranscriptionStatus::Completed)
    else {
        return Ok(None);
    };
    let analysis =
        transcript_analysis::find_by_transcription_and_target(db, latest.id, Target::Action)
            .await?;
    Ok(Some((latest.id, analysis)))
}

/// Records a pending action analysis; one created meanwhile by another request is a conflict.
async fn queue_scan(db: &DatabaseConnection, transcription_id: Id) -> Result<(), Error> {
    let Err(e) = transcript_analysis::create_pending(db, transcription_id, Target::Action).await
    else {
        return Ok(());
    };
    match transcript_analysis::find_by_transcription_and_target(
        db,
        transcription_id,
        Target::Action,
    )
    .await?
    {
        Some(_) => Err(conflict(SCAN_RUNNING)),
        None => Err(e.into()),
    }
}

/// Loads the suggestion's session and relationship, and rejects a user who may not act on it.
async fn authorize(
    db: &DatabaseConnection,
    user: &users::Model,
    suggestion: &Model,
    stored: &ActionProposal,
    requested: Option<&[Id]>,
) -> Result<(coaching_sessions::Model, coaching_relationships::Model), Error> {
    let (session, relationship) =
        coaching_session::find_by_id_with_coaching_relationship(db, suggestion.coaching_session_id)
            .await?;
    reviewer_of(user.id, &relationship)
        .filter(|reviewer| may_act(*reviewer, Actions::assignees(stored), requested))
        .map(|_| (session, relationship))
        .ok_or_else(Error::forbidden)
}

fn people_of(relationship: &coaching_relationships::Model) -> People {
    People {
        coach_id: relationship.coach_id,
        coachee_id: relationship.coachee_id,
    }
}

/// The action `edits` describe on top of `stored`, with a trimmed body and no repeated assignee.
fn revise(
    edits: ActionProposal,
    stored: &ActionProposal,
    people: People,
) -> Result<ActionWithAssignees, Error> {
    Actions::check(&edits, people)?;
    let assignee_ids = edits
        .action
        .assignee_ids
        .iter()
        .fold(Vec::new(), |mut ids, id| {
            if !ids.contains(id) {
                ids.push(*id);
            }
            ids
        });

    Ok(ActionWithAssignees {
        action: actions::Model {
            body: edits.action.action.body.map(|b| b.trim().to_string()),
            due_by: edits.action.action.due_by,
            goal_id: edits.action.action.goal_id,
            status: ActionStatus::NotStarted,
            ..stored.action.action.clone()
        },
        assignee_ids,
    })
}

/// Labeled segments by id, read once per transcription the rows came from.
async fn segments_of(
    db: &DatabaseConnection,
    session: &coaching_sessions::Model,
    rows: &[Model],
) -> Result<HashMap<Id, LabeledSegment>, Error> {
    let analysis_ids: HashSet<Id> = rows.iter().map(|r| r.transcript_analysis_id).collect();
    let transcription_ids: HashSet<Id> =
        transcript_analysis::find_by_ids(db, analysis_ids.into_iter().collect())
            .await?
            .into_iter()
            .map(|a| a.transcription_id)
            .collect();

    let mut segments = HashMap::new();
    for transcription_id in transcription_ids {
        segments.extend(
            transcription::read_segments(db, session, transcription_id)
                .await?
                .into_iter()
                .map(|s| (s.id, s)),
        );
    }
    Ok(segments)
}

/// The session's actions that some row flags as a duplicate, by id.
async fn duplicates_of(
    db: &DatabaseConnection,
    coaching_session_id: Id,
    rows: &[Model],
) -> Result<HashMap<Id, DuplicateOf>, Error> {
    let flagged: HashSet<Id> = rows.iter().filter_map(|r| r.duplicate_of_id).collect();
    if flagged.is_empty() {
        return Ok(HashMap::new());
    }
    Ok(action::find_by_coaching_session(db, coaching_session_id)
        .await?
        .into_iter()
        .filter(|a| flagged.contains(&a.id))
        .map(|a| {
            (
                a.id,
                DuplicateOf {
                    action_id: a.id,
                    body: a.body,
                },
            )
        })
        .collect())
}

pub(super) fn read_proposal(suggestion: &Model) -> Result<ActionProposal, Error> {
    serde_json::from_value(suggestion.proposal.clone()).map_err(|e| {
        internal(format!(
            "Suggestion {} has an unreadable proposal: {e}",
            suggestion.id
        ))
    })
}

fn conflict(message: &str) -> Error {
    entity_error(EntityErrorKind::Conflict {
        message: message.to_string(),
        details: None,
    })
}

fn entity_error(kind: EntityErrorKind) -> Error {
    Error {
        source: None,
        error_kind: DomainErrorKind::Internal(InternalErrorKind::Entity(kind)),
    }
}

fn internal(message: String) -> Error {
    Error {
        source: None,
        error_kind: DomainErrorKind::Internal(InternalErrorKind::Other(message)),
    }
}

#[cfg(test)]
#[path = "review_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "review_sqlite_tests.rs"]
mod sqlite_tests;
