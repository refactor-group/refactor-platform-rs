//! Search orchestration: visibility derivation, one-per-request relationship
//! resolution, bounded searcher fan-out, merge/rank/paginate, and post-merge
//! hydration (display titles and snippets for exactly the returned page).

use std::collections::HashMap;
use std::time::Instant;

use futures::stream::{self, StreamExt};
use futures::try_join;
use log::debug;
use sea_orm::DatabaseConnection;
use serde::Serialize;
use utoipa::ToSchema;

use crate::coaching_relationships::Visibility;
use crate::error::Error;
use crate::users::{self, Role};
use crate::Id;
use entity_api::search::{
    apply_snippets, resolve_participant_relationship_ids, resolve_session_titles, resolve_snippets,
    resolve_visible_relationship_ids, searchers, Request,
};

pub use entity_api::search::{
    ActionHit, AgreementHit, Core, Cursor, CursorDecodeError, Filters, GoalFilter, GoalHit, Hit,
    HitType, OrganizationHit, SessionHit, TimeRange, TopicHit, TranscriptHit,
    TranscriptSuggestionHit, UserHit,
};

/// How many searchers run concurrently. Each holds a pool connection while in
/// flight, and search-as-you-type multiplies requests — the bound caps
/// per-request connection draw (see the fan-out decision in the plan).
const SEARCHER_CONCURRENCY: usize = 3;

/// A validated, compiled search request, produced by the web layer from
/// `IndexParams`. Every 400-class decision has already happened.
#[derive(Debug, Clone)]
pub struct Spec {
    /// Length-clamped but untrimmed query text — the final-token prefix rule
    /// inspects the raw tail.
    pub q_raw: String,
    /// The trimmed query echoed back in [`Results::query`].
    pub query: String,
    /// The resolved types to search. The web layer always materializes this
    /// (omitted param = every active type), so an empty list genuinely means
    /// "nothing to search" — e.g. every requested type was silently dropped —
    /// and yields an empty page, not an unfiltered search. Types the caller's
    /// roles don't allow are dropped here in the domain, also silently, as are
    /// people and organizations when a relationship-content filter is set.
    pub types: Vec<HitType>,
    /// The `coaching_relationship_id` filter param; folded into the resolved
    /// relationship id set (intersect-only).
    pub coaching_relationship_id: Option<Id>,
    /// `participant_relationship_ids` must be `None`; this function compiles it.
    pub filters: Filters,
    /// Post-clamp page size (1..=100).
    pub limit: u16,
    pub cursor: Option<Cursor>,
}

/// The `data` payload of `GET /search`.
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = domain::search::Results)]
pub struct Results {
    /// Trimmed, post-clamp — what was actually searched.
    pub query: String,
    /// Post-clamp page size.
    pub limit: u16,
    /// Ordered by `(score DESC, type ASC, id ASC)`.
    pub hits: Vec<Hit>,
    pub next_cursor: Option<String>,
}

/// Derive the caller's relationship visibility from their preloaded roles.
/// Zero queries — roles arrive on `AuthenticatedUser`.
pub fn visibility_for(user: &users::Model) -> Visibility {
    Visibility {
        user_id: user.id,
        is_super_admin: user.is_super_admin(),
        admin_org_ids: user
            .roles
            .iter()
            .filter(|r| r.role == Role::Admin)
            .filter_map(|r| r.organization_id)
            .collect(),
        member_org_ids: user
            .roles
            .iter()
            .filter_map(|r| r.organization_id)
            .collect(),
    }
}

