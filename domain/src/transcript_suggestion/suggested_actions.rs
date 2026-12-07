//! The suggested actions email, owed once per session after its first action scan that stored
//! a suggestion.

use std::collections::HashMap;

use async_trait::async_trait;
use chrono::Utc;
use entity_api::coaching_session_suggested_actions_email::claim;
use log::*;
use sea_orm::DatabaseTransaction;
use service::config::Config;

use super::effect::{Completed, Effect, PendingEffect};
use super::review::{default_due, read_proposal};
use super::{find_pending_by_analysis, Actions, Model, Suggestible, Target};
use crate::emails::{can_compose, SuggestedAction, SuggestedActionsNotice};
use crate::error::Error;
use crate::{action, coaching_sessions, Id};

/// Emails each participant still in the organization, with the email turned on, the actions
/// suggested from their session, the first time a scan of it suggests any.
pub struct SuggestedActions {
    config: Config,
}

impl SuggestedActions {
    /// The effect for `config`, or `None`, warning once, when no email can be composed.
    pub fn from_config(config: &Config) -> Option<Self> {
        if !can_compose(config) {
            warn!("[suggested-actions] FRONTEND_BASE_URL is not set, suggested actions emails disabled");
            return None;
        }
        Some(Self {
            config: config.clone(),
        })
    }
}

#[async_trait]
impl Effect for SuggestedActions {
    fn name(&self) -> &'static str {
        "suggested_actions"
    }

    fn wants(&self, completed: &Completed<'_>) -> bool {
        completed.target == Target::Action && !completed.suggestions.is_empty()
    }

    /// Claims the session, then writes its emails, all in `txn`. A session cancelled since
    /// the scan owes nothing, and one claimed before is not emailed again. The claim is taken
    /// even when nobody receives a copy.
    async fn run(&self, txn: &DatabaseTransaction, pending: &PendingEffect) -> Result<(), Error> {
        let Some(session) = entity_api::coaching_session::find_by_transcript_analysis_id(
            txn,
            pending.transcript_analysis_id,
        )
        .await?
        else {
            debug!(
                "[suggested-actions] analysis {} has no session; nothing owed",
                pending.transcript_analysis_id
            );
            return Ok(());
        };
        if !claim(txn, session.id).await? {
            debug!(
                "[suggested-actions] session {} was emailed before",
                session.id
            );
            return Ok(());
        }
        let actions = listed(txn, &session, pending.transcript_analysis_id).await?;
        // Keeps the claim: a later recording must not send a first summary.
        if actions.is_empty() {
            return Ok(());
        }
        SuggestedActionsNotice::load(txn, &self.config, session.coaching_relationship_id)
            .await?
            .enqueue(txn, &session, &actions)
            .await
    }
}

/// The actions analysis `transcript_analysis_id` suggested from `session` that still wait for
/// review, oldest first. An unreadable proposal is logged and left out, since no retry can
/// read it.
async fn listed(
    txn: &DatabaseTransaction,
    session: &coaching_sessions::Model,
    transcript_analysis_id: Id,
) -> Result<Vec<SuggestedAction>, Error> {
    let suggestions = find_pending_by_analysis(txn, transcript_analysis_id).await?;
    let existing = duplicated_texts(txn, session, &suggestions).await?;
    // The date the app shows for a suggestion read without one, so both agree.
    let default = default_due(txn, session, Utc::now()).await?.at.naive_utc();
    Ok(suggestions
        .iter()
        .filter_map(|suggestion| {
            // The id only: the parse error may quote the proposal.
            read_proposal(suggestion)
                .inspect_err(|_| {
                    warn!(
                        "[suggested-actions] suggestion {} has an unreadable proposal; left out",
                        suggestion.id
                    )
                })
                .ok()
                .map(|proposal| SuggestedAction {
                    assignee_ids: Actions::assignees(&proposal).to_vec(),
                    body: proposal.action.action.body.unwrap_or_default(),
                    due: proposal
                        .action
                        .action
                        .due_by
                        .map_or(default, |due| due.naive_utc()),
                    duplicate_of: suggestion
                        .duplicate_of_id
                        .and_then(|id| existing.get(&id).cloned()),
                })
        })
        .collect())
}

/// What each action of `session` that `suggestions` flag as a possible repeat says, read once.
async fn duplicated_texts(
    txn: &DatabaseTransaction,
    session: &coaching_sessions::Model,
    suggestions: &[Model],
) -> Result<HashMap<Id, String>, Error> {
    if suggestions.iter().all(|s| s.duplicate_of_id.is_none()) {
        return Ok(HashMap::new());
    }
    Ok(action::find_by_coaching_session(txn, session.id)
        .await?
        .into_iter()
        .filter_map(|action| action.body.map(|body| (action.id, body)))
        .collect())
}

#[cfg(test)]
#[path = "suggested_actions_sqlite_tests.rs"]
mod sqlite_tests;
