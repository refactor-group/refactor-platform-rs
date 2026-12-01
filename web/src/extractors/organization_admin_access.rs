use axum::{
    async_trait,
    extract::{FromRef, FromRequestParts},
    http::{request::Parts, StatusCode},
};
use domain::error::{DomainErrorKind, EntityErrorKind, Error as DomainError, InternalErrorKind};
use domain::{organization as OrganizationApi, organizations, users};

use crate::{
    extractors::{
        authenticated_user::AuthenticatedUser, lookup_rejection, parse_path_id_from_parts,
        RejectionType,
    },
    AppState,
};

/// Authorizes an administrator of the organization named by `:organization_id`.
///
/// Passes for a global SuperAdmin (`SuperAdmin` with no organization), or for a
/// user holding `Admin` in that specific organization. Carries the organization
/// and the authenticated user so handlers need not resolve either again.
pub(crate) struct OrganizationAdminAccess {
    pub organization: organizations::Model,
    pub authenticated_user: users::Model,
}

#[async_trait]
impl<S> FromRequestParts<S> for OrganizationAdminAccess
where
    AppState: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = RejectionType;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let state = AppState::from_ref(state);
        let organization_id = parse_path_id_from_parts(parts, "organization_id").await?;

        let AuthenticatedUser(authenticated_user) =
            AuthenticatedUser::from_request_parts(parts, &state).await?;

        // Evaluated in memory against the roles `AuthenticatedUser` already hydrated,
        // so this extractor costs no extra connection.
        let is_organization_admin = authenticated_user.is_super_admin()
            || authenticated_user.roles.iter().any(|role| {
                role.role == users::Role::Admin && role.organization_id == Some(organization_id)
            });

        // Precedes the lookup so a non-admin cannot probe which organizations exist.
        if !is_organization_admin {
            return Err((
                StatusCode::FORBIDDEN,
                "You are not an administrator of the organization".to_string(),
            )
                .into());
        }

        let organization = OrganizationApi::find_by_id(state.db_conn_ref(), organization_id)
            .await
            .map_err(|err| {
                let domain_err: DomainError = err.into();
                match domain_err.error_kind {
                    DomainErrorKind::Internal(InternalErrorKind::Entity(
                        EntityErrorKind::NotFound,
                    )) => (
                        StatusCode::NOT_FOUND,
                        format!("Organization {organization_id} not found"),
                    )
                        .into(),
                    _ => lookup_rejection(domain_err),
                }
            })?;

        Ok(OrganizationAdminAccess {
            organization,
            authenticated_user,
        })
    }
}

#[cfg(test)]
#[cfg(feature = "mock")]
mod tests {
    use std::sync::Arc;

    use axum::{routing::get, Router};
    use sea_orm::{ConnAcquireErr, DbErr};

    use super::*;
    use crate::extractors::relationship_access_test_support::{self as support, Caller};

    async fn administer(_access: OrganizationAdminAccess) -> &'static str {
        "administered"
    }

    #[tokio::test]
    async fn an_exhausted_connection_pool_is_service_unavailable() {
        let w = support::fixture();
        let db = Arc::new(
            w.signed_in(Caller::SuperAdmin)
                .append_query_errors([DbErr::ConnectionAcquire(ConnAcquireErr::Timeout)])
                .into_connection(),
        );
        let routes = Router::new().route("/organizations/:organization_id", get(administer));
        let uri = format!("/organizations/{}", w.organization_id);

        let response = support::send(routes, &db, &w.super_admin.email, "GET", &uri, None).await;

        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
}
