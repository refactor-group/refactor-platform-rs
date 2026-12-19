//! User searcher: name and email prefixes, scoped by the caller's admin roles
//! rather than by relationships, so members not yet in any relationship are
//! still found. An organization admin finds their organizations' members; a
//! super admin finds everyone.

use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use sea_orm::entity::prelude::DateTimeWithTimeZone;
use sea_orm::sea_query::{Condition, Expr, Query, SelectStatement, SimpleExpr};
use sea_orm::{
    ColumnTrait, DatabaseConnection, EntityTrait, FromQueryResult, QueryFilter, QuerySelect,
    QueryTrait,
};

use super::name_match::{NameQuery, EXACT, NAME_PREFIX, OTHER_PREFIX, WHOLE_PREFIX};
use super::{page, Core, Hit, HitType, PageColumns, Request, UserHit};
use crate::error::Error;
use entity::users::{Column, Entity};
use entity::{user_roles, users, Id};

const EMAIL: &str = r#""users"."email""#;
// Trimmed like `users::Model::full_name`, so a blank part leaves no stray space.
const FULL_NAME: &str = r#"TRIM(TRIM("users"."first_name") || ' ' || TRIM("users"."last_name"))"#;
const DISPLAY_NAME: &str = r#"coalesce("users"."display_name", '')"#;

#[derive(Debug, FromQueryResult)]
struct Row {
    id: Id,
    score: f32,
    email: String,
    first_name: String,
    last_name: String,
    display_name: Option<String>,
    created_at: DateTimeWithTimeZone,
    updated_at: DateTimeWithTimeZone,
}

pub struct Searcher;

#[async_trait]
impl super::Searcher for Searcher {
    fn hit_type(&self) -> HitType {
        HitType::User
    }

    async fn search(&self, db: &DatabaseConnection, req: &Request<'_>) -> Result<Vec<Hit>, Error> {
        let q = NameQuery::new(req.q);
        // `None` = super admin, everyone. A caller who administers nothing
        // finds no one: fail closed, whatever the domain's type filter did.
        let admin_scope =
            (!req.visibility.is_super_admin).then_some(req.visibility.admin_org_ids.as_slice());
        let searched = searched_organizations(admin_scope, req.filters.organization_id);
        if q.is_empty() || searched.as_ref().is_some_and(Vec::is_empty) {
            return Ok(vec![]);
        }

        let select = Entity::find()
            .select_only()
            .column(Column::Id)
            .column_as(score(&q), "score")
            .column(Column::Email)
            .column(Column::FirstName)
            .column(Column::LastName)
            .column(Column::DisplayName)
            .column(Column::CreatedAt)
            .column(Column::UpdatedAt)
            .filter(matches(&q))
            .apply_if(searched, |s, orgs| {
                s.filter(Column::Id.in_subquery(members_of(orgs)))
            });
        let columns = PageColumns {
            hit_type: HitType::User,
            id: Column::Id,
            created_at: Column::CreatedAt,
            updated_at: Column::UpdatedAt,
        };
        let rows = page(select, req, &columns, || score(&q))
            .into_model::<Row>()
            .all(db)
            .await?;

        let user_ids: Vec<Id> = rows.iter().map(|r| r.id).collect();
        let mut organizations = organization_ids(db, &user_ids, admin_scope).await?;

        Ok(rows
            .into_iter()
            .map(|r| {
                Hit::User(UserHit {
                    core: Core {
                        id: r.id,
                        score: r.score,
                        title: title(&r),
                        snippet: None,
                        created_at: r.created_at,
                        updated_at: Some(r.updated_at),
                    },
                    organization_ids: organizations.remove(&r.id).unwrap_or_default(),
                    email: r.email,
                    first_name: r.first_name,
                    last_name: r.last_name,
                    display_name: r.display_name,
                })
            })
            .collect())
    }
}

/// Every term starts a word of a name or of the email before its `@`, or the
/// email starts with the whole query: an address typed past its `@` is found,
/// a domain alone is not.
fn matches(q: &NameQuery) -> Condition {
    Condition::any()
        .add(q.every_term_starts_a_word(&[FULL_NAME, DISPLAY_NAME], Some(EMAIL)))
        .add(q.whole_prefix_of_any(&[EMAIL]))
}

/// Exact name or email, then a name starting with the whole query, then every
/// term starting a word of a name, then the rest (a term matched only the email).
fn score(q: &NameQuery) -> SimpleExpr {
    Expr::case(
        q.equals_any(&[EMAIL, FULL_NAME, DISPLAY_NAME]),
        Expr::val(EXACT),
    )
    .case(
        q.whole_prefix_of_any(&[FULL_NAME, DISPLAY_NAME]),
        Expr::val(WHOLE_PREFIX),
    )
    .case(
        q.every_term_starts_a_word(&[FULL_NAME, DISPLAY_NAME], None),
        Expr::val(NAME_PREFIX),
    )
    .finally(Expr::val(OTHER_PREFIX))
    .into()
}

/// The organizations whose members may be returned, `None` for everyone. The
/// filter narrows the admin scope, so it never reveals memberships elsewhere.
fn searched_organizations(admin_scope: Option<&[Id]>, filter: Option<Id>) -> Option<Vec<Id>> {
    match admin_scope {
        None => filter.map(|org| vec![org]),
        Some(administered) => Some(
            administered
                .iter()
                .copied()
                .filter(|org| filter.is_none_or(|wanted| wanted == *org))
                .collect(),
        ),
    }
}

/// The users holding any role in one of `organization_ids`.
fn members_of(organization_ids: impl IntoIterator<Item = Id>) -> SelectStatement {
    Query::select()
        .column(user_roles::Column::UserId)
        .from(user_roles::Entity)
        .and_where(user_roles::Column::OrganizationId.is_in(organization_ids))
        .to_owned()
}

/// Each user's organizations, narrowed to `admin_scope` when there is one, so
/// a hit never reveals a membership the caller does not administer. Sorted,
/// one query for the whole page.
async fn organization_ids(
    db: &DatabaseConnection,
    user_ids: &[Id],
    admin_scope: Option<&[Id]>,
) -> Result<BTreeMap<Id, Vec<Id>>, Error> {
    if user_ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let memberships: Vec<(Id, Id)> = user_roles::Entity::find()
        .select_only()
        .column(user_roles::Column::UserId)
        .column(user_roles::Column::OrganizationId)
        .filter(user_roles::Column::UserId.is_in(user_ids.iter().copied()))
        .filter(user_roles::Column::OrganizationId.is_not_null())
        .apply_if(admin_scope, |s, orgs| {
            s.filter(user_roles::Column::OrganizationId.is_in(orgs.iter().copied()))
        })
        .into_tuple()
        .all(db)
        .await?;
    Ok(memberships
        .into_iter()
        .fold(
            BTreeMap::<Id, BTreeSet<Id>>::new(),
            |mut by_user, (user, org)| {
                by_user.entry(user).or_default().insert(org);
                by_user
            },
        )
        .into_iter()
        .map(|(user, orgs)| (user, orgs.into_iter().collect()))
        .collect())
}

/// Named as [`users::preferred_name`] names the user everywhere else: never empty.
fn title(r: &Row) -> String {
    users::preferred_name(
        r.display_name.as_deref(),
        &r.first_name,
        &r.last_name,
        &r.email,
    )
    .into_owned()
}
