# Search Capability (Backend) — Phased Implementation Plan

**Status:** Approved
**Date:** 2026-08-25
**Amended:** 2026-11-01 — pending transcript suggestions added to the searchable types (PR 1b)
**Amended:** 2026-11-24 — transcript search (PR 2) uses a stored tsvector column, not an expression index
**Amended:** 2026-12-07 — people and organizations (PR 3) score in fixed tiers that normally sit above content, and `organization_id` moves off the shared `Core` onto the relationship-anchored hits
**Delivered:** PR 0, PR 1, PR 1b, PR 2, PR 3
**Author:** Raymond Nambaale & Claude

## Context

The platform has no search capability of any kind today. There is no text search in `entity_api/` (no `ILIKE`, no `tsquery` anywhere), every index is a plain btree (the one exception is the functional `LOWER(email)` index on `users`), and no Postgres extensions are installed (`pg_trgm` and `pgvector` are both absent).

Users need to find things: "the session where we discussed the quarterly review", "goals mentioning public speaking", "who said X in a transcript". Two kinds of consumers need this:

- **Humans** — coaches and coachees in the web UI (a global search box), organization admins, and super admins.
- **AI agents** — MCP tools per [the MCP server architecture](../architecture/mcp_server.md), which already defers a "dedicated action search tool" and specifies a `keyword` filter vocabulary.

This plan defines the search API contract, the authorization model, and a phased delivery path from a simple-but-useful keyword search to full semantic and hybrid search.

### Requirements

**Searchable entity types**

