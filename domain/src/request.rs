//! What every request for a session start shares: the locked start of an ask, and the checks
//! that end one.

use entity_api::{coaching_relationship, user};
use sea_orm::DatabaseTransaction;

use crate::busy_time::{may_view, Viewer};
use crate::coaching_relationship::participant_not_a_member;
use crate::coaching_relationship_kind::Seat;
use crate::coaching_relationships::{self, AskPermit};
use crate::error::Error;
use crate::requests::{Pending, Request};
use crate::users;

/// An ask's relationship as locked, its requester, the coach who answers it, and the
/// requester's proof that they may see the coach's busy times.
pub(crate) struct Asking {
    pub relationship: coaching_relationships::Model,
    pub requester: users::Model,
    pub coach: users::Model,
    pub coach_viewer: Viewer,
}

/// Locks `permit`'s relationship on `txn` with the pair lock a kind switch holds, so a switch
/// in flight lands first, then checks the permit again and that the coach can still answer.
///
/// Refuses: a permit that no longer holds, or a requester who may not see the coach's busy
/// times (403); a coach no longer in the organization (409 `participant_not_a_member`).
pub(crate) async fn lock_ask(
    txn: &DatabaseTransaction,
    permit: &AskPermit,
) -> Result<Asking, Error> {
    let relationship = coaching_relationship::find_locked(txn, permit.relationship()).await?;
    let requester = user::find_by_id(txn, permit.user_id()).await?;
    AskPermit::verify(relationship.clone(), &requester).ok_or_else(Error::forbidden)?;
    let coach_id = relationship.participant(Seat::CoachId);
    if !coaching_relationship::notify_member_ids(txn, &relationship)
        .await?
        .contains(&coach_id)
    {
        return Err(participant_not_a_member(&relationship, Seat::CoachId));
    }
    let coach = user::find_by_id_without_roles(txn, coach_id).await?;
    let coach_viewer = may_view(txn, requester.id, coach_id)
        .await?
        .ok_or_else(Error::forbidden)?;
    Ok(Asking {
        relationship,
        requester,
        coach,
        coach_viewer,
    })
}

/// `request` as pending, or a 409 carrying `reason` and the status it ended with.
pub(crate) fn verify_pending<R: Request>(request: R, reason: &str) -> Result<Pending<R>, Error> {
    Pending::verify(request).map_err(|status| {
        Error::conflict_because(
            reason,
            "This request has already been answered, withdrawn or overtaken.",
            serde_json::json!({ "status": status }),
        )
    })
}

/// Refuses (403) anyone but who made `request`.
pub(crate) fn ensure_requester(request: &impl Request, caller: &users::Model) -> Result<(), Error> {
    (request.requester_id() == caller.id)
        .then_some(())
        .ok_or_else(Error::forbidden)
}
