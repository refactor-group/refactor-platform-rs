//! Organization membership: attaching, removing, and scoped lookup of users.
//!
//! A membership is a `user_roles` row. A user may hold rows in several
//! organizations, so these operations are always scoped to one organization and
//! never touch the `users` row itself.

use entity_api::error::{EntityApiErrorKind, Error as EntityApiError};
use entity_api::{organization, user, user_role, user_role_change};
use sea_orm::{ConnectionTrait, DatabaseConnection, TransactionTrait};
use serde::{Deserialize, Serialize};
use service::config::Config;
use utoipa::ToSchema;

use crate::audit_event::{self, Recorder};
use crate::coaching_relationship::{create_for_invitee, InviteeRelationship};
use crate::emails::enqueue_added_to_organization;
use crate::error::Error;
use crate::organization::ensure_not_archived;
use crate::user::Role;
use crate::{user_roles, users, Actor, Id};

/// Minimal projection of a user returned by an email lookup.
///
/// Deliberately narrow: the requester may know nothing about this user beyond
/// their email, so roles, invite status, timezone and profile links stay out.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq)]
pub struct UserLookupResult {
    pub id: Id,
    pub first_name: String,
    pub last_name: String,
    pub email: String,
}

/// What attaching grants: `role` to `user_id` in `organization_id`, and the relationship,
/// if any, to create with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Grant {
    pub organization_id: Id,
    pub user_id: Id,
    pub role: Role,
    pub relationship: Option<InviteeRelationship>,
}

/// Grants an existing user a role in an organization, optionally creating their
/// relationship with another member in the same transaction.
///
/// The relationship shares the membership's transaction, so a refused relationship
/// grants no role. The same transaction writes the email telling the user that
/// `inviter` added them, so it is owed exactly when the membership commits; none is
/// written when the user added themselves.
///
/// # Errors
///
/// `NotFound` when the organization or user does not exist, `OrganizationArchived`
/// when the organization is archived, `UserAlreadyInOrganization` when the user
/// already holds a role there, a 422 (`role_not_in_kind`) before anything is written
/// when `relationship.role` is no role of its kind, plus any error from the relationship
/// create or the email's write.
pub async fn attach_to_organization(
    db: &DatabaseConnection,
    config: &Config,
    recorder: &dyn Recorder,
    inviter: &users::Model,
    Grant {
        organization_id,
        user_id,
        role,
        relationship,
    }: Grant,
) -> Result<users::Model, Error> {
    let actor = Actor::new(inviter.id);
    let relationship = relationship.map(InviteeRelationship::seated).transpose()?;

    let txn = db.begin().await.map_err(EntityApiError::from)?;

    let organization = organization::find_by_id(&txn, organization_id).await?;
    ensure_not_archived(&organization)?;

    // Held for the rest of the transaction so a concurrent account deletion
    // cannot read this user's memberships before the new row lands and then
    // delete it along with the rest.
    user::find_by_id_for_update(&txn, user_id).await?;

    if user_role::find_by_user_and_organization(&txn, user_id, organization_id)
        .await?
        .is_some()
    {
        return Err(EntityApiError {
            source: None,
            error_kind: EntityApiErrorKind::UserAlreadyInOrganization { organization_id },
        }
        .into());
    }

    user_role::create(&txn, actor, user_id, organization_id, role).await?;
    let relationship_event =
        create_for_invitee(&txn, actor, organization_id, user_id, relationship).await?;

    let mut attached_user = user::find_by_id(&txn, user_id).await?;
    user::scope_roles_to_organization(&mut attached_user, organization_id);

    let events = std::iter::once(audit_event::member_added(
        actor,
        organization_id,
        user_id,
        role,
    ))
    .chain(relationship_event)
    .collect();
    recorder.record_all(&txn, events).await?;

    enqueue_added_to_organization(&txn, config, &attached_user, inviter, &organization, role)
        .await?;

    txn.commit().await.map_err(EntityApiError::from)?;

    Ok(attached_user)
}

