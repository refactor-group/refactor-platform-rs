//! Rows a sweep claims under a lease.
//!
//! A claim stamps the rows it takes with its own id, and every later step on a row acts only
//! while that id is still on it, so a sweep whose lease lapsed and was retaken changes
//! nothing. Each table decides which rows are eligible, how long a lease lasts, and what
//! happens on release.

use sea_orm::sea_query::{LockBehavior, LockType, Query, SimpleExpr};
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, EntityTrait, Order, QueryFilter, QueryTrait,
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

/// Claims up to `limit` rows meeting `eligible`, first by `order`, skipping rows another
/// claim holds, and stamps them with `stamps`; returns the claimed rows.
///
/// The rows are picked under `FOR UPDATE SKIP LOCKED`, and `eligible` is checked again as
/// they are stamped, so two sweeps never claim the same row.
pub async fn claim<E: Leased>(
    db: &impl ConnectionTrait,
    eligible: Condition,
    order: &[(E::Column, Order)],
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
        .fold(E::update_many(), |update, (column, value)| {
            update.col_expr(column, value)
        })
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

/// The row `id`, still under claim `claim_id`.
pub fn held<E: Leased>(id: Id, claim_id: Id) -> Condition {
    Condition::all()
        .add(E::id_column().eq(id))
        .add(E::claim_id_column().eq(claim_id))
}
