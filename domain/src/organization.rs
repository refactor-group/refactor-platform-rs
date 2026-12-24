pub use entity_api::organization::{
    archive, create, delete_by_id, find_all, find_by, find_by_id, find_by_user, unarchive, update,
    StatusFilter,
};

use sea_orm::ConnectionTrait;

use crate::error::{DomainErrorKind, EntityErrorKind, Error, InternalErrorKind};
use crate::organizations;
use crate::Id;

/// Loads organization `id`, refusing it with `OrganizationArchived` (409 at the edge) when archived.
pub(crate) async fn ensure_active(
    db: &impl ConnectionTrait,
    id: Id,
) -> Result<organizations::Model, Error> {
    let organization = find_by_id(db, id).await?;
    match organization.archived_at {
        None => Ok(organization),
        Some(_) => Err(Error {
            source: None,
            error_kind: DomainErrorKind::Internal(InternalErrorKind::Entity(
                EntityErrorKind::OrganizationArchived,
            )),
        }),
    }
}