/// Run a keyword search for the caller: resolve visibility once, fan out to the
/// selected searchers under bounded concurrency, merge by rank, paginate, and
/// hydrate the returned page.
pub async fn search(
    db: &DatabaseConnection,
    visibility: &Visibility,
    spec: Spec,
) -> Result<Results, Error> {
    let started = Instant::now();
    let visible = resolve_visible_relationship_ids(
        db,
        visibility,
        spec.filters.organization_id,
        spec.coaching_relationship_id,
    )
    .await?;

    // Drop what the caller's roles don't allow, and, when no relationship is
    // visible, every relationship-anchored type: those searchers would find
    // nothing, but an admin with no relationships still finds people. A search
    // scoped to relationship content (one relationship, session, goal, status
    // or creator) drops people and organizations, which no such filter can
    // narrow and which would otherwise list above most content in scope.
    let nothing_visible = matches!(visible.as_deref(), Some([]));
    let content_only =
        spec.coaching_relationship_id.is_some() || spec.filters.scopes_relationship_content();
    let types: Vec<HitType> = spec
        .types
        .into_iter()
        .filter(|t| t.is_searchable_by(visibility))
        .filter(|t| !(nothing_visible && t.is_relationship_anchored()))
        .filter(|t| !(content_only && !t.is_relationship_anchored()))
        .collect();

    // Nothing left to search: an honestly empty page, no searcher round trips.
    if types.is_empty() {
        return Ok(Results {
            query: spec.query,
            limit: spec.limit,
            hits: vec![],
            next_cursor: None,
        });
    }

    let mut filters = spec.filters;
    if let Some(user_id) = filters.user_id {
        filters.participant_relationship_ids =
            Some(resolve_participant_relationship_ids(db, user_id, visible.as_deref()).await?);
    }

    let visibility_resolved = Instant::now();

    let request = Request {
        q: &spec.q_raw,
        visibility,
        visible_relationship_ids: visible.as_deref(),
        filters: &filters,
        cursor: spec.cursor.as_ref(),
        // limit + 1 per searcher: the merged overflow row proves a next page
        // exists, and a shallower per-searcher fetch could strand rows behind
        // a cursor (see the pagination decision in the plan).
        fetch: u64::from(spec.limit) + 1,
    };

    let selected: Vec<_> = searchers()
        .into_iter()
        .filter(|s| types.contains(&s.hit_type()))
        .collect();

    // Futures are created eagerly (they only run when polled), then drained
    // under the concurrency bound.
    let mut pending = Vec::with_capacity(selected.len());
    for searcher in &selected {
        pending.push(searcher.search(db, &request));
    }
    let results: Vec<Result<Vec<Hit>, entity_api::error::Error>> = stream::iter(pending)
        .buffer_unordered(SEARCHER_CONCURRENCY)
        .collect()
        .await;

    let merged: Vec<Hit> = results
        .into_iter()
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .flatten()
        .collect();
    let (mut merged, next_cursor) = merge_and_paginate(merged, spec.limit);
    let fanned_out = Instant::now();

    // Titles and snippets are independent lookups over the same page, so they
    // overlap rather than queue; both write back only once both have resolved.
    let session_ids = title_session_ids(&mut merged);
    let (titles, snippets) = try_join!(
        resolve_session_titles(db, &session_ids),
        resolve_snippets(db, &spec.q_raw, &merged),
    )?;
    apply_session_titles(&mut merged, &titles);
    apply_snippets(&mut merged, snippets);

    // Per-phase wall-clock so latency work has before/after numbers from one place.
    debug!(
        "search timing: visibility={}ms fan_out={}ms hydrate={}ms total={}ms hits={}",
        (visibility_resolved - started).as_millis(),
        (fanned_out - visibility_resolved).as_millis(),
        fanned_out.elapsed().as_millis(),
        started.elapsed().as_millis(),
        merged.len(),
    );

    Ok(Results {
        query: spec.query,
        limit: spec.limit,
        hits: merged,
        next_cursor,
    })
}

/// Order the pooled searcher rows by `(score DESC, type ASC, id ASC)` — the
/// response sort the per-searcher cursor folds mirror — then cut the page:
/// an overflow row (searchers fetch `limit + 1`) proves a next page exists,
/// and the cursor keys on the last *returned* hit.
fn merge_and_paginate(mut merged: Vec<Hit>, limit: u16) -> (Vec<Hit>, Option<String>) {
    merged.sort_by(|a, b| {
        b.core()
            .score
            .total_cmp(&a.core().score)
            .then_with(|| a.hit_type().cmp(&b.hit_type()))
            .then_with(|| a.core().id.cmp(&b.core().id))
    });

    let limit = usize::from(limit);
    let next_cursor = (merged.len() > limit).then(|| {
        let last = &merged[limit - 1];
        Cursor {
            score: last.core().score,
            hit_type: last.hit_type(),
            id: last.core().id,
        }
        .encode()
    });
    merged.truncate(limit);
    (merged, next_cursor)
}

/// The sessions whose titles the returned page displays: a session or
/// transcript hit's own `title`, and the `session_title` context on
/// action/agreement/suggestion hits.
fn title_session_ids(hits: &mut [Hit]) -> Vec<Id> {
    // `iter_mut` only because the slot accessor borrows mutably; this pass just reads ids.
    hits.iter_mut()
        .filter_map(|h| h.session_title_slot().map(|(id, _)| id))
        .collect()
}

/// Fill the page's session-title slots from [`resolve_session_titles`], whose
/// date fallback keeps every resolved title non-empty; unknown ids leave the
/// slot untouched.
fn apply_session_titles(hits: &mut [Hit], titles: &HashMap<Id, String>) {
    hits.iter_mut()
        .filter_map(Hit::session_title_slot)
        .for_each(|(id, slot)| {
            if let Some(title) = titles.get(&id) {
                slot.clone_from(title);
            }
        });
}

#[cfg(test)]
#[path = "search_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "search_sqlite_tests.rs"]
mod sqlite_tests;
