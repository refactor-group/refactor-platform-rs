//! Each user's marker of the action version they last reviewed.
//!
//! A marker holds an action's `updated_at`, never a clock reading, so it compares exactly with
//! the version it names: an action is reviewed by a user while their marker is at or after the
//! action's `updated_at`. A marker only moves forward.

use std::collections::HashMap;
use std::hash::Hash;

use chrono::Utc;
use sea_orm::{
    entity::prelude::*, sea_query::OnConflict, ConnectionTrait, QuerySelect, Set, TransactionError,
    TransactionTrait,
};
use serde::Serialize;
use utoipa::ToSchema;

use super::action::{ActionForViewer, ActionWithAssignees};
use super::error::{EntityApiErrorKind, Error};
use entity::{action_reviews, actions, Id};

/// The caller's marker on one action, before and after marking it reviewed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct MarkReviewed {
    /// The marker before this call; null when the caller had never reviewed the action.
    pub previous_last_reviewed_at: Option<DateTimeWithTimeZone>,
    /// The marker now: the `updated_at` of the newest version the caller has reviewed.
    pub last_reviewed_at: DateTimeWithTimeZone,
}

/// Marks action `action_id` reviewed by `user_id` up to the version they were shown.
///
/// `seen` is that version's `updated_at` (see [`version_shown`]); without it the marker becomes
/// the current `updated_at`. The action's row is locked first, so a write to the action cannot
/// land between reading its `updated_at` and moving the marker.
pub async fn mark_reviewed<C: ConnectionTrait + TransactionTrait>(
    db: &C,
    action_id: Id,
    user_id: Id,
    seen: Option<DateTimeWithTimeZone>,
) -> Result<MarkReviewed, Error> {
    db.transaction::<_, MarkReviewed, Error>(|txn| {
        Box::pin(async move {
            let action = actions::Entity::find_by_id(action_id)
                .lock_exclusive()
                .one(txn)
                .await?
                .ok_or(Error {
                    source: None,
                    error_kind: EntityApiErrorKind::RecordNotFound,
                })?;
            let reviewed = seen.map_or(action.updated_at, |seen| {
                version_shown(seen, action.updated_at)
            });
            advance(txn, user_id, action_id, reviewed).await
        })
    })
    .await
    .map_err(|e| match e {
        TransactionError::Connection(db_err) => db_err.into(),
        TransactionError::Transaction(err) => err,
    })
}

/// The version a reviewer was shown, given the `updated_at` they sent and the action's current one.
///
/// A later version stays unreviewed, so it is the earlier of the two. A `seen` cut to
/// milliseconds, in the same millisecond as `current`, names the current version: stored values
/// carry microseconds, and a client that keeps only milliseconds would otherwise never mark the
/// action reviewed.
fn version_shown(
    seen: DateTimeWithTimeZone,
    current: DateTimeWithTimeZone,
) -> DateTimeWithTimeZone {
    let cut_to_millis = seen.timestamp_subsec_micros().is_multiple_of(1000);
    match cut_to_millis && seen.timestamp_millis() == current.timestamp_millis() {
        true => current,
        false => seen.min(current),
    }
}

/// Marks `action` reviewed by `user_id`, who just wrote it, and returns their marker.
///
/// Call it in the transaction of the write, with the model that write returned, so the marker
/// is exactly the stored `updated_at`.
pub async fn mark_written(
    db: &impl ConnectionTrait,
    user_id: Id,
    action: &actions::Model,
) -> Result<DateTimeWithTimeZone, Error> {
    Ok(advance(db, user_id, action.id, action.updated_at)
        .await?
        .last_reviewed_at)
}

