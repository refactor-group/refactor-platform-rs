use crate::error::WebErrorKind;
use crate::extractors::organization_admin_access::OrganizationAdminAccess;
use crate::extractors::organization_member_access::OrganizationMemberAccess;
use crate::extractors::organization_user_access::OrganizationUserAccess;
use crate::extractors::{
    authenticated_user::AuthenticatedUser, compare_api_version::CompareApiVersion,
};
use crate::params::user::CreateMemberParams;
use crate::{controller::ApiResponse, AppState, Error};
use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};
use domain::audit_event::DatabaseRecorder;
use domain::user as UserApi;
use domain::users::Role;
use domain::Actor;
use service::config::ApiVersion;

use log::*;

/// INDEX all Users
#[utoipa::path(
    get,
    path = "/organizations/{organization_id}/users",
    params(
        ApiVersion,
        ("organization_id" = Uuid, Path, description = "The ID of the organization to retrieve users for")
    ),
    responses(
        (status = 200, description = "Successfully retrieved all Users", body = [domain::users::Model]),
        (status = 401, description = "Unauthorized"),
        (status = 405, description = "Method not allowed"),
        (status = 500, description = "Internal Server Error"),
        (status = 503, description = "Service temporarily unavailable")
    ),
    security(
        ("cookie_auth" = [])
    )
)]
pub async fn index(
    CompareApiVersion(_v): CompareApiVersion,
    AuthenticatedUser(_user): AuthenticatedUser,
    State(app_state): State<AppState>,
    OrganizationMemberAccess(organization_id): OrganizationMemberAccess,
) -> Result<impl IntoResponse, Error> {
    let users =
        UserApi::find_by_organization_with_invite_status(app_state.db_conn_ref(), organization_id)
            .await?;

    Ok(Json(ApiResponse::new(StatusCode::OK.into(), users)))
}

/// CREATE a User for an organization
///
/// Creates a new user associated with the specified organization, optionally
/// creating their relationship with an existing member in the same transaction:
/// for `coaching`, `relationship.with_user_id` coaches the new user, or is coached by
/// them when `relationship.role` is `coach`; for `colleague`, the two are colleagues.
#[utoipa::path(
    post,
    path = "/organizations/{organization_id}/users",
    params(
        ApiVersion,
        ("organization_id" = Uuid, Path, description = "The ID of the organization"),
    ),
    request_body = CreateMemberParams,
    responses(
        (status = 201, description = "User created successfully", body = domain::users::Model),
        (status = 400, description = "`timezone` names no IANA zone: JSON `{status_code, error: \"invalid_timezone\", message}`; nothing is created and no email sent"),
        (status = 401, description = "Unauthorized"),
        (status = 405, description = "Method not allowed"),
        (status = 409, description = "The relationship is refused, and nothing is created and no email sent: the organization is archived, the person named in `relationship` is not a member of it, or the two people already have a relationship of the other kind in the organization (`details.reason` `pair_already_related`, `details.relationship_id` the existing relationship)"),
        (status = 422, description = "Nothing is created and no email sent: the body carries `coach_id`, which `relationship` replaced, or an invalid `relationship`, such as a `relationship.role` its kind has no seat for (`details.reason` `role_not_in_kind`), or a `password` outside the policy: empty or whitespace only, under 12 or over 128 characters (JSON `{status_code, error: \"validation_error\", message}`)"),
        (status = 500, description = "Internal Server Error"),
        (status = 503, description = "Service temporarily unavailable")
    ),
    security(
        ("cookie_auth" = [])
    )
)]
pub(crate) async fn create(
    CompareApiVersion(_v): CompareApiVersion,
    State(app_state): State<AppState>,
    OrganizationAdminAccess {
        organization,
        authenticated_user,
    }: OrganizationAdminAccess,
    Json(params): Json<CreateMemberParams>,
) -> Result<impl IntoResponse, Error> {
    let (user, relationship) = params.into_parts()?;
    let user = UserApi::create_in_organization(
        app_state.db_conn_ref(),
        &app_state.config,
        &DatabaseRecorder,
        &authenticated_user,
        &organization,
        user,
        relationship.map(Into::into),
    )
    .await?;
    // Id only. The Debug form of the model carries the hashed password.
    info!("User created: {}", user.id);
    info!(
        "role_change actor={} target={} org={} previous=none new={}",
        authenticated_user.id,
        user.id,
        organization.id,
        Role::User
    );

    Ok(Json(ApiResponse::new(StatusCode::CREATED.into(), user)))
}

