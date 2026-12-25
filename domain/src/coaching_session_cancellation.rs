//! Cancellation notices: one per cancel of an upcoming session or series, for the other
//! participant, shown until they mark it seen. Not the tombstone behind a deleted session's
//! 410, which is [`crate::cancelled_coaching_sessions`].

use chrono::Utc;
use entity_api::coaching_relationship::is_notified;
use entity_api::coaching_session_cancellation;
use sea_orm::ConnectionTrait;

use crate::coaching_relationships;
use crate::error::Error;
use crate::organization::ensure_active;
use crate::search::visibility_for;
use crate::{users, Id};

pub(crate) use entity_api::coaching_session_cancellation::Draft;
pub use entity_api::coaching_session_cancellation::{find_by_id, Cancellation, Model};

/// Records `draft` in `relationship` when the participant it is for is still a member of the
/// relationship's organization. Read on `txn`, so a removal that lands first is seen.
pub(crate) async fn record(
    txn: &impl ConnectionTrait,
    relationship: &coaching_relationships::Model,
    draft: Draft,
) -> Result<(), Error> {
    let Some(addressee) = draft.addressee(relationship) else {
        return Ok(());
    };
    if is_notified(txn, relationship, addressee).await? {
        coaching_session_cancellation::record(txn, draft).await?;
    }
    Ok(())
}

/// The notices `caller` is shown now, in `organization_id` when given, oldest first: those
/// cancelled by the other participant, not yet seen, whose session is still ahead, in
/// organizations not archived. Leaves out organizations the caller has left, unless a
/// SuperAdmin.
pub async fn find_shown_to_caller(
    db: &impl ConnectionTrait,
    caller: &users::Model,
    organization_id: Option<Id>,
) -> Result<Vec<Cancellation>, Error> {
    Ok(coaching_session_cancellation::find_shown_to(
        db,
        &visibility_for(caller),
        organization_id,
        Utc::now().naive_utc(),
    )
    .await?)
}

/// Records that `caller` saw `cancellation` in `relationship`, keeping the first time. A notice
/// whose session has passed is already hidden, so marking it changes nothing anyone sees.
/// Nobody else's page changes, so nobody is told.
///
/// Refuses: a caller the notice is not for, the canceller included (403); an archived
/// organization (409 `organization_archived`).
pub async fn mark_seen(
    db: &impl ConnectionTrait,
    caller: &users::Model,
    cancellation: &Model,
    relationship: &coaching_relationships::Model,
) -> Result<(), Error> {
    ensure_addressee(cancellation, caller, relationship)?;
    ensure_active(db, relationship.organization_id).await?;
    Ok(coaching_session_cancellation::mark_seen(db, cancellation.id, caller.id).await?)
}

/// Refuses (403) unless `cancellation` in `relationship` is for `caller`.
fn ensure_addressee(
    cancellation: &Model,
    caller: &users::Model,
    relationship: &coaching_relationships::Model,
) -> Result<(), Error> {
    Error::forbidden_unless(cancellation.is_for(caller.id, relationship))
}

#[cfg(test)]
#[path = "coaching_session_cancellation_sqlite_tests.rs"]
mod sqlite_tests;

#[cfg(test)]
#[cfg(feature = "mock")]
mod tests {
    use sea_orm::{DatabaseBackend, MockDatabase};

    use super::*;
    use crate::test_utils::mock::{coaching_relationship, exec_ok, organization, statements};
    use crate::test_utils::proof::member;

    /// Marking seen reads the organization and runs one UPDATE, with no transaction to open.
    #[tokio::test]
    async fn mark_seen_is_one_update_outside_a_transaction() {
        let relationship = coaching_relationship();
        let now = Utc::now();
        let notice = Model {
            id: Id::new_v4(),
            coaching_relationship_id: relationship.id,
            cancelled_by_user_id: relationship.coach_id,
            coaching_session_id: Some(Id::new_v4()),
            coaching_session_series_id: None,
            session_start: now.naive_utc(),
            cancelled_at: now.into(),
            seen_at: None,
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[organization(relationship.organization_id)]])
            .append_exec_results([exec_ok()])
            .into_connection();

        mark_seen(
            &db,
            &member(&relationship, relationship.coachee_id),
            &notice,
            &relationship,
        )
        .await
        .expect("the notice is marked seen");

        let sql = statements(db);
        assert!(
            matches!(
                sql.as_slice(),
                [read, write] if read.starts_with("SELECT")
                    && write.starts_with(r#"UPDATE "refactor_platform"."coaching_session_cancellations""#)
            ),
            "{sql:?}"
        );
    }
}
