//! Cancellation notices: one per cancel of an upcoming session or series, for the other
//! participant. Not the tombstone behind a deleted session's 410, which is
//! [`crate::cancelled_coaching_sessions`].

use entity_api::coaching_relationship::is_notified;
use entity_api::coaching_session_cancellation;
use sea_orm::ConnectionTrait;

use crate::coaching_relationships;
use crate::error::Error;

pub(crate) use entity_api::coaching_session_cancellation::Draft;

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
