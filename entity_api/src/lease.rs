//! Rows a sweep claims under a lease.
//!
//! A claim stamps the rows it takes with its own id, and every later step on a row acts only
//! while that id is still on it, so a sweep whose lease lapsed and was retaken changes
//! nothing. Each table decides which rows are eligible, how long a lease lasts, and what
//! happens on release.

use chrono::NaiveDateTime;
use sea_orm::prelude::DateTimeWithTimeZone;
use sea_orm::sea_query::{Expr, LockBehavior, LockType, Query, SimpleExpr};
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, EntityTrait, Order, QueryFilter, QueryTrait,
    UpdateMany,
};

use crate::error::Error;
use crate::Id;

/// A table whose rows a sweep claims under a lease.
pub trait Leased: EntityTrait {
    /// The row id column.
    fn id_column() -> Self::Column;
    /// The column holding the current claim's id.
    fn claim_id_column() -> Self::Column;
}

/// A leased table whose lease runs until a stored time.
pub trait LeasedUntil: Leased {
    /// The column holding when the current lease lapses.
    fn lease_until_column() -> Self::Column;
}

/// Claims up to `limit` rows meeting `eligible`, first by `order`, and stamps them with
/// `claim_id` and then `stamps`; returns the claimed rows.
///
/// `eligible` must exclude rows under a live claim, through its check that their lease has
/// lapsed. The rows are picked under `FOR UPDATE SKIP LOCKED`, which only keeps sweeps
/// running at the same moment apart, and `eligible` is checked again as they are stamped.
pub async fn claim<E: Leased>(
    db: &impl ConnectionTrait,
    eligible: Condition,
    order: &[(E::Column, Order)],
    claim_id: Id,
    stamps: Vec<(E::Column, SimpleExpr)>,
    limit: u64,
) -> Result<Vec<E::Model>, Error> {
    let first = Query::select()
        .column(E::id_column())
        .from(E::default().table_ref())
        .cond_where(eligible.clone())
        .order_by_columns(order.iter().cloned())
        .limit(limit)
        .lock_with_behavior(LockType::Update, LockBehavior::SkipLocked)
        .to_owned();
    let claim = stamps
        .into_iter()
        .fold(
            E::update_many().col_expr(E::claim_id_column(), Expr::value(claim_id)),
            |update, (column, value)| update.col_expr(column, value),
        )
        .filter(E::id_column().in_subquery(first))
        .filter(eligible)
        .into_query()
        .returning_all()
        .to_owned();

    E::find()
        .from_raw_sql(db.get_database_backend().build(&claim))
        .all(db)
        .await
        .map_err(Into::into)
}

/// What a failed attempt left behind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Released {
    Retrying,
    GaveUp,
    Superseded,
}

/// The row `id`, still under claim `claim_id`.
pub fn held<E: Leased>(id: Id, claim_id: Id) -> Condition {
    Condition::all()
        .add(E::id_column().eq(id))
        .add(E::claim_id_column().eq(claim_id))
}

/// Clears the claim and its lease.
pub fn unclaim<E: LeasedUntil>(update: UpdateMany<E>) -> UpdateMany<E> {
    update
        .col_expr(E::claim_id_column(), Expr::value(Option::<Id>::None))
        .col_expr(
            E::lease_until_column(),
            Expr::value(Option::<NaiveDateTime>::None),
        )
}

/// Unclaimed, or its lease has lapsed.
pub fn unleased<E: LeasedUntil>(now: NaiveDateTime) -> Condition {
    Condition::any()
        .add(E::lease_until_column().is_null())
        .add(E::lease_until_column().lte(now))
}

/// A naive UTC time as a stored timestamp with zone.
pub fn utc(at: NaiveDateTime) -> DateTimeWithTimeZone {
    at.and_utc().fixed_offset()
}