/// Moves `user_id`'s marker on `action_id` up to `reviewed`, never back.
async fn advance(
    db: &impl ConnectionTrait,
    user_id: Id,
    action_id: Id,
    reviewed: DateTimeWithTimeZone,
) -> Result<MarkReviewed, Error> {
    let previous = action_reviews::Entity::find_by_id((user_id, action_id))
        .one(db)
        .await?
        .map(|review| review.last_reviewed_at);
    let last_reviewed_at = previous.map_or(reviewed, |previous| previous.max(reviewed));
    let now: DateTimeWithTimeZone = Utc::now().into();

    action_reviews::Entity::insert(action_reviews::ActiveModel {
        user_id: Set(user_id),
        action_id: Set(action_id),
        last_reviewed_at: Set(last_reviewed_at),
        created_at: Set(now),
        updated_at: Set(now),
    })
    .on_conflict(
        OnConflict::columns([
            action_reviews::Column::UserId,
            action_reviews::Column::ActionId,
        ])
        .update_columns([
            action_reviews::Column::LastReviewedAt,
            action_reviews::Column::UpdatedAt,
        ])
        .to_owned(),
    )
    .exec_without_returning(db)
    .await?;

    Ok(MarkReviewed {
        previous_last_reviewed_at: previous,
        last_reviewed_at,
    })
}

/// `viewer_id`'s markers on `action_ids`, by action id. Actions they never reviewed are absent.
async fn markers(
    db: &impl ConnectionTrait,
    viewer_id: Id,
    action_ids: Vec<Id>,
) -> Result<HashMap<Id, DateTimeWithTimeZone>, Error> {
    if action_ids.is_empty() {
        return Ok(HashMap::new());
    }

    Ok(action_reviews::Entity::find()
        .filter(action_reviews::Column::UserId.eq(viewer_id))
        .filter(action_reviews::Column::ActionId.is_in(action_ids))
        .all(db)
        .await?
        .into_iter()
        .map(|review| (review.action_id, review.last_reviewed_at))
        .collect())
}

/// `action` with `markers`' entry for it.
fn with_marker(
    action: ActionWithAssignees,
    markers: &HashMap<Id, DateTimeWithTimeZone>,
) -> ActionForViewer {
    ActionForViewer {
        viewer_last_reviewed_at: markers.get(&action.action.id).copied(),
        action,
    }
}

/// Pairs each action with `markers`' entry for it.
fn paired(
    actions: Vec<ActionWithAssignees>,
    markers: &HashMap<Id, DateTimeWithTimeZone>,
) -> Vec<ActionForViewer> {
    actions
        .into_iter()
        .map(|action| with_marker(action, markers))
        .collect()
}

/// `actions` as `viewer_id` reads them, each with `viewer_id`'s marker, in one query.
pub async fn for_viewer(
    db: &impl ConnectionTrait,
    viewer_id: Id,
    actions: Vec<ActionWithAssignees>,
) -> Result<Vec<ActionForViewer>, Error> {
    let ids = actions.iter().map(|action| action.action.id).collect();
    let markers = markers(db, viewer_id, ids).await?;
    Ok(paired(actions, &markers))
}

/// One action as `viewer_id` reads it, with `viewer_id`'s marker.
pub async fn one_for_viewer(
    db: &impl ConnectionTrait,
    viewer_id: Id,
    action: ActionWithAssignees,
) -> Result<ActionForViewer, Error> {
    let markers = markers(db, viewer_id, vec![action.action.id]).await?;
    Ok(with_marker(action, &markers))
}

/// [`for_viewer`] over actions grouped by key, in one query for every group.
pub async fn for_viewer_grouped<K: Eq + Hash>(
    db: &impl ConnectionTrait,
    viewer_id: Id,
    groups: HashMap<K, Vec<ActionWithAssignees>>,
) -> Result<HashMap<K, Vec<ActionForViewer>>, Error> {
    let ids = groups
        .values()
        .flatten()
        .map(|action| action.action.id)
        .collect();
    let markers = markers(db, viewer_id, ids).await?;
    Ok(groups
        .into_iter()
        .map(|(key, actions)| (key, paired(actions, &markers)))
        .collect())
}

#[cfg(test)]
#[cfg(feature = "mock")]
#[path = "action_review_tests.rs"]
mod tests;