/// Removes a user from one organization, leaving their account and other
/// memberships intact.
///
/// Only the membership row is deleted. The user's coaching relationships and
/// sessions in the organization are deliberately preserved; authorization
/// denies the removed user access to them.
///
/// Returns the role that was removed, so callers can log the transition.
///
/// # Errors
///
/// `NotFound` when the user holds no role in the organization,
/// `LastOrganizationAdmin` when they are its only admin.
pub async fn remove_from_organization(
    db: &DatabaseConnection,
    recorder: &dyn Recorder,
    actor: Actor,
    organization_id: Id,
    user_id: Id,
) -> Result<Role, Error> {
    let txn = db.begin().await.map_err(EntityApiError::from)?;

    // Every writer of `user_roles` takes this first, so they serialize here rather
    // than racing. Removing a member the caller read as `User` otherwise takes no
    // lock at all, and a concurrent role change would then be deleted out from under
    // its own audit row, which would record the role this transaction happened to
    // read instead of the one destroyed.
    user::find_by_id_for_update(&txn, user_id).await?;

    let Some(membership) =
        user_role::find_by_user_and_organization(&txn, user_id, organization_id).await?
    else {
        return Err(EntityApiError {
            source: None,
            error_kind: EntityApiErrorKind::RecordNotFound,
        }
        .into());
    };

    if membership.role == Role::Admin
        && user_role::count_admins_in_organization(&txn, organization_id).await? <= 1
    {
        return Err(EntityApiError {
            source: None,
            error_kind: EntityApiErrorKind::LastOrganizationAdmin { organization_id },
        }
        .into());
    }

    if user_role::delete(&txn, actor, &membership).await? {
        recorder
            .record(
                &txn,
                audit_event::member_removed(actor, organization_id, user_id),
            )
            .await?;
    }

    txn.commit().await.map_err(EntityApiError::from)?;

    Ok(membership.role)
}

/// Reads the role a user holds in one organization.
///
/// A single read, so it takes any connection rather than opening a transaction.
///
/// # Errors
///
/// `NotFound` when the user holds no role in the organization.
pub async fn find_role_in_organization(
    db: &impl ConnectionTrait,
    organization_id: Id,
    user_id: Id,
) -> Result<user_roles::Model, Error> {
    let Some(membership) =
        user_role::find_by_user_and_organization(db, user_id, organization_id).await?
    else {
        return Err(EntityApiError {
            source: None,
            error_kind: EntityApiErrorKind::RecordNotFound,
        }
        .into());
    };

    Ok(membership)
}

