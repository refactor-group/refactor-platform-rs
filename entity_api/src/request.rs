//! The one write that ends a pending request, shared by every request table.
//!
//! A request leaves `pending` once. Every write to a pending request goes through
//! [`update_pending`], which changes only rows still pending, so none changes a request that
//! has already ended.

use chrono::{NaiveDateTime, Utc};
use sea_orm::sea_query::{Expr, SimpleExpr};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, EntityTrait, QueryFilter,
    QuerySelect,
};

use crate::error::{check_text_length, only_updated, Error};
use crate::requests::{Pending, Request, Status};
use crate::Id;

/// A table of requests that end once, answered by a user at a time.
pub(crate) trait Table: EntityTrait<Model: Request> {
    /// The row id column.
    fn id_column() -> Self::Column;
    /// The column holding where the request stands.
    fn status_column() -> Self::Column;
    /// The column stamped on every write.
    fn updated_at_column() -> Self::Column;
    /// The column holding who answered the request.
    fn answered_by_column() -> Self::Column;
    /// The column holding when the request was answered.
    fn answered_at_column() -> Self::Column;
    /// The column holding what the answerer wrote when declining.
    fn answer_note_column() -> Self::Column;
    /// The column holding when the requester saw how the request ended.
    fn requester_seen_at_column() -> Self::Column;
    /// The column holding the start the request asks for.
    fn requested_start_column() -> Self::Column;
}

/// Marks `request` `withdrawn`.
///
/// # Errors
///
/// `RecordNotFound` when the request no longer exists or is no longer pending.
pub(crate) async fn withdraw<E: Table>(
    db: &impl ConnectionTrait,
    request: Pending<E::Model>,
) -> Result<E::Model, Error> {
    let mut changes = <E::ActiveModel as ActiveModelTrait>::default();
    changes.set(E::status_column(), Status::Withdrawn.into());
    write::<E>(db, request, changes).await
}

/// Marks `request` `declined` by `answered_by`, now, with `note`. A blank `note` is stored as
/// null.
///
/// # Errors
///
/// `TextTooLong` when `note` is over `max_note_len` characters; `RecordNotFound` when the
/// request no longer exists or is no longer pending.
pub(crate) async fn decline<E: Table>(
    db: &impl ConnectionTrait,
    request: Pending<E::Model>,
    answered_by: Id,
    note: Option<String>,
    max_note_len: usize,
) -> Result<E::Model, Error> {
    let answer_note = checked_note(note, max_note_len)?;
    let mut changes = answered::<E>(Status::Declined, Some(answered_by));
    changes.set(E::answer_note_column(), answer_note.into());
    write::<E>(db, request, changes).await
}

/// Whether a lapse is told to its requester.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lapse {
    /// Shown to the requester until they mark it seen.
    Told,
    /// Marked seen as it lapses, so the requester is never shown it.
    Silent,
}

/// The changes that lapse a request, marking it seen now when `lapse` is silent.
pub(crate) fn lapsed<E: Table>(lapse: Lapse) -> E::ActiveModel {
    let mut changes = <E::ActiveModel as ActiveModelTrait>::default();
    changes.set(E::status_column(), Status::Lapsed.into());
    changes.set(
        E::requester_seen_at_column(),
        (lapse == Lapse::Silent)
            .then(|| Utc::now().fixed_offset())
            .into(),
    );
    changes
}

/// The pending requests `which` selects, their rows locked until the caller's transaction ends.
pub(crate) async fn find_pending_for_update<E: Table>(
    db: &impl ConnectionTrait,
    which: SimpleExpr,
) -> Result<Vec<Pending<E::Model>>, Error> {
    Ok(E::find()
        .filter(which)
        .filter(E::status_column().eq(Status::Pending))
        .lock_exclusive()
        .all(db)
        .await?
        .into_iter()
        .filter_map(|request| Pending::verify(request).ok())
        .collect())
}

/// Requests whose requested start hasn't passed by `now`, naive UTC: the query form of
/// [`crate::requests::time_passed`], negated.
pub(crate) fn requested_time_ahead<E: Table>(now: NaiveDateTime) -> SimpleExpr {
    E::requested_start_column().gt(now)
}

