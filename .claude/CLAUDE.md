# refactor-platform-rs Project Instructions

## Mandatory File Consultations

**Code Implementation/Editing** → Read `.claude/coding-standards.md` FIRST
**Designing or finishing a Rust change** → Run the `dry-check` skill: with the plan in plain words before writing code that adds a function, type, const, list, query, validation, error mapping or test helper, and with no argument on the finished diff before calling the change done or opening a PR. A fix for a review finding is a change.
**Pull Request Operations** → Read `.claude/pr-instructions.md` FIRST
**Code Review** (any review of a diff, including `/code-review`) → Follow `REVIEW.md`, imported at the end of this file; for a security review also read `.github/security-review-instructions.txt`.
- Review against `origin/main` after `git fetch origin`, never the local `main` branch, which is shared and often behind: a pull request is `gh pr diff <number>`, a branch is `git diff origin/main...<branch>`. Read the review rules from the base with `git show origin/main:<path>`, not from the working tree.
- When you start `/code-review`, always pass a target: the pull request number, or `origin/main...<branch>`. Without one it reviews against the branch's upstream or the local `main`. On `main` with no pull request or branch named, there is nothing to review: ask which.
- `/code-review` reports in its own list format, and REVIEW.md still governs what goes in it, as it does for CI's review. Start each finding's summary with its severity (`Important:`, `Design:`, `Nit:` or `Pre-existing:`), report every reuse and repetition finding, at most three other design findings and at most three nits, and put REVIEW.md's count line ("1 important, 1 design, 2 nits.") before the list. For a pull request, work out its risk tier from the changed paths using `docs/cicd/review-risk-tiers.md` and `.github/CODEOWNERS`; a description that declares a lower tier, or none, is an Important finding.
- A review of Rust code also runs the dry-check on the same target, as CI does: a `fable` agent following `git show origin/main:.claude/skills/dry-check/SKILL.md`, not the working tree's copy. Its findings join the list after `/code-review`'s own and are not cut by its finding cap.
- At level `high` or above, a local `/code-review` or `/security-review` ends with the page in `.claude/review-page.md`. `/code-review` runs as a background agent that doesn't build it, so the session that receives its findings builds the page from them.

**Database Migrations** → Read the Database Migrations section below FIRST
**Manual Testing** → Read `docs/test-plans/README.md` FIRST (which plan to run, what it needs)

## Rules
- Project standards override global defaults on conflict
- Validate all code against standards before task completion
- PR reviews require both files if coding standards referenced
- Always run `cargo clippy` and `cargo fmt` before committing
- Always skip adding Claude attribution for commits or PRs (no "Generated with Claude Code" or "Co-Authored-By: Claude" footers)
- **CRITICAL:** Never place `use` statements inside function bodies. All imports must be at the top of the file. Inline imports hide a module's dependency surface and are rejected in code review.
- **CRITICAL:** When adding a new env var or secret consumed by the backend, wire it through every passthrough layer or it silently resolves to an empty string at runtime (clap `Option` fields tolerate this until the feature is exercised, then fail). Add it to ALL of: `docker-compose.yaml` and `docker-compose.pr-preview.yaml` backend `environment:` blocks; the production deploy `.env` heredoc in `.github/workflows/deploy_to_do.yml`; and the PR preview heredoc (plus its `secrets:`/inputs declaration) in `.github/workflows/ci-deploy-pr-preview.yml`. Secret values go in the GitHub `production` environment (and `PR_PREVIEW_*` for previews); non-secret values can use deploy-script fallback defaults.

## Naming Conventions

### No Redundant Type Prefixes
**CRITICAL:** Never use redundant prefixes in type names when the module path already provides context.

**Examples:**
- ❌ `oauth/provider.rs` → `OAuthProvider` (redundant "OAuth" prefix)
- ✅ `oauth/provider.rs` → `Provider` (module path provides context)

