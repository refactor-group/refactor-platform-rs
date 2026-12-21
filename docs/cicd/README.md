# CI/CD Infrastructure Documentation

**Last Updated:** 2025-12-29
**Version:** 1.0.0-beta2
**Maintainer:** DevOps Team

## Overview

The Refactor Platform backend uses GitHub Actions for continuous integration, release builds, and production deployment. This document provides a comprehensive overview of the CI/CD infrastructure.

**Quick Stats:**
- **8 GitHub Actions Workflows** (CI, Release, Deploy, PR Preview x5)
- **Docker-based Deployment** to GitHub Container Registry (GHCR)
- **Production Platform:** DigitalOcean (accessed via Tailscale VPN)
- **Preview Platform:** Raspberry Pi 5 (ARM64, accessed via Tailscale VPN)
- **Container Orchestration:** Docker Compose with Nginx reverse proxy
- **Database:** PostgreSQL with SeaORM migrations

---

## Table of Contents

1. [GitHub Actions Workflows](#github-actions-workflows)
2. [PR Preview Environments](#pr-preview-environments)
3. [Docker Infrastructure](#docker-infrastructure)
4. [Database Migrations](#database-migrations)
5. [Release Process](#release-process)
6. [Production Deployment](#production-deployment)
7. [Security & Secrets](#security--secrets)
8. [Quick Reference](#quick-reference)
9. [Gap Analysis & Future Improvements](#gap-analysis--future-improvements)

---

## GitHub Actions Workflows

### 1. Branch CI Pipeline (`CI`)
**File:** `.github/workflows/build-test-push.yml`
**Triggers:** Push to main, Pull requests to main, Manual dispatch

**Jobs:**
1. **Lint & Format Check** - rustfmt check, bats suites, Clippy (zero warnings)
2. **Build & Test** - Build all targets + run test suite
3. **Build & Push Docker Image (backend / docs-collab)** - One parallel job per image, pushed to GHCR tagged `{git-sha}` (runs in parallel with lint and test)
4. **Tag Images as Latest** - After the other three pass, point `latest` at the docker job's images

**Image Tags:**
- `ghcr.io/refactor-group/refactor-platform-rs/{branch}:latest` (tested code only, set by Tag Images as Latest)
- `ghcr.io/refactor-group/refactor-platform-rs/{branch}:{git-sha}` (pushed even if tests later fail)

**Key Features:**
- ✅ Quality gates (`latest` only moves after lint/test pass)
- ✅ Rust dependency caching (Swatinem/rust-cache; one cache per job, saved on pushes to main only)
- ✅ Docker layer caching in GHCR (`refactor-platform-rs/buildcache:{image}`; written on pushes to main only, read by PRs)
- ✅ Build provenance attestations (main branch only)

### 2. Production Release Builds
**File:** `.github/workflows/build_and_push_production_images.yml`
**Triggers:** GitHub releases (type: released), Manual dispatch
**Documentation:** [workflows/production-images.md](workflows/production-images.md)

**Multi-Architecture Builds:**
- linux/amd64
- linux/arm64

**Image Tag:** `ghcr.io/refactor-group/refactor-platform-rs:stable`

**Key Features:**
- ✅ Runs full test suite before building
- ✅ Multi-platform builds for broader deployment options
- ✅ Tagged as "stable" for production use
- ✅ Build provenance attestations

### 3. Production Deployment
**File:** `.github/workflows/deploy_to_do.yml`
**Triggers:** Manual dispatch only
**Rollback:** `.github/workflows/rollback_do.yml` (manual dispatch)
**Manual tests:** [in_place_deploy_manual_testing.md](../test-plans/in_place_deploy_manual_testing.md)

**Deployment Flow:**
1. Establish Tailscale VPN connection to DigitalOcean server
2. Generate `.env` file from GitHub secrets/variables
3. Download docker-compose.yaml and nginx configs, and validate the compose file
4. Pull images while the current containers keep running
5. If the backend image changed, stop only the backend and run all pending migrations in one transaction
6. Recreate only the containers whose image or config changed, then reload nginx
7. Verify deployment (health checks); on failure, put back the previous images and files

**Key Features:**
- ✅ Secure VPN-based deployment (Tailscale)
- ✅ Replaces only the containers that changed; the frontend keeps serving during a backend deploy
- ✅ All-or-nothing migrations: a failed run applies none of them
- ✅ Keeps the previous image set; automatic rollback on a failed deploy, and a rollback job that refuses when the database is ahead of the previous backend
- ✅ Health checks and verification
- ⚠️ Manual trigger only (no auto-deploy)

---

## PR Preview Environments

### 4. PR Preview Deployment (Manual Dispatch)
**Files:**
- `.github/workflows/dispatch-pr-preview.yml` (backend manual dispatch)
- `.github/workflows/ci-deploy-pr-preview.yml` (reusable workflow)

**Triggers:** Manual `workflow_dispatch` only — previews are not created automatically on PR events.
**Documentation:** [pr-preview-environments.md](pr-preview-environments.md)

### 5. PR Preview Cleanup (Backend)
**Files:**
- `.github/workflows/cleanup-pr-preview-backend.yml` (trigger)
- `.github/workflows/cleanup-pr-preview.yml` (reusable workflow)

**Triggers:** Pull request closed/merged

**Deployment Flow:**
1. User manually triggers "Deploy PR Preview (Manual Select)" workflow
2. Selects backend and frontend commits from dropdowns (or enters SHA overrides)
3. Reusable workflow builds native ARM64 images on Neo runner
4. Deploys to Raspberry Pi 5 via Tailscale VPN
5. Posts preview URLs to PR comment
6. Cleanup runs automatically on PR close/merge

**Key Features:**
- ✅ Isolated full-stack environments per PR
- ✅ Manual dispatch — deploy only when you need a preview
- ✅ Unique port allocation (base_port + PR#)
- ✅ Native ARM64 builds (no emulation)
- ✅ Automatic cleanup with volume retention policies
- ✅ Cross-repository workflow coordination

**Port Allocation:**
- Frontend: 3000 + PR#
- Backend: 4000 + PR#
- Postgres: 5432 + PR#

**Frontend Integration:**
The frontend repository has its own manual dispatch workflow (`dispatch-pr-preview-frontend.yml`) that calls the same reusable workflow with `repo_type: 'frontend'`. Cleanup is handled by `cleanup-pr-preview-frontend.yml`.

---

## Docker Infrastructure

### Multi-Stage Dockerfile
**File:** `Dockerfile`
**Documentation:** [docker/dockerfile-guide.md](docker/dockerfile-guide.md)

**Stages:**
1. **Chef (Planner)** - Uses cargo-chef to analyze dependencies
2. **Builder** - Compiles dependencies and application separately for optimal caching
3. **Runtime** - Minimal Debian Bullseye Slim with only necessary binaries

**Compiled Binaries:**
- `refactor_platform_rs` - Main API server
- `migration` - Database migration tool (migrationctl)

**Security Features:**
- Non-root user (appuser, UID 1001)
- Minimal runtime dependencies
- Only essential files copied to runtime image

### Docker Compose
**Files:**
- `docker-compose.yaml` - Production configuration
- `docker-compose.dev-staging.yaml` - Dev/staging overlay (adds PostgreSQL container)

**Documentation:** [docker/docker-compose-guide.md](docker/docker-compose-guide.md)

**Services:**
| Service | Purpose | Restart Policy |
|---------|---------|----------------|
| nginx | Reverse proxy (ports 80, 443) | unless-stopped |
| migrator | Runs database migrations once | no (exits after completion) |
| rust-app | Backend API (port 4000) | unless-stopped |
| nextjs-app | Frontend (port 3000) | unless-stopped |
| postgres | Database (dev/staging only) | unless-stopped |

**Network:** `backend_network` (bridge mode)

### Entrypoint Script
**File:** `entrypoint.sh`
**Documentation:** [docker/entrypoint-guide.md](docker/entrypoint-guide.md)

**Execution Modes (via `ROLE` environment variable):**
- `ROLE=migrator` - Runs database migrations via SeaORM CLI
- `ROLE=app` - Runs the Rust API server

**Features:**
- Environment variable validation
- Comprehensive logging
- Configuration defaults for common settings

---

## Database Migrations

**Framework:** SeaORM Migration CLI
**Total Migrations:** 15 (1 base SQL + 14 SeaORM migrations)
**Documentation:** [database/migration-workflow.md](database/migration-workflow.md)

**Migration Execution:**
- Automatically runs in `migrator` container before app startup
- Uses custom PostgreSQL schema: `refactor_platform`
- Database user: `refactor`

**⚠️ CRITICAL: PostgreSQL Type Ownership**

When creating PostgreSQL types with `create_type()`, you MUST immediately follow with:
```sql
ALTER TYPE refactor_platform.<type_name> OWNER TO refactor;
```

This prevents "must be owner of type" errors in subsequent migrations.
**See:** [database/postgresql-type-ownership.md](database/postgresql-type-ownership.md)

**Local Development Scripts:**
- `scripts/rebuild_db.sh` - Local PostgreSQL setup
- `scripts/rebuild_db_container.sh` - Containerized setup

---

## Release Process

**Current Status:** Manual process
**Documentation:** [releases/release-workflow.md](releases/release-workflow.md)

**Release Steps:**
1. **Version Bump** - Manually edit `Cargo.toml` (all workspace members at same version)
2. **Release Notes** - Create markdown file (e.g., `RELEASE_NOTES_1.0.0-beta1.md`)
3. **GitHub Release** - Create release through GitHub UI
   - Triggers `build_and_push_production_images.yml`
   - Builds multi-arch images tagged as "stable"
4. **Deployment** - Manually trigger `deploy_to_do.yml` workflow

**Frontend Coordination:**
- Frontend repo: `../refactor-platform-fe`
- Both currently at version 1.0.0-beta2
- Versions appear to be manually synchronized
- Both deployed together in same workflow

**See:** [releases/frontend-backend-coordination.md](releases/frontend-backend-coordination.md)

---

## Production Deployment

**Platform:** DigitalOcean Droplet
**Access:** Tailscale VPN (private network)
**Service Management:** systemd (`refactor-platform.service`)
**Reverse Proxy:** Nginx with Let's Encrypt SSL

**Domains:**
- myrefactor.com (primary)
- refactor.engineer (redirects to primary)

**SSL Certificates:**
- Let's Encrypt certificates
- Auto-renewal script: `nginx/scripts/renew-certs.sh`

**Database:**
- PostgreSQL (appears to be DigitalOcean managed service)
- SSL/TLS connection with certificate verification

### Recovering from a stuck deploy

A deploy applies all pending migrations in one transaction. If one pending migration adds an enum value (`ALTER TYPE ... ADD VALUE`) and a later one writes it, Postgres refuses ("unsafe use of new value"), nothing is applied, the previous backend comes back, and every deploy fails the same way. Apply the migrations through the one that adds the value first, on the host:

```bash
cd /home/deploy
# The failed deploy put the running image back on the tag; fetch the new one again.
docker compose pull migrator
# Lists the pending migrations in order; count them through the one that adds the value.
docker compose run --rm --no-deps -T --name migration-recovery migrator migrationctl status </dev/null
docker compose run --rm --no-deps -T --name migration-recovery migrator migrationctl up -n <count> </dev/null
```

Then run Deploy to Production again. The previous backend keeps running against what `up -n` applies, which is safe for an added enum value. If an earlier migration in that count drops or renames something the running backend reads, run `docker stop rust-app` first and deploy straight after.

**Systemd Commands:**
```bash
# View status
systemctl status refactor-platform.service

# View logs
journalctl -xeu refactor-platform.service -f

# Restart service
systemctl restart refactor-platform.service
```

---

## Security & Secrets

**Documentation:** [security/secrets-management.md](security/secrets-management.md)

**GitHub Secrets Required:** (30+ secrets and variables)

**Categories:**
- **DigitalOcean:** SSH keys, host keys, server details
- **Tailscale:** OAuth client credentials
- **Database:** User, password, SSL certificate
- **Container Registry:** GHCR credentials
- **External Services:** TipTap, Resend API keys

**VPN Access:**
- **Tailscale VPN** provides secure access to production server
- OAuth-based authentication
- **Documentation:** [security/tailscale-vpn.md](security/tailscale-vpn.md)

---

## Quick Reference

### Running Workflows

**Branch Build:**
```bash
# Automatically triggered on:
git push origin <branch-name>

# Or manual trigger via GitHub Actions UI
```

**Create Release:**
1. Go to GitHub > Releases
2. Click "Create new release"
3. Choose tag (e.g., `1.0.0-beta3`)
4. Write release notes
5. Publish release → Triggers production image build

**Deploy to Production:**
1. Go to GitHub Actions
2. Select "Deploy to DigitalOcean" workflow
3. Click "Run workflow"
4. Optionally enable SSH debugging
5. Tick **deploy_docs_collab** to roll a new docs-collab-server build, and **deploy_observability** to update the logging and uptime stack from refactor-platform-observability `main`. The observability step runs only after a healthy deploy, logs the incoming commits, fast-forwards the clone at the `OBSERVABILITY_DIR` variable, and recreates any service whose config file changed. If compose fails or a container stops or restarts, it returns to the previous commit and fails the step, not the deploy.
6. Confirm and run

### Docker Commands

**Build Locally:**
```bash
docker build -t refactor-backend .
```

**Run Locally (app mode):**
```bash
docker run --rm --env-file .env -p 4000:4000 refactor-backend
```

**Run Locally (migrator mode):**
```bash
docker run --rm -e ROLE=migrator -e DATABASE_URL=... refactor-backend
```

**Docker Compose (Dev/Staging):**
```bash
# Start with local PostgreSQL
docker compose -f docker-compose.yaml -f docker-compose.dev-staging.yaml up

# View logs
docker compose logs -f rust-app

# Stop all services
docker compose down

# Remove volumes too
docker compose down -v
```

### Migration Commands

**Create New Migration:**
```bash
cd migration
sea-orm-cli migrate generate <migration_name>
```

**Run Migrations (Local):**
```bash
DATABASE_URL=postgres://refactor:password@localhost:5432/refactor_platform \
sea-orm-cli migrate up -s refactor_platform
```

**Refresh Database (Local):**
```bash
./scripts/rebuild_db.sh
```

---

## Gap Analysis & Future Improvements

### Current Gaps

**Documentation Gaps:** ✅ Being addressed in this PR

**Infrastructure Gaps:**
- ⚠️ No automated semantic versioning
- ⚠️ No automated changelog generation
- ⚠️ No security scanning (cargo-audit, Dependabot)
- ⚠️ No test coverage reporting
- ⚠️ No deployment notifications
- ⚠️ No staging environment
- ⚠️ Manual production deployment (human error risk)

**See Complete Analysis:** [gap-analysis.md](gap-analysis.md)

### Improvement Roadmap

**High Priority (Next):**
1. Add Dependabot for automated dependency updates
2. Add cargo-audit security scanning to CI
3. Implement deployment notifications (Slack/email)
4. Create deployment checklists
5. Add test coverage reporting

**Medium Priority:**
1. Implement semantic versioning automation
2. Add staging environment
3. Automated changelog generation
4. Infrastructure as code (Terraform)

**See Complete Roadmap:** [future-improvements.md](future-improvements.md)

---

## Additional Resources

- [Workflow Documentation](workflows/) - Detailed workflow analysis
- [Docker Documentation](docker/) - Container and orchestration guides
- [Database Documentation](database/) - Migration and setup guides
- [Release Documentation](releases/) - Release process and coordination
- [Security Documentation](security/) - Secrets, VPN, and SSL management
- [Diagrams](diagrams/) - Visual representations of CI/CD flows
- [Templates](templates/) - Checklists and runbook templates

---

## Maintenance

This documentation should be updated when:
- New workflows are added or existing ones significantly modified
- Docker infrastructure changes (new services, configuration changes)
- Database migration process changes
- Release process changes
- New secrets or environment variables are added
- Production infrastructure changes

**Documentation Owner:** DevOps Team
**Review Frequency:** Quarterly or with major changes
**Last Review:** 2025-12-29