/// Resend an invite email to a user who has not yet completed account setup.
///
/// Generates a new magic link token (invalidating any previous one) and
/// sends the welcome email again, replacing an earlier one not yet sent.
#[utoipa::path(
    post,
    path = "/organizations/{organization_id}/users/{user_id}/resend-invite",
    params(
        ApiVersion,
        ("organization_id" = Uuid, Path, description = "The ID of the organization"),
        ("user_id" = Uuid, Path, description = "The ID of the user to resend the invite to"),
    ),
    responses(
        (status = 200, description = "Invite resent successfully", body = domain::users::Model),
        (status = 401, description = "Unauthorized"),
        (status = 422, description = "User has already completed setup"),
        (status = 500, description = "Email is not configured on this server, or another server error"),
        (status = 503, description = "Service temporarily unavailable"),
    ),
    security(
        ("cookie_auth" = [])
    )
)]
pub(crate) async fn resend_invite(
    CompareApiVersion(_v): CompareApiVersion,
    State(app_state): State<AppState>,
    OrganizationAdminAccess {
        organization,
        authenticated_user,
    }: OrganizationAdminAccess,
    OrganizationUserAccess(user): OrganizationUserAccess,
) -> Result<impl IntoResponse, Error> {
    if user.password.is_some() {
        return Err(Error::validation("User has already completed setup"));
    }

    UserApi::resend_invite(
        app_state.db_conn_ref(),
        &app_state.config,
        &user,
        &authenticated_user,
        &organization,
    )
    .await?;

    Ok(Json(ApiResponse::new(StatusCode::OK.into(), user)))
}

/// DELETE a User for an organization
#[utoipa::path(
    delete,
    path = "/organizations/{organization_id}/users/{user_id}",
    params(
        ApiVersion,
        ("organization_id" = Uuid, Path, description = "The ID of the organization"),
        ("user_id" = Uuid, Path, description = "The ID of the user to delete")
    ),
    responses(
        (status = 200, description = "User deleted successfully"),
        (status = 401, description = "Unauthorized"),
        (status = 405, description = "Method not allowed"),
        (status = 409, description = "The user has coaching history (`details.reason` is `user_has_coaching_history`, with `user_id` and, when known, `relationship_count`), belongs to another organization, or is its last admin"),
        (status = 500, description = "Internal Server Error"),
        (status = 503, description = "Service temporarily unavailable")
    ),
    security(
        ("cookie_auth" = [])
    )
)]
pub async fn delete(
    CompareApiVersion(_v): CompareApiVersion,
    State(app_state): State<AppState>,
    OrganizationAdminAccess {
        authenticated_user, ..
    }: OrganizationAdminAccess,
    OrganizationUserAccess(user): OrganizationUserAccess,
) -> Result<impl IntoResponse, Error> {
    if user.id == authenticated_user.id {
        return Err(Error::Web(WebErrorKind::Forbidden));
    }

    info!("Deleting user: {:?}", user.id);
    let destroyed_roles = UserApi::delete(
        app_state.db_conn_ref(),
        &DatabaseRecorder,
        Actor::new(authenticated_user.id),
        user.id,
    )
    .await?;

    // Account deletion drops every role the user held, a global SuperAdmin grant
    // included, so each is reported on the same channel as a scoped role change.
    for destroyed in &destroyed_roles {
        let scope = destroyed
            .organization_id
            .map_or_else(|| "global".to_string(), |id| id.to_string());
        info!(
            "role_change actor={} target={} org={scope} previous={} new=none reason=account_deleted",
            authenticated_user.id, user.id, destroyed.role
        );
    }

    Ok(Json(ApiResponse::<()>::no_content(
        StatusCode::NO_CONTENT.into(),
    )))
}

#[cfg(test)]
#[path = "user_controller_sqlite_tests.rs"]
mod sqlite_tests;