- ❌ `oauth/providers/google.rs` → `GoogleProvider` (redundant "Google" prefix)
- ✅ `oauth/providers/google.rs` → `Provider` (module path provides context)

- ❌ `api_key/auth.rs` → `ApiKeyProvider` (redundant "ApiKey" prefix)
- ✅ `api_key/auth.rs` → `Provider` (module path provides context)

**Import patterns:**
```rust
// ✅ Good - use module path or alias for clarity at call sites
use oauth::Provider;
use oauth::providers::google::Provider as GoogleProvider;

// ❌ Bad - redundant prefixes baked into type names
use oauth::OAuthProvider;
use oauth::providers::GoogleOAuthProvider;
```

**Rationale:** Module paths already provide full context. Redundant prefixes create noise and violate DRY principles.

## Database Migrations

**CRITICAL: PostgreSQL Type Ownership** - When creating any PostgreSQL type (enum, composite, etc.) using `create_type()`, you MUST immediately follow it with `ALTER TYPE refactor_platform.<type_name> OWNER TO refactor`.

**Why this is required:** SeaORM's `create_type()` generates unqualified SQL (e.g., `CREATE TYPE role` instead of `CREATE TYPE refactor_platform.role`). PostgreSQL assigns ownership to the user executing the CREATE TYPE command. If the type is created by a superuser (like `doadmin`) but later migrations run as the `refactor` user, those migrations will fail with "must be owner of type" errors when attempting to ALTER the type.

**For existing types without proper ownership:** A database superuser must manually run `ALTER TYPE refactor_platform.<type_name> OWNER TO refactor;` before migrations can modify those types.

**All-or-nothing deploys:** `migrationctl up` (`migration/src/main.rs`) applies every pending migration in one transaction on an existing database, so a failed deploy applies nothing. Two consequences for migration authors:
- A migration that adds an enum value (`ALTER TYPE ... ADD VALUE`) and a later migration that writes that value cannot ship in the same deploy; Postgres rejects using the value before commit. Ship them in separate deploys. CI's migration check catches the pair within one PR; two PRs merged between deploys reach production, fail safely, and need "Recovering from a stuck deploy" in `docs/cicd/README.md`.
- `use_transaction(Some(false))` (needed for `CREATE INDEX CONCURRENTLY`) is refused outright.

## Project Structure

```
refactor-platform-rs/
├── docs/              # Architecture docs and implementation plans
├── domain/            # Domain logic and business rules (emails, users, sessions)
├── entity/            # SeaORM entity definitions
├── entity_api/        # Entity API layer (CRUD operations)
├── events/            # SSE domain event definitions
├── meeting-ai/        # Meeting AI abstraction (recording bots, transcription, analysis)
├── meeting-auth/      # OAuth 2.0 and API key authentication for meeting providers
├── migration/         # SeaORM database migrations
├── nginx/             # Production nginx configuration
├── nginx-preview/     # PR preview nginx configuration
├── scripts/           # Database rebuild and utility scripts
├── service/           # Service layer (config, app state)
├── src/               # Main application entry point
├── sse/               # SSE server and event handling
├── testing-tools/     # Test helpers and scenario builders
└── web/               # Axum web handlers, routes, and middleware
```

## Toolchain

- **Build/Run**: `cargo build`, `cargo run`
- **Testing**: `cargo test`
  - **Suggested-action eval** (calls the real model, opt-in, about $2 per run): `cargo test -p domain suggestion_eval -- --ignored --nocapture`. Run it for any change to `actions_prompt.md`, the model, or suggestion verification or due-date code, and commit the updated `baseline.json` with the change. See `docs/test-plans/transcript_suggestions_eval.md`.
- **Linting**: `cargo clippy`
- **Formatting**: `cargo fmt`
- **Database**: SeaORM with PostgreSQL
- **Web Framework**: Axum

## PR Preview Environments