/// Records that the requester saw how request `id` ended. Keeps the first time seen; changes
/// nothing unless the request was accepted, declined or lapsed.
pub(crate) async fn mark_seen<E: Table>(db: &impl ConnectionTrait, id: Id) -> Result<(), Error> {
    let now = Utc::now().fixed_offset();
    let mut changes = <E::ActiveModel as ActiveModelTrait>::default();
    changes.set(E::requester_seen_at_column(), Some(now).into());
    changes.set(E::updated_at_column(), now.into());
    E::update_many()
        .set(changes)
        .filter(E::id_column().eq(id))
        .filter(unseen_ending::<E>())
        .exec(db)
        .await?;
    Ok(())
}

/// Requests that ended in a way their requester is told of and has not marked seen.
pub(crate) fn unseen_ending<E: Table>() -> Condition {
    Condition::all()
        .add(E::status_column().is_in(Status::TOLD_TO_REQUESTER))
        .add(E::requester_seen_at_column().is_null())
}

/// The changes that answer a request with `status` by `answered_by`, now.
pub(crate) fn answered<E: Table>(status: Status, answered_by: Option<Id>) -> E::ActiveModel {
    let mut changes = <E::ActiveModel as ActiveModelTrait>::default();
    changes.set(E::status_column(), status.into());
    changes.set(E::answered_by_column(), answered_by.into());
    changes.set(
        E::answered_at_column(),
        Some(Utc::now().fixed_offset()).into(),
    );
    changes
}

/// Writes `changes` to `request` and returns the row.
///
/// # Errors
///
/// `RecordNotFound` when the request no longer exists or is no longer pending.
pub(crate) async fn write<E: Table>(
    db: &impl ConnectionTrait,
    request: Pending<E::Model>,
    changes: E::ActiveModel,
) -> Result<E::Model, Error> {
    end_each::<E>(db, vec![request], changes)
        .await
        .and_then(only_updated)
}

/// Writes `changes` to each of `requests` still pending, in one write, and returns the rows it
/// changed.
pub(crate) async fn end_each<E: Table>(
    db: &impl ConnectionTrait,
    requests: Vec<Pending<E::Model>>,
    changes: E::ActiveModel,
) -> Result<Vec<E::Model>, Error> {
    if requests.is_empty() {
        return Ok(Vec::new());
    }
    update_pending::<E>(
        db,
        E::id_column().is_in(requests.iter().map(|request| request.id())),
        changes,
    )
    .await
}

/// Writes `changes` to the requests `which` selects that are still pending, in one write,
/// stamping `updated_at`, and returns the rows it changed.
pub(crate) async fn update_pending<E: Table>(
    db: &impl ConnectionTrait,
    which: SimpleExpr,
    changes: E::ActiveModel,
) -> Result<Vec<E::Model>, Error> {
    Ok(E::update_many()
        .set(changes)
        .col_expr(
            E::updated_at_column(),
            Expr::value(Utc::now().fixed_offset()),
        )
        .filter(E::status_column().eq(Status::Pending))
        .filter(which)
        .exec_with_returning(db)
        .await?)
}

/// `note` as stored: null when blank, otherwise as sent.
///
/// # Errors
///
/// `TextTooLong` on `note` when it is over `max` characters.
pub(crate) fn checked_note(note: Option<String>, max: usize) -> Result<Option<String>, Error> {
    let Some(note) = note.filter(|note| !note.trim().is_empty()) else {
        return Ok(None);
    };
    check_text_length("note", &note, max)?;
    Ok(Some(note))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::EntityApiErrorKind;

    #[test]
    fn a_note_is_measured_against_the_limit_it_is_given() {
        let err = checked_note(Some("abc".into()), 2).expect_err("over the limit");

        assert!(matches!(
            err.error_kind,
            EntityApiErrorKind::TextTooLong {
                max: 2,
                actual: 3,
                ..
            }
        ));
        assert_eq!(
            checked_note(Some("ab".into()), 2).expect("at the limit"),
            Some("ab".into())
        );
    }
}