/// Changes the role a user holds in one organization, in place.
///
/// Atomic where a remove-then-add pair is not, and it leaves the user's coaching
/// relationships and sessions untouched.
///
/// Returns the role held beforehand alongside the updated user, so callers can log
/// the transition and can tell a real change from a no-op without a second read.
///
/// # Errors
///
/// `NotFound` when the organization or the user does not exist, or the user holds
/// no role in the organization; `OrganizationArchived` when the organization is
/// archived; `LastOrganizationAdmin` when demoting the organization's only admin;
/// `ValidationError` for `Role::SuperAdmin`.
pub async fn update_role_in_organization(
    db: &DatabaseConnection,
    recorder: &dyn Recorder,
    actor: Actor,
    organization_id: Id,
    user_id: Id,
    role: Role,
) -> Result<(Role, users::Model), Error> {
    let txn = db.begin().await.map_err(EntityApiError::from)?;

    let organization = organization::find_by_id(&txn, organization_id).await?;
    ensure_not_archived(&organization)?;

    // Taken before the membership read and before the admin count, so this path
    // locks users then user_roles like account deletion does and cannot deadlock.
    user::find_by_id_for_update(&txn, user_id).await?;

    let Some(membership) =
        user_role::find_by_user_and_organization(&txn, user_id, organization_id).await?
    else {
        return Err(EntityApiError {
            source: None,
            error_kind: EntityApiErrorKind::RecordNotFound,
        }
        .into());
    };

    // Only Admin to User can leave the organization unadministrable, and the count
    // locks every admin row, so nothing else may pay for it. Matching SuperAdmin here
    // too would answer a rejected role with a conflict about admin counts.
    if membership.role == Role::Admin
        && role == Role::User
        && user_role::count_admins_in_organization(&txn, organization_id).await? <= 1
    {
        return Err(EntityApiError {
            source: None,
            error_kind: EntityApiErrorKind::LastOrganizationAdmin { organization_id },
        }
        .into());
    }

    // Setting the role a member already holds is an idempotent no-op: no update,
    // no audit row, and the same response as a real change.
    let previous_role = membership.role;
    let changed = previous_role != role;
    if changed {
        user_role::update_role(&txn, actor, &membership, role).await?;
    }

    let mut updated_user = user::find_by_id(&txn, user_id).await?;
    user::scope_roles_to_organization(&mut updated_user, organization_id);

    if changed {
        recorder
            .record(
                &txn,
                audit_event::member_role_changed(
                    actor,
                    organization_id,
                    user_id,
                    previous_role,
                    role,
                ),
            )
            .await?;
    }

    txn.commit().await.map_err(EntityApiError::from)?;

    Ok((previous_role, updated_user))
}

/// Looks up a user by email, limited to what the requester is allowed to see.
///
/// Returns 0 or 1 results; an empty vector is the not-found signal, so a caller
/// cannot tell "no such email" from "a user you may not see".
pub async fn lookup_by_email_scoped(
    db: &DatabaseConnection,
    requester: &users::Model,
    email: &str,
) -> Result<Vec<UserLookupResult>, Error> {
    let found = user::find_by_email_ci(db, email.trim()).await?;

    let requester_is_super_admin = requester.is_super_admin();

    // Both scope checks run on every path, including unknown emails and super admin
    // requesters, so response timing cannot be used to enumerate accounts. Combining
    // them with `||` before this point would short-circuit and leak the answer.
    let shares_organization = user_role::shares_administered_organization(
        db,
        requester.id,
        found.as_ref().map_or_else(Id::nil, |user| user.id),
    )
    .await?;
    let was_member = user_role_change::was_member_of_administered_organization(
        db,
        requester.id,
        found.as_ref().map_or_else(Id::nil, |user| user.id),
    )
    .await?;

    Ok(found
        .filter(|_| requester_is_super_admin || shares_organization || was_member)
        .map(|user| UserLookupResult {
            id: user.id,
            first_name: user.first_name,
            last_name: user.last_name,
            email: user.email,
        })
        .into_iter()
        .collect())
}

/// Whether `requester` may act on `target_user_id`.
///
/// True for a global SuperAdmin, when the requester administers an organization
/// the target belongs to, or when the target has a recorded role change in one,
/// which keeps a removed member re-attachable. Unlike `lookup_by_email_scoped`
/// this may short-circuit: the target id is already known to the caller, so query
/// count reveals nothing.
pub async fn can_administer_user(
    db: &impl ConnectionTrait,
    requester: &users::Model,
    target_user_id: Id,
) -> Result<bool, Error> {
    let requester_is_super_admin = requester.is_super_admin();

    Ok(requester_is_super_admin
        || user_role::shares_administered_organization(db, requester.id, target_user_id).await?
        || user_role_change::was_member_of_administered_organization(
            db,
            requester.id,
            target_user_id,
        )
        .await?)
}

/// Counts the distinct organizations a user belongs to.
pub async fn count_organizations(db: &impl ConnectionTrait, user_id: Id) -> Result<u64, Error> {
    Ok(user_role::count_organizations_for_user(db, user_id).await?)
}

#[cfg(test)]
#[cfg(feature = "mock")]
#[path = "user_role_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "user_role_sqlite_tests.rs"]
mod sqlite_tests;
