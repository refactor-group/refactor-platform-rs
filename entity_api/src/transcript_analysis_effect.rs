//! Effects owed after a completed scan, written in the scan's transaction and run by a job.
//!
//! The job claims due rows under a lease, runs each, then completes (deletes), releases or
//! fails it. Every transition acts only while the caller still holds the claim, so a run
//! whose lease lapsed and was retaken changes nothing. Every time comes from the caller.

use chrono::{NaiveDateTime, TimeDelta};
use sea_orm::prelude::DateTimeWithTimeZone;
use sea_orm::sea_query::{Expr, ExprTrait, OnConflict};
use sea_orm::{
    ActiveValue::Set, ColumnTrait, Condition, ConnectionTrait, EntityTrait, Order, QueryFilter,
    UpdateMany,
};

use crate::error::Error;
use crate::lease::{self, Leased};
use crate::transcript_analysis_effects::{ActiveModel, Column, Entity, State};
use crate::Id;

/// The columns that order due rows; `id` breaks every tie.
const ORDER: [Column; 2] = [Column::CreatedAt, Column::Id];

/// One effect owed for one analysis.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct New {
    pub transcript_analysis_id: Id,
    /// The effect's stable name.
    pub effect: String,
}

/// A row the job holds: run it, then `complete`, `release` or `fail` it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Claimed {
    pub id: Id,
    pub transcript_analysis_id: Id,
    pub effect: String,
    /// Attempts including this one.
    pub attempts: i16,
    /// When the row was written, naive UTC.
    pub created_at: NaiveDateTime,
    pub claim_id: Id,
}

/// Writes `rows` as pending, due at `now`, skipping any effect already owed for its analysis;
/// returns how many were written.
pub async fn insert_batch(
    db: &impl ConnectionTrait,
    rows: Vec<New>,
    now: NaiveDateTime,
) -> Result<u64, Error> {
    if rows.is_empty() {
        return Ok(0);
    }
    let stamp = utc(now);
    let models = rows.into_iter().map(|row| ActiveModel {
        id: Set(Id::new_v4()),
        transcript_analysis_id: Set(row.transcript_analysis_id),
        effect: Set(row.effect),
        state: Set(State::Pending),
        attempts: Set(0),
        not_before: Set(now),
        claim_id: Set(None),
        lease_until: Set(None),
        last_error: Set(None),
        created_at: Set(stamp),
        updated_at: Set(stamp),
        finished_at: Set(None),
    });
    Entity::insert_many(models)
        .on_conflict(
            OnConflict::columns([Column::TranscriptAnalysisId, Column::Effect])
                .do_nothing()
                .to_owned(),
        )
        .exec_without_returning(db)
        .await
        .map_err(Into::into)
}

/// Claims up to `limit` due rows, oldest first, skipping rows another claim holds. Counts the
/// attempt.
pub async fn claim(
    db: &impl ConnectionTrait,
    now: NaiveDateTime,
    lease: TimeDelta,
    limit: u64,
    claim_id: Id,
) -> Result<Vec<Claimed>, Error> {
    let claimed = lease::claim::<Entity>(
        db,
        due(now),
        &ORDER.map(|column| (column, Order::Asc)),
        claim_id,
        vec![
            (Column::LeaseUntil, Expr::value(now + lease)),
            (Column::Attempts, Expr::col(Column::Attempts).add(1)),
            (Column::UpdatedAt, Expr::value(utc(now))),
        ],
        limit,
    )
    .await?;

    Ok(claimed
        .into_iter()
        .map(|row| Claimed {
            id: row.id,
            transcript_analysis_id: row.transcript_analysis_id,
            effect: row.effect,
            attempts: row.attempts,
            created_at: row.created_at.naive_utc(),
            claim_id,
        })
        .collect())
}

/// Deletes a row whose effect ran. False when the claim was lost.
pub async fn complete(db: &impl ConnectionTrait, claimed: &Claimed) -> Result<bool, Error> {
    let deleted = Entity::delete_many()
        .filter(lease::held::<Entity>(claimed.id, claimed.claim_id))
        .exec(db)
        .await?;
    Ok(deleted.rows_affected > 0)
}

/// Hands a row back for another attempt at `not_before`, giving back the attempt the claim
/// counted when `give_back_attempt`. False when the claim was lost.
pub async fn release(
    db: &impl ConnectionTrait,
    claimed: &Claimed,
    now: NaiveDateTime,
    not_before: NaiveDateTime,
    error: &str,
    give_back_attempt: bool,
) -> Result<bool, Error> {
    let released = unclaim(Entity::update_many())
        .col_expr(Column::NotBefore, Expr::value(not_before))
        .col_expr(Column::LastError, Expr::value(error))
        .col_expr(Column::UpdatedAt, Expr::value(utc(now)));
    let released = if give_back_attempt {
        released.col_expr(Column::Attempts, Expr::col(Column::Attempts).sub(1))
    } else {
        released
    };
    let released = released
        .filter(lease::held::<Entity>(claimed.id, claimed.claim_id))
        .exec(db)
        .await?;
    Ok(released.rows_affected > 0)
}

/// Records a row as failed for good. False when the claim was lost.
pub async fn fail(
    db: &impl ConnectionTrait,
    claimed: &Claimed,
    now: NaiveDateTime,
    error: &str,
) -> Result<bool, Error> {
    let failed = unclaim(Entity::update_many())
        .col_expr(Column::State, Expr::value(State::Failed))
        .col_expr(Column::LastError, Expr::value(error))
        .col_expr(Column::FinishedAt, Expr::value(utc(now)))
        .col_expr(Column::UpdatedAt, Expr::value(utc(now)))
        .filter(lease::held::<Entity>(claimed.id, claimed.claim_id))
        .exec(db)
        .await?;
    Ok(failed.rows_affected > 0)
}

/// Deletes failed rows that finished before `failed_before`; returns how many.
pub async fn purge(db: &impl ConnectionTrait, failed_before: NaiveDateTime) -> Result<u64, Error> {
    Entity::delete_many()
        .filter(Column::State.eq(State::Failed))
        .filter(Column::FinishedAt.lt(utc(failed_before)))
        .exec(db)
        .await
        .map(|deleted| deleted.rows_affected)
        .map_err(Into::into)
}

/// Clears the claim and its lease.
fn unclaim(update: UpdateMany<Entity>) -> UpdateMany<Entity> {
    update
        .col_expr(Column::ClaimId, Expr::value(Option::<Id>::None))
        .col_expr(
            Column::LeaseUntil,
            Expr::value(Option::<NaiveDateTime>::None),
        )
}

/// Pending, past its `not_before`, and unclaimed or its lease has lapsed.
fn due(now: NaiveDateTime) -> Condition {
    Condition::all()
        .add(Column::State.eq(State::Pending))
        .add(Column::NotBefore.lte(now))
        .add(
            Condition::any()
                .add(Column::LeaseUntil.is_null())
                .add(Column::LeaseUntil.lte(now)),
        )
}

impl Leased for Entity {
    fn id_column() -> Column {
        Column::Id
    }

    fn claim_id_column() -> Column {
        Column::ClaimId
    }
}

/// A naive UTC time as a stored timestamp with zone.
fn utc(at: NaiveDateTime) -> DateTimeWithTimeZone {
    at.and_utc().fixed_offset()
}