| Type | Text searched | Who can search it |
|---|---|---|
| Coaching sessions | `title` | Participants; super admins |
| Notes | projected plain text, from PR 5 (see [Notes](#notes-tiptap-content)) | Same |
| Transcripts | `transcript_segments.text` | Same |
| Goals | `title`, `body` | Same |
| Actions | `body` | Same |
| Agreements | `body` | Same |
| Topics | `body` (excluding soft-deleted) | Same |
| Transcript suggestions | the proposal's `body` (`proposal->>'body'`), **pending only** (see [Transcript suggestions](#transcript-suggestions)) | Same |
| Members (users) | name fields, email | Org admins (their orgs) and super admins only |
| Organizations | `name`, `slug` (active only) | Super admins only |

**Visibility tiers** — search must never return anything the caller cannot already **open**:

1. **Regular user**: only entities reachable through coaching relationships they participate in *and* whose organization they are currently a member of — the exact rule in `coaching_relationships::Model::grants_access_to` (`entity/src/coaching_relationships.rs`). A user removed from an org loses access to history they took part in.
2. **Organization admin**: tier 1 only. The `Admin` role adds **no** relationship visibility: direct access (`grants_access_to`) requires participation, so an admin tier would surface hits the caller gets a 403 opening. Search mirrors direct access and fails closed (decided; the alternative — widening `grants_access_to` to org admins — is a product-level authorization expansion that can be revisited separately). Admins keep the members search below, which matches their real direct access.
3. **Super admin** (global role, `organization_id IS NULL`): everything. Defaulting to their own relationships, with an opt-in to search all, is tracked in #451.

**Filters**: `created_at`/`updated_at` date ranges (timezone-aware), by user, by organization, by coaching session, by status, by entity type, and by goal linkage for actions (linked to a particular goal, linked to any goal, or linked to none).

### Relationship to Tiptap's search API

The product question "can we copy or emulate Tiptap's search API?" resolves to: **emulate the shape, do not use the product.**

- Tiptap Cloud's Semantic Search is an add-on that only indexes documents stored in Tiptap Cloud. It structurally cannot see our Postgres-resident content (transcripts, goals, actions, agreements, topics), which is most of the corpus.
- Its documentation page has been removed (404), and its request body is documented inconsistently across sources — it is not a stable dependency.
- Its *spirit* is right and we keep it: a single search call, `{query, limit}` in, a flat scored result array out. We extend that with the type discriminator, authorization scoping, and navigation context our consumers need.

This also stays correct now that the platform has moved from Tiptap Cloud to the self-hosted `docs-collab-server` workspace member (see [Notes](#notes-tiptap-content)).

## Decisions

- **Keyword search first, semantic later, both first-class.** Phase 1 ships a fast, deterministic, always-available keyword search on Postgres full-text search — no extensions, no embedding provider, no per-query cost. Semantic (`mode=semantic`) and hybrid (`mode=hybrid`) are committed later phases, not maybes: the API reserves the `mode` parameter with all three values from day one, defaulting to `keyword`, and the response shape is identical in every mode so adding modes is additive, never breaking. Pagination *depth* is the one deliberately mode-specific contract point — semantic and hybrid paginate a bounded pool rather than the full corpus; see [Semantic and hybrid phases](#semantic-and-hybrid-phases).
- **`websearch_to_tsquery('english', q)`** rather than `plainto_tsquery`: it never errors on malformed user input and gives humans and LLMs `"quoted phrases"`, `-negation`, and `or` for free. `ILIKE '%q%'` is rejected for content search (cannot be indexed without `pg_trgm`, no ranking, no multi-word semantics). `pg_trgm` fuzzy matching is deferred as an optional add-on.
- **The final token is prefix-matched, for search-as-you-type.** `websearch_to_tsquery` has no prefix form, so while someone types `quart…` every keystroke is a well-formed query returning zero hits — `quart` does not stem to `quarterly`. The throttle is sized for as-you-type traffic, so the semantics must serve it too: when `q` ends in a plain word, the query is compiled as `websearch_to_tsquery('english', <all but the last token>) && (to_tsquery('english', '<lasttoken>:*') || to_tsquery('simple', '<lasttoken>:*'))` — GIN serves `lexeme:*` prefix queries well. The prefix is parsed twice because `english` drops stop words: a partial word that is one (`for` on the way to "forecast", `the` on the way to "theme") would compile to an empty query and match nothing, so results would vanish at exactly that keystroke. `simple` keeps the word verbatim, while `english` still contributes the stemmed form (`running:*` → `run:*`). Both match the same `english` tsvector, so the index still serves the query. **Trailing whitespace opts out** (`q=quart ` means "quart is a finished word"; the FE gets this contract for free by not trimming before sending — the server inspects the raw tail before its own trim), and only a plain alphanumeric final token is prefixed. Quoted, negated, or otherwise punctuated tokens fall back to the plain query: the parser indexes `check-in` as `check-in` and `check`, so any lexeme derived by stripping punctuation (`checkin:*`) would miss. A query containing an `or` operator anywhere is never prefixed either, since splitting off the final word regroups the disjunction (`alpha or beta gam` means `alpha | (beta & gam)`, but the AND-ed prefix makes it `(alpha | beta) & gam:*`; a trailing `or` is dropped outright). The never-throws guarantee survives: raw `to_tsquery` *can* error, but the prefix branch only ever feeds it a bare alphanumeric word, never raw user text. FE debouncing is complementary, not an alternative — it reduces query volume, but even a debounced query carries a partially typed final word; that's the normal state of as-you-type. Decided in this plan because PR 1 owns query construction. (Users and organizations were already prefix-shaped via `ILIKE prefix%`; this makes every searcher prefix-friendly on the final token. MCP callers send complete keywords, where the prefix is harmless.)
- **Exception — users and organizations** are matched by prefix, not full text: the tables are small, and stemming hurts proper names. No new indexes. Decided at PR 3:
  - **Matching.** Every word of `q` must start a word of some field, compared as `LOWER(field) LIKE LOWER('term%')` (or `'% term%'` for a later word). The database lowercases both sides, so the comparison never depends on Rust and the database agreeing on how a non-ASCII letter folds; where the database cannot fold a letter at all (SQLite, or Postgres under a `C` locale), the name is still found when typed as stored. The fields are full name, display name and email for users, and name and slug for organizations. The full name is the trimmed first and last names joined by a space, so a blank or padded part still allows an exact match. A word starts at the beginning of a field, after a space, or after a hyphen or apostrophe (`jones` finds Smith-Jones, `brien` finds O'Brien, `acme` finds the slug `search-acme`): both the field and the query are split at those characters. `.` and `@` are deliberately not word starts, because an email's domain would then match (`co` would find every `.com` address, above all content). For the same reason a hyphen or apostrophe in an email starts a word only before the `@` (`patrick` finds `sean-patrick@acme-corp.com`, `corp` does not). An address typed past its `@` is still found, because a user also matches when the email starts with the whole query. `%` and `_` in the query are escaped, so they match literally. Of the full-text syntax the same query sends to content, `or` between words separates alternatives (`jane or bob` finds both people, each scored by the alternative that found them), a `-word` exclusion is ignored (matching is by prefix, so `-do` would hide every Doe and Dominic), and quotes are dropped. A leading or trailing `or`, or one inside quotes (`"jane or bob"`, as well as `jane "or" bob`), is an ordinary word, so a person named Or is found; a `-word` inside quotes is likewise a word, not an exclusion. This form, rather than `ILIKE`, is plain SQL that the SQLite test tier runs too. It means the `LOWER(email)` index serves only an exact email match, which is fine at these table sizes.
  - **Score.** There is no `ts_rank`, so the searcher computes a tier in SQL, which keeps the cursor predicate working unchanged: `1.0` exact (name, display name, email, slug), `0.95` the name or slug starts with the whole query, `0.9` every word starts a word of a name, `0.85` a word matched only the email. A one-word query ranks content at about `0.1` at most, so matching people and organizations normally list first, as global search boxes usually do. This is not a guarantee: `ts_rank` is not normalized, and text that repeats every word of a multi-word query about ten times scores past the `0.85`–`0.95` tiers (measured: two words repeated 10 times, `0.95`; 30 times, `0.9999`). Only the exact tier is never passed. Making it strict means normalizing content scores (`ts_rank(..., 32)`), which changes every content score and is left for its own change.
  - **No snippet.** There is no document to excerpt; the hit's own fields carry the match.
- **GIN expression indexes**, not stored generated `tsvector` columns, for phase 1: no schema change, no entity regeneration, no write amplification. The tradeoff is that the query must repeat the index expression exactly, so the expression SQL text lives once as constants in `entity_api/src/search/` shared by index DDL documentation and query code. Two triggers would justify moving to stored columns later. The lesser one is ranking tuning — `setweight` (title vs body weighting) wants a stored column. The likelier one is `ts_rank` recompute cost: GIN stores per-lexeme posting lists, not the positional tsvector, so with an expression index the index only finds candidates and `ts_rank(to_tsvector(...), query)` re-parses the raw text for **every matching row**, before `LIMIT` cuts anything. Negligible for titles and action bodies; the two big-text corpora differ in shape — the notes projection (PR 5) is the document-length case (few rows, long text, worst per row), transcript segments (PR 2) the match-volume case (short rows, largest table). Both PRs measure this at realistic corpus size rather than discover it. The durable fix for big text is already scheduled: `search_chunks.tsv` in the semantic phase is a *stored* generated column, and a stored column on the notes projection table is a contained local move if PR 5 measures pain before PR 6 lands. These indexes are also deliberately dispensable — cheap to build, nothing to unwind — which matters once the semantic phase adds its own storage; see [Semantic and hybrid phases](#semantic-and-hybrid-phases) for how the two index families coexist. **Exception, decided at PR 2 from that measurement: `transcript_segments` gets a stored generated `tsv` column.** On a synthetic corpus of 2.4M segments the expression index took about 190 ms for a typical user and 2–4 s for a coach with 20 relationships on any single common word, because the planner walks the caller's visible segments and re-parses each one's text; the stored column brought those to 10–16 ms and 115–160 ms. See [Transcript search granularity](#transcript-search-granularity).
- **Per-entity searchers merged in Rust**, not one 10-way SQL `UNION ALL` and not a projection table (yet). Each entity has a *different* authorization join path; separate searchers own their joins — each a `Searcher` trait implementation with a uniform signature taking the shared `Visibility` plus a single `domain::search::Filters` struct (the compiled, validated form of `IndexParams`) — are independently testable, and the `types` filter is literally "skip implementations". Each searcher reads only the `Filters` fields relevant to it (the action searcher reads `goal_id`/`goal_filter`/`status`, the topic searcher reads `topic_status`, and so on), so adding a param touches the struct and the concerned searchers, never nine signatures. Each searcher fetches up to `limit + 1` rows (see the pagination decision below for why the fetch depth must track the page size), results are merged by rank in the domain layer, and the global limit is clamped at 100 (the existing `MAX_LIMIT` precedent). A unified projection table arrives with the semantic phase, where it is unavoidable anyway.

  The fan-out is **bounded-concurrency**, not all-at-once: 2–3 searchers in flight at a time (exact bound tuned at PR 1), because an unbounded fan-out draws up to eight pool connections per search request, and search-as-you-type multiplies that. This codebase has been burned by pool pressure before — the batch-coachee-actions plan exists because N+1 frontend fetches exhausted the connection pool — and on the managed Postgres offering the plan-level connection cap, not the configured `db_max_connections`, is the real ceiling. Each FTS query is single-digit milliseconds, so the bound barely moves wall-clock latency while capping per-request draw. `ThrottlePolicy::SEARCH_ENDPOINT` limits request *rate*, not per-request connection draw, which is why the bound lives in the domain fan-out. If observed pool pressure ever demands one-connection-per-request, the escape hatch is compiling the per-searcher SQL into a single `UNION ALL` round-trip — set aside here because it trades away independent searcher testability, and the bound captures most of its connection economics.
- **Authorization is embedded in the queries, not request-layer gating.** Per-resource gating — the legacy `protect::*` layers and the access extractors replacing them (e.g. `web/src/extractors/coaching_session_access.rs`) — keys off a single resource id in the path; a search request has none, and neither mechanism can express "everything visible to this caller". Search still follows the extractor pattern at the caller end: the caller's `Visibility` is compiled from `AuthenticatedUser`'s preloaded roles (zero extra queries) and exposed as its own `FromRequestParts` extractor, so the `/search` handler receives its authorization input the same way new-style resource handlers receive their access proofs — no `protect::*` layer involved. The visibility is then embedded in each searcher's SQL — the same inline-authorization precedent as `user_controller::index`.
- **Disallowed `types` are silently dropped, never 403.** This matches the codebase convention that an inaccessible resource looks identical to a missing one (`web/src/extractors/mod.rs::not_found`), lets the frontend ship one static type list for all roles, and prevents probing role boundaries. Only lexically unknown tokens (e.g. `types=gaols`) are a 400 — typos are caller bugs, not permission questions.
- **Single ranked list, not grouped-by-type.** Relevance interleaving across types is only possible server-side; grouping is a trivial client-side `groupBy(hit.type)`, while re-ranking a grouped response client-side is impossible (scores are only comparable within one response).
- **Keyset cursor pagination from day one.** This endpoint sets the codebase's first pagination precedent; keyset over `(score DESC, type ASC, id ASC)` doesn't paint us into a corner the way offset would. No `total_count` — a count over the full scoped corpus is the most expensive query in the feature and neither consumer needs it.
  Mechanics: every searcher applies the same continuation predicate in its own SQL and fetches up to `limit + 1` rows. Because the sort is mixed-direction (`score DESC, type ASC, id ASC`), the predicate cannot be a row-constructor comparison — `(score, type, id) < cursor` would run the tie-breakers backwards at equal scores, re-returning already-seen rows and permanently skipping valid later ones. The correct form is `score < :s OR (score = :s AND (type > :t OR (type = :t AND id > :i)))`; within one searcher `type` is a constant, so the type comparison folds to a static include-ties / exclude-ties / compare-ids decision per searcher. The cursor must round-trip `score` bit-exactly (encode the raw f32 bits, not a decimal rendering), or the equality arm misfires. In code the cursor is therefore a strong type, not a passed-around string: `Cursor { score: f32, hit_type: HitType, id: Id }` with explicit `encode() -> String` / `decode(&str) -> Result<Cursor, _>` methods (base64; `score` serialized via `f32::to_bits`/`from_bits`, which is what makes the bit-exact guarantee enforceable in exactly one place). The raw string exists only at the API boundary — opaque to clients, so the encoding can evolve without a breaking change — and a `decode` failure is the documented 400 for a malformed cursor. The encoded payload leads with a one-byte mode/version discriminator from day one: this predicate-based mechanism is specifically the *keyword-mode* pagination story, and the later modes paginate differently (a position within a frozen fused pool — see [Semantic and hybrid phases](#semantic-and-hybrid-phases)), so `decode` must be able to branch on payload shape rather than discover at PR 6 time that the encoding cannot express it. After the predicate, the domain merges, returns the top `limit`, and emits `next_cursor` from the last returned row only when the merged pool exceeds `limit`. The per-searcher fetch depth **must be `limit + 1`, never a smaller fixed cap**: with a shallower cap, one type's capped-out rows can sort above a cursor set by another type's hits and become permanently unreachable on the following page (and an under-filled merged pool would emit a false `next_cursor: null`). With `limit + 1` fetched per searcher, at most `limit` of a searcher's rows can make the page, so its deepest fetched row always sorts below the cursor, and every row it omitted sorts below that — still reachable. A per-type composite cursor would also solve this but costs more complexity than fetching deeper.

## API Contract

### Endpoint

```
GET /search
```

Standard extractors: `CompareApiVersion` (`X-Version` header), `AuthenticatedUser` (roles preloaded), cookie session auth, plus a search-specific `SearchAccess` extractor (see [Authorization scoping](#authorization-scoping)). Registered in `web/src/router.rs` with utoipa path + schema registration, behind `require_auth` and a new `ThrottlePolicy::SEARCH_ENDPOINT` per-IP throttle (burst headroom for search-as-you-type; roughly `period_secs: 1, burst: 10`).

### Request parameters (`web/src/params/search.rs::IndexParams`)

| Param | Type | Semantics |
|---|---|---|
| `q` | string, **required** | Trimmed. Fewer than 2 chars after trim → 400. Longer than 256 chars → silently truncated (clamp precedent). Supports `websearch_to_tsquery` syntax: `"quoted phrase"`, `-negation`, `or`. A final plain word is **prefix-matched** (as-you-type: `quart` finds "quarterly"); trailing whitespace opts out, and quoted, negated or `or`-preceded final tokens are never prefixed — see the prefix decision bullet. |
| `types` | string, optional | Comma-separated entity types: `coaching_sessions,notes,transcripts,goals,actions,agreements,topics,transcript_suggestions,users,organizations`. Unknown token → 400. Valid-but-not-permitted → silently dropped. Omitted → all types the caller may search. |
| `organization_id` | uuid, optional | Narrow to one organization. Intersects with the caller's scope (can never widen it). |
| `coaching_relationship_id` | uuid, optional | Narrow to one coaching relationship ("everything within this engagement"). Applies to all relationship-anchored types; users and organizations are dropped from the search when it is set (see the note under this table). Cheap by construction: every searcher already anchors to a relationship id for scoping (see [Authorization scoping](#authorization-scoping)), so this is one more value tested against the same column. Intersect-only. |
| `user_id` | uuid, optional | "By user": matches the creator (`user_id` column) for notes/goals/actions/agreements/topics; a participant (coach or coachee) for sessions/transcripts/transcript suggestions (model-authored, so there is no creator); users and organizations are dropped from the search when it is set. Intersect-only. |
| `coaching_session_id` | uuid, optional | Narrow to one session (MCP vocabulary parity). Applies to notes/actions/agreements/topics/transcripts/transcript suggestions and the session itself. |
| `goal_id` | uuid, optional | Actions linked to that goal (`actions.goal_id`, the same filter `GET /actions` already exposes) and the goal itself for the `goals` type; ignored for other types — pair with `types=actions` to search within one goal's actions. Intersect-only. |
| `goal_filter` | enum, optional | `all` (default) / `linked` / `unlinked` — actions by goal linkage (`actions.goal_id IS NOT NULL` / `IS NULL`). Mirrors the `assignee_filter=all\|assigned\|unassigned` precedent on `GET /users/:id/actions`. Ignored for non-action types. `goal_filter=unlinked` combined with `goal_id` is contradictory → 400. |
| `status` | `entity::status::Status`, optional | Deserialized into the existing enum (`not_started`/`in_progress`/`completed`/`on_hold`/`wont_do`) exactly as `GET /users/:id/actions` already does — invalid value → 400. Applies to goals and actions; ignored for other types — including transcript suggestions, whose review status is not a filter (only `pending` is ever searched) and whose proposed action is not yet an action. |
| `topic_status` | `entity::topic_status::Status`, optional | Topics carry a different status vocabulary (`open`/`discussed`/`deferred`), so they get their own typed param rather than a search-specific union enum. Applies to topics only. Both enums derive `ToSchema`, so the frontend mirror comes through the OpenAPI schema. |
| `created_from` / `created_to` | date (YYYY-MM-DD), optional | Half-open `created_at` window `[from, to + 1 day)`, interpreted in `tz`. |
| `updated_from` / `updated_to` | date, optional | Same for `updated_at`. |
| `tz` | IANA name, optional | Defaults to UTC. Invalid → 400 `invalid_timezone`. Reuses the `AT TIME ZONE` conversion pattern from `entity_api::coaching_session::SessionQueryOptions`. |
| `limit` | u16, optional | Default 25, silently clamped to 100. Upcast to u64 at the SeaORM boundary; sized to the domain rather than copying the `goal_progress.rs` u32 precedent. |
| `cursor` | string, optional | Opaque keyset cursor from a previous response's `next_cursor` (base64 of `{score, type, id}`). Malformed → 400. |
| `mode` | enum, optional | `keyword` (default). `semantic` and `hybrid` reserved — advertised in the OpenAPI schema from day one, rejected with 400 until their phases ship. |
| `keyword_weight` | float, optional | Keyword-vs-semantic preference for `mode=hybrid` (weighted RRF; see [Semantic and hybrid phases](#semantic-and-hybrid-phases)). Default `0.5` (plain RRF), validated to `[0.0, 1.0]` → 400 outside. Meaningful only with `mode=hybrid`; supplying it with another mode is contradictory → 400 (the `goal_filter=unlinked` + `goal_id` precedent). Like `mode`, advertised from day one and 400 until PR 7 ships; like `mode`, it must be identical across pages of one cursor walk since it determines the fused ordering of the frozen pool that hybrid pagination walks (see [Semantic and hybrid phases](#semantic-and-hybrid-phases)). |

**Filters and users/organizations.** People and organizations honor `organization_id` and the date windows only. When any filter that narrows relationship content is set (`coaching_relationship_id`, `user_id`, `coaching_session_id`, `goal_id`, a non-default `goal_filter`, `status`, `topic_status`), the domain drops the `users` and `organizations` types, whether they were requested or came from the omitted-`types` default. Running them unfiltered would list every matching member above the content the caller scoped to, since their scores sit above content scores.

### Error types for the 400s

Every 400 above is boundary validation, decided in `web` before the domain is called, so all of them surface through the existing `WebErrorKind` enum (`web/src/error.rs`) — no new top-level error type, and no new `domain`/`entity_api` error kinds. They cannot ride the domain error chain anyway: `DomainErrorKind::Validation` maps to 422, not 400, so raising these below the web layer would silently change their documented status codes. (`websearch_to_tsquery` never throws on user input, and the final-token prefix branch feeds `to_tsquery` only a bare alphanumeric word, so there is no query-parse error to bubble up from `entity_api` either.)

Concretely:

- **`tz`** reuses the existing `WebErrorKind::InvalidTimezone` verbatim, so `invalid_timezone` keeps one source across every endpoint that takes `tz`. That variant (and `InvalidSpeaker`, same shape) is a candidate to fold into `InvalidParam` below; the body is identical, so the move is contract-neutral.
- **`status` / `topic_status`** are rejected by serde during `Query<IndexParams>` deserialization, exactly as `GET /users/:id/actions` already handles an invalid `status` — no error variant involved.
- **The rest** (`q` too short, unknown `types` token, `goal_filter` + `goal_id` contradiction, malformed `cursor`, unavailable `mode`, `keyword_weight` out of range or off-mode) share one new generic variant modeled on the `InvalidTimezone` shape: `WebErrorKind::InvalidParam { error: &'static str, message: String }`, rendering the same structured `{status_code: 400, error, message}` body with a stable discriminator per failure (`query_too_short`, `unknown_type`, `contradictory_params`, `malformed_cursor`, `mode_unavailable`, `keyword_weight_out_of_range`). One variant carrying context in fields follows the Error Variant Reuse rule in `.claude/coding-standards.md` (same status code + same caller handling = same variant), keeps `WebErrorKind` from growing a case per validation rule, and still gives the frontend a deterministic string to branch on; the web tests pin each discriminator. The variant is deliberately not search-specific — it is the generalization of what `InvalidTimezone` hard-codes, reusable by any future endpoint needing a discriminated 400. `Cursor::decode`'s `Err` maps to it at the controller, so a malformed cursor never routes through the domain's 422 path.

No new error enums are required; the only new enums the plan introduces are param vocabulary (`mode`, `goal_filter`, the `types` tokens), which fail at serde/validation time rather than as error types.

### Response shape

Wrapped in the standard `ApiResponse { status_code, data }` envelope.

```rust
// domain/src/search.rs
#[derive(Serialize, ToSchema)]
pub struct Results {
    pub query: String,              // trimmed, post-clamp — what was actually searched
    pub limit: u16,                 // post-clamp
    pub hits: Vec<Hit>,             // ordered by (score desc, type, id)
    pub next_cursor: Option<String>,
}

#[derive(Serialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Hit {
    CoachingSession(SessionHit),
    Note(NoteHit),
    Transcript(TranscriptHit),
    Goal(GoalHit),
    Action(ActionHit),
    Agreement(AgreementHit),
    Topic(TopicHit),
    TranscriptSuggestion(TranscriptSuggestionHit),
    User(UserHit),
    Organization(OrganizationHit),
}
```

Every variant carries a common core plus per-type navigation context:

```rust
// Common core, #[serde(flatten)]ed into each hit struct
pub struct Core {
    pub id: Id,
    /// Higher is better; comparable only within one response. ts_rank for
    /// content; for users and organizations a fixed tier (1.0, 0.95, 0.9
    /// or 0.85, see the users/organizations exception).
    pub score: f32,
    /// One-line label for the result row. Never empty: sessions use the
    /// composed display_title, with a deterministic final fallback of
    /// "Coaching session — YYYY-MM-DD" (defined below the variant table).
    pub title: String,
    /// HTML-escaped excerpt via ts_headline; matched terms wrapped in
    /// <mark>…</mark>, the only tags it ever contains. ts_headline runs with
    /// control-character markers over the document with those characters
    /// stripped, then the backend escapes &, <, > and swaps the markers for
    /// <mark> tags, so stored text can never forge a highlight. The FE
    /// splits on the markers, unescapes &amp;/&lt;/&gt; in each piece, and
    /// renders text nodes (no dangerouslySetInnerHTML). Hydrated post-merge
    /// for the returned page only, never computed by the searchers — see
    /// the two-pass note under the Searcher trait.
    pub snippet: Option<String>,
    pub created_at: DateTimeWithTimeZone,
    pub updated_at: Option<DateTimeWithTimeZone>,
}
// `organization_id: Id` sits on each relationship-anchored hit rather than on
// Core (moved at PR 3): a person can belong to several organizations, and an
// organization hit is the organization, so neither has one to give.
```

| Variant | Extra fields |
|---|---|
| `SessionHit` | `coaching_relationship_id`, `date` |
| `NoteHit` | `coaching_session_id`, `coaching_relationship_id`, `session_date`, `session_title`, `author_user_id` |
| `TranscriptHit` | `transcription_id`, `coaching_session_id`, `coaching_relationship_id`, `session_date`, `start_ms`, `end_ms`, `speaker_label` — `id` is the segment row; `title` is the session's title; `start_ms` is the playback deep-link offset |
| `GoalHit` | `coaching_relationship_id`, `status`, `created_in_session_id` |
| `ActionHit` | `coaching_session_id`, `coaching_relationship_id`, `goal_id` (nullable), `status`, `due_by`, `session_date`, `session_title` |
| `AgreementHit` | `coaching_session_id`, `coaching_relationship_id`, `session_date`, `session_title` |
| `TopicHit` | `coaching_session_id`, `coaching_relationship_id`, `status` |
| `TranscriptSuggestionHit` | `target` (`entity::transcript_suggestion_target::Target`; only `action` today), `coaching_session_id`, `coaching_relationship_id`, `session_date`, `session_title` — `title` is an excerpt of the proposal body (fallback `Suggested action`); no review `status`, since every hit is pending by construction |
| `UserHit` | `email`, `first_name`, `last_name`, `display_name`, `organization_ids` — restricted to the intersection of the user's orgs and the requester's admin scope (no membership leakage), sorted; `title` is the display name, else first and last name, else the email |
| `OrganizationHit` | `name`, `slug` — `title` is the name |

`session_title` is hydrated post-query by `entity_api::search::resolve_session_titles`, which wraps the existing `entity_api::coaching_session_display_title::batch_load_display_titles` (it is computed, not a DB column). That composition — session title → first live topic body → first goal title — returns `None` when every tier is absent or blank, so search defines a deterministic final fallback: **`Coaching session — YYYY-MM-DD`**, formatted from the session's stored `date` (naive, no timezone conversion, so the label is identical for every caller). The fallback applies wherever the composed title surfaces: a `SessionHit`'s `title`, the `session_title` context field on note/action/agreement/transcript-suggestion hits, and a transcript hit's `title`, which is its session's title with no prefix (the client labels the hit from `type`, following the `display_title` precedent that presentation wording stays with the frontend). `title` is therefore never empty by construction, and implementations must not invent their own placeholder. Search deliberately does not reuse the name `display_title`: on the list endpoints that field is nullable, while search's `title`/`session_title` are never empty, so one name would carry two contracts.

### Example

```
GET /search?q=quarterly%20review&types=notes,transcripts&limit=25
```

```json
{
  "status_code": 200,
  "data": {
    "query": "quarterly review",
    "limit": 25,
    "hits": [
      {
        "type": "note",
        "id": "0d9c…",
        "score": 0.91,
        "title": "Note by Barbara Coach",
        "snippet": "…prepare for the <mark>quarterly</mark> <mark>review</mark> by drafting…",
        "created_at": "2026-07-02T14:03:00Z",
        "updated_at": "2026-07-02T15:11:00Z",
        "organization_id": "a1b2…",
        "coaching_session_id": "9f3e…",
        "coaching_relationship_id": "77aa…",
        "session_date": "2026-07-02T13:00:00",
        "session_title": "Career growth — Jul 2, 2026",
        "author_user_id": "c4d5…"
      },
      {
        "type": "transcript",
        "id": "5e6f…",
        "score": 0.74,
        "title": "Career growth — Jul 2, 2026",
        "snippet": "so for the <mark>quarterly</mark> <mark>review</mark> I think we should",
        "created_at": "2026-07-02T14:20:00Z",
        "updated_at": null,
        "organization_id": "a1b2…",
        "transcription_id": "1122…",
        "coaching_session_id": "9f3e…",
        "coaching_relationship_id": "77aa…",
        "session_date": "2026-07-02T13:00:00",
        "start_ms": 84200,
        "end_ms": 91500,
        "speaker_label": "Speaker A"
      }
    ],
    "next_cursor": null
  }
}
```

Clients must ignore unknown `type` values so new hit variants can ship without an `X-Version` bump.

## Authorization scoping

The controller derives the caller's relationship visibility in memory from `AuthenticatedUser(user).roles` (already preloaded — zero extra queries):

```rust
// entity/src/coaching_relationships.rs (derived by domain::search::visibility_for)
pub struct Visibility {
    pub user_id: Id,
    pub is_super_admin: bool,      // SuperAdmin role with organization_id NULL
    pub admin_org_ids: Vec<Id>,    // orgs where role == Admin
    pub member_org_ids: Vec<Id>,   // all orgs with any role row
}
```

Relationship-anchored searchers all scope on the same set — the relationships visible to the caller — and that set is constant for the whole request and small: a handful of ids per user (bounded; Postgres hashes large `= ANY` arrays). So the domain resolves it **once per request** instead of embedding the scoping join in every searcher's SQL. One query, rendered from `coaching_relationships::visible_to(visibility)` - the query-form twin of `grants_access_to` (participation **and** current org membership):

```sql
-- executed once per request, in domain::search, before searcher fan-out
SELECT cr.id
FROM refactor_platform.coaching_relationships cr
WHERE
  -- participant AND currently a member of the relationship's org
  (cr.coach_id = $user_id OR cr.coachee_id = $user_id)
  AND cr.organization_id = ANY($member_org_ids)
  -- super admin: the query is skipped entirely — no filter
```

The result is `visible_relationship_ids: Option<Vec<Id>>` (`None` = super admin, unrestricted), handed to every searcher as an array bind, so each searcher's scope predicate is an indexed membership test rather than a join through `coaching_relationships`. Roles are preloaded on `AuthenticatedUser` but relationships are not, so resolving the set costs one cheap indexed query per request — one instead of eight.

Per-entity anchoring:

| Type | Scope path |
|---|---|
| coaching_sessions, goals | `coaching_relationship_id = ANY($visible_relationship_ids)` |
| notes, actions, agreements, topics | join `coaching_sessions` on `coaching_session_id`, then `cs.coaching_relationship_id = ANY($visible_relationship_ids)`; topics add `deleted_at IS NULL` |
| transcript_suggestions | same session join as actions; plus the pending lifecycle predicate `status = 'pending' AND created_entity_id IS NULL` |
| transcripts | `transcript_segments → transcriptions → coaching_sessions`, then `cs.coaching_relationship_id = ANY($visible_relationship_ids)` |
| users | admins only; membership via `user_roles.organization_id = ANY($admin_org_ids)` (so members without a relationship yet are still findable); super admin unrestricted |
| organizations | super admin only; `archived_at IS NULL` |

`user_id=` and `organization_id=` filters are additional `AND`s on rows already inside the visibility scope — safe by construction, they can never widen access.

### Duplication and drift

Query-embedded scoping means the participant rule exists in **two** forms: `grants_access_to` (in-memory Rust, one relationship at a time) and `coaching_relationships::visible_to` (query form, corpus-wide). The re-expression is forced by the problem shape — a row-by-row Rust predicate cannot drive an indexed, `LIMIT`ed, paginated query, and post-filtering fetched rows through `grants_access_to` breaks limits and cursors (unbounded over-fetch to fill a page). Eliminating the second copy entirely would mean either making every authorization check a DB round-trip (`SELECT EXISTS`) or adopting row-level security — both far bigger trades than this feature justifies. The duplication is instead kept minimal and guarded:

- **One condition, not nine.** The rule's query form lives on the entity as `coaching_relationships::visible_to(visibility) -> Condition`, right beside `grants_access_to`, and search evaluates it in exactly one query per request to resolve the visible relationship id set. Searchers never write their own scoping SQL — never even touch `coaching_relationships`; their per-entity part is only the FK path to a relationship id, tested against the resolved ids. Future corpus-wide consumers (the MCP tool, exports/reporting) reuse `visible_to` instead of minting a third copy, and the existing extractors can converge on it later — explicitly out of scope here.
- **Tier logic is not re-implemented in SQL.** `is_super_admin`, `admin_org_ids`, and `member_org_ids` are derived in Rust, once, from the same preloaded `roles` the extractors already use, and enter the SQL only as bind parameters. The condition expresses only the structural rule.
- **Equivalence is pinned by a test.** `domain/src/search_sqlite_tests.rs` (SQLite tier) seeds an access matrix — participant/non-participant × current member/removed member/member of the other org/org admin, across two orgs — and asserts, for every (user, relationship) pair, that `grants_access_to` agrees with membership in the set `resolve_visible_relationship_ids` returns. Super admins are the one deliberate exception: they skip `visible_to` and search everything (tier 3), while `grants_access_to` still requires them to participate; a second test pins that they resolve to the unrestricted set. An edit to either expression that isn't mirrored in the other fails CI rather than shipping a leak or a regression.

This mirrors an accepted pattern elsewhere in the codebase: the "one role per user per org" invariant exists both in `user_roles::before_save` (Rust) and as partial unique indexes (SQL) — two expressions of one rule, because each runtime needs its own.

Only two searched types don't inherit the relationship rule, because they don't hang off a relationship: users (membership-based — admins of the user's orgs, via `user_roles`) and organizations (super admin only). Both are genuinely different, simpler policies with their own single homes, not copies. A topic's `deleted_at`, an organization's `archived_at`, or a transcript suggestion's pending status is lifecycle filtering, not authorization. That `archived_at` filter applies to organization hits only. Members of an archived organization are still found by its admins, and the organization still appears in their `organization_ids`: archiving refuses writes but leaves reads in place (the member list and content search still serve an archived organization), and people search follows membership, which archiving does not remove.

## Layer responsibilities

| Layer | Module | Responsibility |
|---|---|---|
| `entity` | `coaching_relationships.rs` | `visible_to(visibility) -> Condition` — the participant rule's query form, defined beside `grants_access_to`. `search_chunks` entity added in the semantic phase. |
| `entity_api` | `search/mod.rs` + `search/{coaching_session,goal,action,agreement,topic,transcript_suggestion,note,transcript,user,organization}.rs` | The `Searcher` trait, the `Filters` and `Request` structs it takes (see [the sketch below](#the-searcher-trait-and-its-inputs)), and the per-entity implementations: FTS expression constants (shared with index DDL), scope-aware WHERE clauses, `ts_rank`, per-searcher `limit + 1` fetch, keyset predicate — **no `ts_headline` in the searcher pass**; a snippet-hydration function beside the searchers computes headlines for merge winners only, as one `UNION ALL` query with an arm per entity type on the page, and `search/session_title.rs` resolves the never-empty session titles for those same winners |
| `domain` | `search.rs` | `Visibility` derivation from roles (`visibility_for`), resolving the visible relationship id set once per request via `visible_to` (super admin: `None`), compiling `IndexParams` into `Filters` (declared in `entity_api::search`, re-exported here per the type re-export boundary), bounded-concurrency fan-out to searchers (2–3 in flight — see the connection-economics note in [Decisions](#decisions)), merge + rank + clamp, cursor encode/decode, post-merge hydration of session titles and snippets for exactly the returned page, `Results`/`Hit` types |
| `web` | `extractors/search_access.rs` | `FromRequestParts` extractor wrapping `AuthenticatedUser` → compiled `Visibility`, per the access-extractor pattern (`extractors/*_access.rs`) |
| `web` | `params/search.rs` | `IndexParams`, comma-split `types` parsing, clamps, utoipa `IntoParams`; compiles into `domain::search::Filters` |
| `web` | `controller/search_controller.rs` | `GET /search` handler, `ApiResponse` envelope, utoipa path |
| `web` | `router.rs` | Route + OpenAPI registration + `ThrottlePolicy::SEARCH_ENDPOINT` layer |
| `web` | `mcp/tools/*` (PR 4) | `search` MCP tool reusing `domain::search` with PAT-derived identity |
| `migration` | one migration per index PR | GIN expression indexes (fenced SQL below) |

### The `Searcher` trait and its inputs

The "uniform signature" concretely: the trait takes one shared request struct rather than a parameter list. `Filters` is the union of every filter param — that union costs nothing at the signature level, because a searcher ignoring a field is simply a no-op read.

```rust
// entity_api/src/search/mod.rs
pub struct Filters {
    // the compiled, validated form of IndexParams — union of all filter params
    pub organization_id: Option<Id>,
    pub user_id: Option<Id>,
    pub coaching_session_id: Option<Id>,
    pub goal_id: Option<Id>,
    pub goal_filter: GoalFilter,
    pub status: Option<Status>,
    pub topic_status: Option<TopicStatus>,
    pub created: Option<DateTimeRange>,   // tz already applied
    pub updated: Option<DateTimeRange>,
}

pub struct Request<'a> {
    pub q: &'a str,              // trimmed, clamped
    pub visibility: &'a Visibility,
    pub visible_relationship_ids: Option<&'a [Id]>, // resolved once per request; None = super admin, no filter
    pub filters: &'a Filters,    // each searcher reads only its relevant fields
    pub cursor: Option<&'a Cursor>,
    pub fetch: u64,              // limit + 1
}

#[async_trait]
pub trait Searcher {
    fn hit_type(&self) -> HitType;
    async fn search(&self, db: &DatabaseConnection, req: &Request<'_>) -> Result<Vec<Hit>, Error>;
}
```

Ten unit structs implement the trait; the domain fans out over the full set and the `types` filter skips implementations before dispatch. Layering note: the trait consumes `Filters`, so the struct is **declared in `entity_api::search` and re-exported up through `domain`'s `lib.rs`** — `entity_api` cannot import `domain` types, and web still imports it as `domain::search::Filters`, so references to that path elsewhere in this plan describe the web-visible import, not the declaration site. `Visibility` follows the same pattern, since `entity`'s `visible_to(visibility)` already consumes it below `entity_api`.

**Snippets are two-pass.** `ts_headline` re-parses the raw document text per row, cannot use the GIN index, and its cost scales with document length — worst exactly where matches concentrate (notes projection, transcript text). If searchers computed it, 8 FTS searchers at limit 25 would pay ~200 headline computations to display 25 hits. So the searcher pass returns hits with `snippet: None` (ids, ranks, and per-type fields that are cheap column reads), and after the merge picks the page, the domain hydrates snippets for exactly the returned hits — a single `UNION ALL` query with one `ts_headline` arm per entity type present in the page, over at most a page's worth of ids, run concurrently with the session-title hydration step so the two never queue behind each other. Hydration therefore holds at most three connections at once (the union, and the title step's topic and goal tiers), the same ceiling as the searcher fan-out, so the per-request peak draw is unchanged. Users and organizations are untouched by this: their `ILIKE` searchers snippet from name/email fields directly. The rule carries forward: in hybrid, snippets are computed per returned page, never for the ~200-per-arm retrieval pool; in semantic mode the winning chunk's stored text is the snippet source, hydrated in the same post-merge step.

## Migrations

Phase 1 — `migration/src/m20260922_000000_add_search_fts_indexes.rs`, via `execute_unprepared`:

```sql
CREATE INDEX idx_coaching_sessions_title_fts ON refactor_platform.coaching_sessions
  USING GIN (to_tsvector('english', coalesce(title, '')));
CREATE INDEX idx_goals_fts ON refactor_platform.goals
  USING GIN (to_tsvector('english', coalesce(title,'') || ' ' || coalesce(body,'')));
CREATE INDEX idx_actions_body_fts ON refactor_platform.actions
  USING GIN (to_tsvector('english', coalesce(body, '')));
CREATE INDEX idx_agreements_body_fts ON refactor_platform.agreements
  USING GIN (to_tsvector('english', coalesce(body, '')));
CREATE INDEX idx_coaching_session_topics_body_fts ON refactor_platform.coaching_session_topics
  USING GIN (to_tsvector('english', coalesce(body, '')));
```

PR 2 — transcript search column and index, separate migration (a stored column, not an expression index; see the FTS index decision):

```sql
ALTER TABLE refactor_platform.transcript_segments
  ADD COLUMN IF NOT EXISTS tsv tsvector
  GENERATED ALWAYS AS (to_tsvector('english', text)) STORED;
CREATE INDEX IF NOT EXISTS idx_transcript_segments_tsv ON refactor_platform.transcript_segments
  USING GIN (tsv);
```

Adding the column rewrites the table under an exclusive lock. On the 2.4M-row synthetic corpus the whole migration took about a minute and a half, and the table grew from about 500 MB to about 900 MB. The column is not on the SeaORM model: only the searcher reads it, and Postgres maintains it.

PR 1b — transcript suggestion index, separate migration. Partial, so accepted and dismissed rows never enter it:

```sql
CREATE INDEX IF NOT EXISTS idx_transcript_suggestions_pending_fts ON refactor_platform.transcript_suggestions
  USING GIN (to_tsvector('english', coalesce(proposal->>'body', '')))
  WHERE status = 'pending' AND created_entity_id IS NULL;
```

The planner uses a partial index only when it can prove the query's WHERE clause implies the index predicate, so the searcher must write `status = 'pending' AND created_entity_id IS NULL` as **literal SQL** (`Expr::cust`), never as `Column::Status.eq(Status::Pending)`: SeaORM binds that value as a parameter, and once Postgres switches a prepared statement to its generic plan it cannot prove a `$n` matches `'pending'`, so it silently stops using the index.

**`CONCURRENTLY` caveat:** sea-orm-migration wraps each migration in a transaction, and `CREATE INDEX CONCURRENTLY` cannot run inside one. Decision: plain `CREATE INDEX` and accept the brief write lock — every phase-1 table is small. `transcript_segments` is the only potentially large table, and PR 2's stored column rewrites it under an exclusive lock that `CONCURRENTLY` cannot avoid (about a minute and a half for 2.4M rows locally, column and index together). If production size makes that unacceptable, the fallback is to run the migration's two statements by hand in a quiet window beforehand; both are `IF NOT EXISTS`, so the migration is then a no-op. Users and organizations get no new index.

No new Postgres types in phase 1. The semantic phase adds `CREATE EXTENSION vector`, which is an operational pre-step, not a migration: on the managed offering `CREATE EXTENSION` must run as `doadmin` while migrations run as `refactor`, so the extension is created manually beforehand — the same shape as the `CONCURRENTLY` fallback above. The `vector` type itself is an extension-member object owned by the extension; the `ALTER TYPE … OWNER TO refactor` rule does not apply to it. That rule applies only to hand-created types via `create_type()` — relevant at PR 6 if, say, `search_chunks.entity_type` ships as a Postgres enum.

## Notes (TipTap content)

The live collaborative note document is served by the self-hosted **`docs-collab-server`** workspace member (Tiptap Cloud has been cut over), which persists it as opaque Yjs binary state in `refactor_platform.collab_documents (name, state BYTEA, updated_at)`, keyed by `coaching_sessions.collab_document_name`. Nothing else in the backend ever reads it back: the Tiptap gateway (`domain/src/gateway/tiptap.rs`) only creates and deletes documents, and note editing goes through the collab token flow, never through the `/notes` CRUD endpoints. The `notes` table and its `body` column are a pre-Tiptap artifact — empty or stale for anything authored in the Tiptap era. There is no mirror to search.

- **Phase 1 therefore does not search notes at all.** Indexing `notes.body` would return essentially nothing while implying notes are covered. The `notes` value stays in the `types` vocabulary from day one (it is a known token, never a 400), but yields no hits until PR 5.
- **PR 5**: notes search activates against a real projection over the **`docs-collab-server`** store. The design points that were open while the collab server was still planned are now settled by the crate's actual shape:
  - **Where the plain text lives.** The projection is a column or sibling table maintained at persist time: the collab server's debounced persist loop holds the live `yrs::Doc` in memory, so it can write `plain_text` alongside `state` with no decode step — the flattener walks the document's XML fragment via `yrs` (already a workspace dependency), not ProseMirror JSON, which the server never materializes (its REST layer accepts and ignores `?format=json`). The searcher only needs `(coaching_session_id, plain_text)` with an FTS index, joined via `collab_document_name`; `updated_at` serves as the sync timestamp. The legacy `notes` table is not the target; its retirement can be handled separately.
  - **Backfill is a decode pass.** The one-time Tiptap Cloud import already ran at cutover and moved opaque Yjs binary, so there is no import step for search to piggyback on: PR 5 runs one pass decoding the existing `collab_documents.state` rows into the projection, using the same `yrs` flattener as the persist-time path. The formerly sketched interim Tiptap Cloud fetch backfill is moot.

## Transcript suggestions

`transcript_suggestions` holds AI-proposed items extracted from a transcript, awaiting review by the coach or coachee. Only **pending** suggestions are searchable: a dismissed suggestion has been rejected, and an accepted one has already become a real row in its target table (today, `actions`) and is found through that table's searcher. Searching either would surface rejected or duplicate content.

- **"Pending" mirrors the review list exactly.** The predicate is `status = 'pending' AND created_entity_id IS NULL`, the same rule `entity_api::transcript_suggestion::find_by_session` applies when listing pending suggestions. Without the second clause, search could return a suggestion the review panel hides.
- **The lifecycle is transactional.** Accept, dismiss and restore (dismissed → pending) all change `status` in a single UPDATE, and the partial GIN index (see [Migrations](#migrations)) updates in the same transaction. An accepted suggestion leaves the results the moment its action appears, and a restored one comes back without delay.
- **Text searched: the proposal body only.** `proposal->>'body'`, where `ActionWithAssignees` flattens the action model into the JSONB. The `quote` column is not indexed: it is the transcript excerpt the suggestion came from, which transcript search (PR 2) already covers, so matching it here would report the same words twice. Snippets come from the body in the usual post-merge hydration pass.
- **One type for every target.** The `types` token is `transcript_suggestions` and the hit tag is `transcript_suggestion` (the same plural/singular split as `coaching_sessions` / `coaching_session`). The hit carries `target` (`action` today). A future target (for example goals or agreements) reuses the type and the searcher. The text expression only needs to cover that target's proposal shape, which also means a new index expression and migration. Target-specific `types` tokens were considered and set aside because they would add a token and a searcher per target.
- **Scoping is the action path.** `coaching_session_id → coaching_sessions.coaching_relationship_id`, tested against the resolved visible set. No extra rule is needed: the review list already shows every participant every suggestion, including coach-only ones that a coachee cannot act on, so search reveals nothing the caller cannot already open.
- **Filters**: `coaching_session_id`, `coaching_relationship_id`, `organization_id` and the date windows apply. `user_id` means session participant, as it does for sessions and transcripts, because a model-authored suggestion has no creator; the searcher reuses the participant-narrowed relationship set the session searcher already uses. `status`, `goal_id` and `goal_filter` are ignored: the type has no searchable review status, and its proposed `goal_id` is not yet a real link.
- **Duplicates are not suppressed.** A pending suggestion flagged `duplicate_of_id` can appear next to the existing action it may repeat. That is accurate, since both exist, and the review panel is where the duplicate is resolved.
- **Ordering and cursor.** `HitType::TranscriptSuggestion` sorts after `Topic` (and after a future `Transcript`) in the alphabetical "type ASC" order, and takes the next free cursor wire code when it lands, per the never-renumber rule in `HitType::code`.

## Transcript search granularity

Segment-level matching, session-level grouping:

- Match `transcript_segments.text`; return grouped hits — the top 3 matching segments per transcription via `ROW_NUMBER() OVER (PARTITION BY transcription_id ORDER BY rank DESC)`, each with its `start_ms` deep link; `ts_headline` snippets are computed in the post-merge hydration pass, only for segments whose transcription survives the merge.
- Group rank = max segment rank (not sum, which would favor long rambly sessions). Every returned segment carries its group's rank as its `score`, so the response sort and the keyset cursor work on groups unchanged; the cursor filters the ranked rows, outside the subquery that ranks them.
- A segment is written once and has no `updated_at`: the hit's `updated_at` is null, and the `updated_from`/`updated_to` window is applied to `created_at`.
- `user_id` means session participant, as for sessions and transcript suggestions.
- Ships as its own PR: `transcript_segments` is the only genuinely large table (hundreds to thousands of rows per session), so its index build and query tuning deserve isolation.

## Semantic and hybrid phases

Both are committed phases, not options.

- **Storage**: `CREATE EXTENSION vector` (pgvector; available on DigitalOcean managed Postgres, created as `doadmin` in a manual pre-step — see the [Migrations](#migrations) note) + a `search_chunks` projection table: `(id, entity_type, entity_id, coaching_relationship_id?, coaching_session_id?, organization_id, chunk_index, text, embedding vector(1536), embedding_model, tsv tsvector generated, created_at, updated_at)` with an HNSW index (`USING hnsw (embedding vector_cosine_ops)`). `coaching_relationship_id` is what makes visibility scoping *uniform*: every chunk scopes through the same `coaching_relationship_id = ANY($visible_relationship_ids)` membership test (the id set resolved once per request — see [Authorization scoping](#authorization-scoping)), with no per-type join-back to source tables — goals are the forcing case (they hang off a relationship with no session, so `coaching_session_id` alone cannot scope them). Denormalizing it is safe: an entity's relationship anchor is immutable, and chunk removal is transactional with the source row (see [Ingestion and lifecycle](#semantic-and-hybrid-phases)). It is nullable only for content types that have no relationship anchor, should any ever be chunked. `vector(1536)` is the *current* model's dimensionality, not a schema-level commitment to one provider — the typmod is fixed per column because HNSW requires it, and the versioning bullet below covers what happens when the model changes. One framing note that shapes this schema and the ingestion design: `search_chunks`, the ingestion lifecycle, `EmbeddingProvider`, and `visible_to` together form a **shared embedding substrate with `/search` as its first consumer**, not search-private plumbing. A future "related sessions" capability — given a session, nearest-neighbor its stored chunk embeddings against the other chunks in the same coaching relationship and aggregate by session — would be a thin second consumer of the same storage (a sibling endpoint or MCP tool, explicitly *not* a `/search` mode: it is entity-in, not query-string-in, and needs no request-time embedding call since both sides are already embedded). That feature is out of scope here, but it is why the chunk table carries `coaching_relationship_id` as a first-class column and why the ingestion job should not assume search is its only reader.
- **Coexistence with the phase-1 GIN indexes**: the two index families coexist — semantic joins keyword, it does not replace it. `mode=keyword` stays the always-available deterministic path (no embedding call, works when the provider is down), and `mode=hybrid` *requires* both retrievals by definition: FTS ranking plus vector similarity, merged with RRF. They also differ in freshness. The per-table GIN indexes update inside the writing transaction, so keyword results are exact and current; `search_chunks` is populated by an async ingestion job (embedding calls are slow external requests), so anything served from it can briefly lag a write. Two end states are possible, decided at hybrid-phase time with real ingestion-latency data:
  - **A — permanent coexistence** (likely default): GIN on source tables serves keyword, HNSW on `search_chunks` serves semantic, hybrid uses both. Cost: two index families, slight ranking non-uniformity between modes.
  - **B — consolidation**: keyword re-points at the generated `search_chunks.tsv` column and the per-table GIN indexes are dropped in a two-line cleanup migration. Buys a uniform corpus and ranking for both retrievals; costs keyword search its just-typed-now-searchable freshness. Cheap to do later precisely because phase 1 chose expression indexes over stored columns — there is no schema to unwind.
- **Embedding provider**: a trait following the `meeting-ai/` provider-abstraction precedent — `EmbeddingProvider { async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> }` — with the concrete provider injected via config like other gateways. No provider dependency in `entity_api`.
- **Embedding-model versioning**: vectors from different models — or different versions of one model — are not comparable, so a mixed-model index silently returns garbage similarity rather than an error. Every chunk therefore records the `embedding_model` (provider/model name plus version, e.g. `openai/text-embedding-3-small@1`) that produced its vector, and retrieval always filters `WHERE embedding_model = $current`, so rows from two models are never ranked against each other. That column is what makes the `EmbeddingProvider` trait's swappability real at the storage layer:
  - **Same-dimension model swap** (the common case — provider families tend to share dims across versions): run the backfill job in re-embed mode — it re-embeds every chunk whose `embedding_model` differs from the configured target — and flip the retrieval filter to the new model only once the backfill completes, so the semantic corpus stays complete on the old model throughout the roll instead of serving a growing partial one. No schema change, no downtime.
  - **Dimension-changing swap**: additionally a real migration — new `vector(n)` column (or table) plus an HNSW rebuild — since the typmod cannot be altered in place. The column doesn't make this case free; it makes it survivable and incremental, with the same backfill-then-flip sequencing.
- **Chunking**: whole-record for titles/goals/actions/agreements/topics/pending transcript suggestions; ~300–500-token windows with ~15% overlap for note plain-text and transcripts (transcript chunks are contiguous segment runs preserving the first segment's `start_ms` for deep links). Chunks are a retrieval unit, not a response unit — the next bullet collapses them back.
- **Chunk hits collapse to entity hits**: the PR 2 transcript rule — group per entity, group score = max chunk score (max, not sum, for the same long-rambly-session reason) — is the general rule for all chunked content, not a transcript special case. Without it, a long note whose topic matches the query returns several near-duplicate adjacent-chunk hits, and the ~15% overlap makes those duplicates more likely, not less. The collapse happens *within each retrieval arm, before any fusion*: if raw chunks entered RRF, one entity would occupy several rank positions in the semantic arm, crowding out other entities and distorting its own fused score — fusion must rank entities against entities. This composes with the frozen pagination pool below: the per-arm retrieval depth (~top 200) counts chunks retrieved; the pool that is fused and paginated is the entity list after collapse. The winning chunk supplies the hit's payload — its text as the snippet source, and for transcript chunks its preserved `start_ms` deep link, exactly as PR 2's grouped segments already do.
- **Ingestion and lifecycle**: embed on create/update via a background job plus a batch backfill command — async because embedding is a slow external call. Removal is the other half of the lifecycle, and it is *not* async: deleting chunks needs no provider call, just a local `DELETE FROM search_chunks WHERE entity_type = $t AND entity_id = $id`, so it runs inside the same transaction as the source row's delete, soft-delete, or archive (and a transcript suggestion's accept or dismiss, which removes it from the searchable set just as a soft-delete does). That matters because a lingering chunk is worse than a stale index entry — `search_chunks.text` contains the content — and the alternative (re-checking `deleted_at`/`archived_at` at query time) would re-import every searcher's source-table predicate into the chunk query, exactly the drift the projection exists to avoid. Cascades mirror the source cascade (deleting a session takes its notes' and transcripts' chunks with it); restore/unarchive (including restoring a dismissed suggestion) re-enqueues embedding through the normal async path, with the same brief lag as create.
- **Modes**: `mode=semantic` returns vector-similarity hits; `mode=hybrid` runs both retrievals and merges with Reciprocal Rank Fusion (RRF, k=60) — no cross-scorer normalization headaches. Same response shape in all modes; the same visibility scope is enforced (the chunk table carries the ids needed to join it), so no mode can leak a row another mode hides — but for the HNSW path that scope join is a *post-filter*, which raises a recall problem the next bullet addresses.
- **Query-time latency budget**: the external embedding call is the latency floor for `mode=semantic` and `mode=hybrid` — everything server-side is single-digit milliseconds, the embed of the query string is ~50–300ms+. Two cheap mitigations are part of the design, not tuning afterthoughts:
  - **Hybrid runs its arms concurrently**: the keyword retrieval fires in parallel with the embedding call — the arms are independent until RRF, so fusion is the only sync point. This costs nothing at the connection pool: the embed call holds no DB connection, and the keyword arm already runs under the bounded searcher fan-out.
  - **A bounded in-process LRU cache of query embeddings**, keyed on **(normalized query, `embedding_model`)** — the model must be in the key, or a model swap would serve stale vectors against the new index, exactly the mixed-model comparison the versioning bullet forbids; keying by model makes the wait-then-flip sequence cache-safe for free. Search-as-you-type and repeated queries make hit rates real. Each hit is also a query string that never leaves the building (shrinking the request-time egress surface described in [Security considerations](#security-considerations)), and a hit incidentally survives a brief provider outage for hot queries — consistent with the fail-loud rule below, since it serves a legitimately obtained embedding, not substituted keyword results.
- **Provider outage at query time**: `mode=semantic` and `mode=hybrid` embed the query itself per request, so a down provider is a request-time failure, not just an ingestion one. Both modes fail loud with a 502-style upstream error — never a silent substitution of keyword results labeled as another mode, which would mislead relevance expectations and hide the outage. This follows from the mode-vocabulary bullet below: `semantic` and `hybrid` are strategies the caller chose, and graceful degradation is precisely the delegation reserved for the future `auto` mode. `mode=keyword` remains the always-available path throughout.
- **ANN recall under selective scopes**: an HNSW scan returns the approximate top-k nearest neighbors of the *whole* index, and Postgres applies the visibility WHERE clause to those candidates afterward. A regular user's scope is a tiny slice of a mature corpus (one or two relationships out of every org's data), so all k global neighbors can be rows they cannot see — the query returns zero hits even though visible matches exist. The keyword path is immune (GIN intersects the match set with the scope condition *before* ranking); the semantic path must mitigate explicitly, and the plan commits to a layered pair:
  - **Primary — iterative index scans** (pgvector ≥ 0.8, which becomes an explicit PR 6 prerequisite to verify against the managed-Postgres offering): `SET LOCAL hnsw.iterative_scan = relaxed_order`, bounded by `hnsw.max_scan_tuples`, so the index keeps walking until enough candidates survive the scope filter.
  - **Fallback and small-scope optimization — scoped exact scan**: the domain resolves the visible relationship ids before querying (see [Authorization scoping](#authorization-scoping)), so the visible chunk count is one cheap indexed count away; when it is small (precisely the population the problem hits), run an exact `ORDER BY embedding <=> $q` over the pre-filtered visible set — perfect recall, no ANN involved, and also the tier-1 *latency* path: at a few thousand visible chunks an exact scan beats a tuned ANN walk outright. The count threshold is tuned at PR 6 time.
  - Raising `hnsw.ef_search` alone was considered and set aside as the relied-upon fix: it is a fixed bound, so it shifts the failure point rather than removing it.
- **Pagination in semantic and hybrid modes is bounded-depth by design** — the keyword keyset predicate does not transfer, so these modes get their own mechanism rather than an implied reuse. A "resume after distance" predicate cannot ride the HNSW index, which only serves `ORDER BY embedding <=> $q LIMIT k`; resuming means walking deeper and skipping. Hybrid is worse: an RRF-fused score is a function of an item's rank *within the retrieved lists*, so fetching deeper lists on a later page would re-rank rows already returned — the keyset invariant (every row below the cursor stays below it) does not survive lists that deepen between pages. Both modes therefore retrieve a **fixed pool** per query (on the order of the top ~200 per retrieval arm; the exact depth is set at PR 6/7 time with data), fuse once over that frozen pool, and paginate within it. Freezing the depth is precisely what restores the invariant: fused scores cannot shift when the lists never deepen. `next_cursor` goes null at pool exhaustion — a documented bounded-depth contract for these modes, versus keyword's full-corpus walk. That asymmetry is a deliberate trade: deep paging of a relevance-ranked semantic result set has no real consumer (the MCP tool doesn't paginate at all), and every mainstream search engine bounds its deep-paging window for the same reason. The wire contract is untouched — the cursor is opaque, and its day-one mode/version discriminator lets semantic/hybrid cursors carry a pool-position payload instead of `{score, type, id}` without ambiguity. This is also the concrete reason `keyword_weight` (next bullet) must be constant across one cursor walk: it determines the frozen pool's fused ordering.
- **`keyword_weight` — the hybrid preference knob**: hybrid fusion is weighted RRF, `fused = w·1/(k + rank_keyword) + (1−w)·1/(k + rank_semantic)` with `w = keyword_weight`. The default `0.5` reduces exactly to plain RRF, so the parameter is backward-compatible by construction; a keyword-leaning caller sends `0.7`, a semantic-leaning one `0.3`. It is one param and two multipliers in the domain merge loop — no change to searchers, storage, or the response shape. Extreme values just degenerate toward single-mode results at hybrid's latency, so the useful range is narrow in practice; PR 7's relevance fixtures pin the fused ordering at the default and at representative off-center weights before the knob is documented as tuned.
- **Mode vocabulary stays a closed enum**: `hybrid` names a strategy the caller chose (run both retrievals, fuse deterministically), which is worth keeping distinct from an `auto` mode — a *delegation* where the server picks the strategy (and could, say, fall back to keyword when the embedding provider is down). `auto` is an anticipated additive fourth value, not a rename. An ordered-list form (`mode=keyword,semantic` as preference order) was considered and set aside: RRF is symmetric over rank positions, so "prefer one side" is a numeric weight, not an ordering — the knob is instead the explicit `keyword_weight` parameter on `mode=hybrid` (previous bullet), which expresses the preference continuously rather than as two coarse orderings. A list-valued mode would also make order load-bearing in validation, OpenAPI, and the mode-must-match-across-pages cursor contract, for no expressive power a weight doesn't give more precisely.

## Delivery plan

| PR | Scope | Size |
|---|---|---|
| **PR 0** | This plan document | XS |
| **PR 1 — Keyword search core** | FTS index migration; searchers for sessions, goals, actions, agreements, topics; `domain/src/search.rs` scope + merge/rank + cursor; `GET /search` controller + params + throttle + OpenAPI; final-token prefix matching (as-you-type); all three visibility tiers; date/user/org/session/status/goal-linkage filters | L (~4–5 days) |
| **PR 1b — Transcript suggestions** | Partial GIN index over pending suggestions' proposal body; `transcript_suggestion` searcher (literal pending predicate, action-path scoping); `TranscriptSuggestionHit` + `transcript_suggestions` types token + snippet hydration; mock SQL pin for the literal predicate plus manual Postgres lifecycle/`EXPLAIN` checks (see [Transcript suggestions](#transcript-suggestions)). Builds only on PR 1, independent of PR 2 | S (~1 day) |
| **PR 2 — Transcript search** | Stored `tsv` column and GIN index on segments (chosen over the expression index after measuring at realistic segment counts; see the FTS index decision), grouped-by-session searcher, `start_ms` deep links | M (~2–3 days) |
| **PR 3 — Members + organizations** | Users search (admin scopes) and organizations search (super admin, active only), both by name prefix with tiered scores and no snippet (see the users/organizations exception in [Decisions](#decisions)); `organization_id` moves off `Core`; types the caller may not search are dropped in the domain, and an empty relationship set no longer empties a page that includes people | S–M (~1–2 days) |
| **PR 4 — MCP `search` tool** | Thin adapter over `domain::search` per the MCP filter vocabulary (`keyword`, optional `types`/`coaching_session_id`/`coachee_id`/`goal_id`/`goal_filter`/`status`/`topic_status`/`date_from`/`date_to`); PAT identity → same `Visibility`; `tz` from `users.timezone`; limit default 10 clamp 25; no cursor (agents refine queries, not paginate); no users/orgs types (admin tools are post-MVP); output strips `score` and `<mark>` markers, unescapes the snippet's `&amp;`/`&lt;`/`&gt;` back to plain text, and adds a frontend `session_url` | S (~1 day) |
| **PR 5 — Notes search via docs-collab-server** | Plain-text projection alongside `collab_documents.state`, Yjs→text flattener via `yrs`, persist-time ingestion in the collab server's persist loop, one-time decode backfill over existing rows, notes searcher (activates the `notes` type); measure `ts_rank` recompute cost on long documents — stored generated tsvector on the projection table if it hurts (see the FTS index decision) | M (~2–3 days) |
| **PR 6 — Semantic foundation** | pgvector extension, `search_chunks`, chunking, `EmbeddingProvider` trait + concrete provider, backfill job, `mode=semantic`. Prerequisites: pgvector ≥ 0.8 verified on the managed offering; provider data-processing sign-off (see [Security considerations](#security-considerations)) | L (~5+ days) |
| **PR 7 — Hybrid mode** | `mode=hybrid` weighted-RRF merge, `keyword_weight` param, relevance evaluation fixtures | S–M (~1–2 days) |

## Testing strategy

- **domain (scoping, SQLite tier)**: the `grants_access_to` ⇄ `visible_to` equivalence test described in [Duplication and drift](#duplication-and-drift) — the guard against the two expressions of the participant rule drifting apart.
- **entity_api (per searcher)**: DB-backed integration tests — FTS semantics (stemming, quoted phrases, negation), scope isolation (participant cannot see other relationships; removed-from-org user sees nothing; org admin sees only relationships they participate in; super admin sees all), soft-delete/archive exclusion, timezone edge cases (reuse the `SessionQueryOptions` test style).
- **entity_api (transcript suggestions)**: SQLite cannot run `to_tsvector`, so the SQLite tier does not apply. Pin the searcher's SQL with the existing MockDatabase transaction-log tests in `search/mod_tests.rs`: the statement must contain `status = 'pending' AND created_entity_id IS NULL` as literal text, with `'pending'` absent from the binds, which is what keeps the partial index usable. Lifecycle behaviour goes in `docs/test-plans/search_capability_manual_testing.md` against Postgres: a pending suggestion is found; after accept, the suggestion is gone and its new action is found; after dismiss it is gone, and after restore it is found again. The same plan checks with `EXPLAIN` that the partial index is chosen under `SET plan_cache_mode = force_generic_plan`.
- **domain**: unit tests for `Visibility` derivation from role fixtures, merge/rank/clamp/cursor determinism with fixed rank inputs (including equal-score groups split across a page boundary — exactly-once delivery in both directions of the tie-breakers), and the title fallback chain — including a session with no title, no topics, and no goals yielding exactly `Coaching session — YYYY-MM-DD`.
- **web**: controller tests pinning the `ApiResponse` envelope, the structured error shapes (`invalid_timezone`, 400s), the silent type-drop behavior (regular user requesting `types=users,organizations` gets 200 with those types absent), and clamping.
- **testing-tools**: a "searchable corpus" scenario builder in `scenarios.rs` (org + relationship + session + goal/action/agreement/topic/note/transcript segments/transcript suggestions in each review status, seeded with known phrases), reused across PRs 1–5.
- **Semantic phase**: mock `EmbeddingProvider` with deterministic vectors; golden-set relevance fixtures for RRF ordering; a multi-chunk-entity fixture asserting one hit per entity with score = max chunk score (collapse before fusion); and a scoped-recall scenario mirroring the leak tests from the miss side — seed a large corpus invisible to a tier-1 user plus a few visible semantically-matching chunks, and assert their semantic search returns those hits rather than coming back empty.

## Security considerations

- **No privilege escalation by construction**: every filter intersects the visibility scope; disallowed types drop silently; a `UserHit`'s `organization_ids` are intersected with the requester's admin scope so cross-org memberships never leak.
- **Rate limiting**: per-IP throttle with burst headroom on `/search`; MCP calls fall under the PAT-scoped limits already flagged in the MCP architecture doc. No per-keystroke DB writes (the `user_lookup` recording pattern exists for cross-org email enumeration, which search's org-scoped users type does not permit).
- **Prompt injection**: snippets returned to MCP clients contain user-generated text; as with all MCP tool output, sanitization is the client's responsibility (per the MCP architecture doc).
- **Corpus egress for embeddings**: the semantic phase sends the platform's most sensitive content — coaching notes and transcripts — wholesale to the embedding provider at ingestion time, plus every query string at request time. Provider selection at PR 6 is therefore a data-processing decision — DPA, retention/no-training terms, region — made explicitly, not a by-product of picking a trait implementation. The meeting-ai precedent shows the org has accepted this class of tradeoff for transcripts, but that decision does not transfer automatically. A self-hosted embedding model is a first-class option the `EmbeddingProvider` abstraction already permits, and the `embedding_model` versioning column makes a later move to one a rolling re-embed rather than a redesign.
- **Score semantics**: `score` is documented as comparable only within a single response — never across queries or modes.