### Reusable Workflow
`ci-deploy-pr-preview.yml` is the central reusable workflow called by both frontend and backend PR workflows. It builds Docker images, deploys per-PR container stacks via SSH, and posts preview URLs as PR comments.

### Docker Compose Stack
Each PR gets an isolated stack defined in `docker-compose.pr-preview.yaml`:
- **postgres**: Per-PR database with isolated schema
- **backend**: Axum API server (port allocated per PR)
- **frontend**: Next.js with `basePath=/pr-<NUM>`
- **migrator**: Runs SeaORM migrations then exits
- **nginx**: Containerized reverse proxy for path-based routing

### Nginx Routing
Nginx runs as a Docker container (`docker-compose.nginx-preview.yaml`) using Docker's internal DNS (`resolver 127.0.0.11`) to resolve container names. Path-based routing:
- `/pr-<NUM>/api` → health check JSON response
- `/pr-<NUM>/api/<path>` → proxied to backend container
- `/pr-<NUM>/` → proxied to frontend container (passes `$request_uri` for basePath)

### CORS Wildcard Handling
`web/src/lib.rs` uses `AllowOrigin::mirror_request()` when `ALLOWED_ORIGINS` contains `*`. This mirrors the request's `Origin` header instead of returning `Access-Control-Allow-Origin: *`, which browsers reject when credentials are included.

### entrypoint.sh Schema Flow
The entrypoint waits for PostgreSQL readiness, then idempotently creates the `refactor_platform` schema and sets `search_path`. This supports the PR preview migrator container which needs the schema to exist before running migrations.

### Manual Dispatch (Primary Deployment Method)
PR preview environments are deployed **manually via workflow dispatch only** — there are no automatic deploy triggers on PR events. `dispatch-pr-preview.yml` takes these dispatch inputs:
- `backend_ref` (required): accepts `PR#<num>`, `<num>`, a branch, a tag, a full SHA, or a short SHA (>=6 hex).
- `frontend_ref` (required): same vocabulary as `backend_ref`.
- `reset_db` (optional, default `false`): drops the per-PR Postgres volume and re-seeds.

At dispatch time, the `validate` job resolves each input to a full SHA via the GitHub API (`gh pr view`, `gh api repos/.../commits/<ref>`), validates that the backend PR is OPEN, and passes `backend_sha` / `frontend_sha` / `pr_number` / `branch_name` to the reusable `ci-deploy-pr-preview.yml`. Nothing is written to `main` — the workflow is stateless with respect to the default branch. Cleanup still runs automatically when the PR is closed or merged.

### List Preview Refs (helper)
`list-preview-refs.yml` is a read-only helper (`permissions: contents: read`, no writes anywhere). Run it via `workflow_dispatch` to get a Markdown table in the run summary showing the 5 latest `main` commits and the HEAD of every open PR in both repos — useful when you don't remember a PR number or a branch SHA. This replaces the old `refresh-preview-commits.yml` workflow (which was deleted because the `type: choice` dropdown it maintained required committing to `main` on every PR event).

### Resource Cleanup
Both the deploy workflow (`ci-deploy-pr-preview.yml`) and the cleanup workflow (`cleanup-pr-preview.yml`) prune dangling Docker networks, volumes, and images after each operation. This prevents resource accumulation from partial deployment failures or missed cleanups. The cleanup workflow's ARM64 cache image push uses `GHCR_PAT` (not `GITHUB_TOKEN`) to handle cross-repo package write permissions.

### Secrets Resolution Order
The reusable workflow resolves secrets in this order:
1. Secrets passed from the **caller repo** (via `secrets: inherit`)
2. Secrets from the backend repo's **pr-preview environment**
3. Hardcoded **fallback defaults** in the workflow (e.g., `|| '1.0.0'`)

**Warning**: A stale secret at level 1 overrides levels 2-3. Always check caller repo secrets when debugging.

## Review rules

`REVIEW.md`, imported so a review agent that doesn't open files first still has it:

@../REVIEW.md
