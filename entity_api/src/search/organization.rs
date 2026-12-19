//! Organization searcher: name and slug prefixes over active organizations,
//! for super admins only.

use async_trait::async_trait;
use sea_orm::entity::prelude::DateTimeWithTimeZone;
use sea_orm::sea_query::{Expr, SimpleExpr};
use sea_orm::{
    ColumnTrait, DatabaseConnection, EntityTrait, FromQueryResult, QueryFilter, QuerySelect,
    QueryTrait,
};

use super::name_match::{NameQuery, EXACT, NAME_PREFIX, WHOLE_PREFIX};
use super::{page, Core, Hit, HitType, OrganizationHit, PageColumns, Request};
use crate::error::Error;
use entity::organizations::{Column, Entity};
use entity::Id;

const NAME: &str = r#""organizations"."name""#;
const SLUG: &str = r#""organizations"."slug""#;

#[derive(Debug, FromQueryResult)]
struct Row {
    id: Id,
    score: f32,
    name: String,
    slug: String,
    created_at: DateTimeWithTimeZone,
    updated_at: DateTimeWithTimeZone,
}

pub struct Searcher;

#[async_trait]
impl super::Searcher for Searcher {
    fn hit_type(&self) -> HitType {
        HitType::Organization
    }

    async fn search(&self, db: &DatabaseConnection, req: &Request<'_>) -> Result<Vec<Hit>, Error> {
        let q = NameQuery::new(req.q);
        // Fail closed, whatever the domain's type filter did.
        if q.is_empty() || !req.visibility.is_super_admin {
            return Ok(vec![]);
        }

        let select = Entity::find()
            .select_only()
            .column(Column::Id)
            .column_as(score(&q), "score")
            .column(Column::Name)
            .column(Column::Slug)
            .column(Column::CreatedAt)
            .column(Column::UpdatedAt)
            .filter(q.every_term_starts_a_word(&[NAME, SLUG], None))
            // Archiving is lifecycle, not authorization: archived ones are gone.
            .filter(Column::ArchivedAt.is_null())
            .apply_if(req.filters.organization_id, |s, org| {
                s.filter(Column::Id.eq(org))
            });
        let columns = PageColumns {
            hit_type: HitType::Organization,
            id: Column::Id,
            created_at: Column::CreatedAt,
            updated_at: Column::UpdatedAt,
        };
        let rows = page(select, req, &columns, || score(&q))
            .into_model::<Row>()
            .all(db)
            .await?;

        Ok(rows
            .into_iter()
            .map(|r| {
                Hit::Organization(OrganizationHit {
                    core: Core {
                        id: r.id,
                        score: r.score,
                        title: r.name.clone(),
                        snippet: None,
                        created_at: r.created_at,
                        updated_at: Some(r.updated_at),
                    },
                    name: r.name,
                    slug: r.slug,
                })
            })
            .collect())
    }
}

/// Exact name or slug, then one starting with the whole query, then the rest
/// (every term starts a word of either).
fn score(q: &NameQuery) -> SimpleExpr {
    Expr::case(q.equals_any(&[NAME, SLUG]), Expr::val(EXACT))
        .case(
            q.whole_prefix_of_any(&[NAME, SLUG]),
            Expr::val(WHOLE_PREFIX),
        )
        .finally(Expr::val(NAME_PREFIX))
        .into()
}
