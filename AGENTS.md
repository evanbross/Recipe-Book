# AI Agent Instructions — Recipe Box

## Standards Files — Read These First

At the start of every session, re-read this file and each standards file below before
making any changes.

- `../Dev-Standards/COMMON_CODING_STANDARDS.md`
- `../Dev-Standards/PYTHON_STANDARDS.md`
- `../Dev-Standards/DATABASE_STANDARDS.md`
- `../Dev-Standards/JAVASCRIPT_TYPESCRIPT_STANDARDS.md`
- `../Dev-Standards/REACT_STANDARDS.md`
- `../Dev-Standards/RUST_STANDARDS.md`
- `../Dev-Standards/TESTING_STANDARDS.md`
- `../Dev-Standards/CODEX_CODING_STANDARDS.md`
- `../Dev-Standards/CODEX_SESSION_RULES.md`
- `../Dev-Standards/CODEX_REVIEW_CHECKLIST.md`
- `../Dev-Standards/GEMINI_SESSION_STANDARDS.md`

---

## Project Overview

Rust (Axum, sqlx) API (`backend-rust/`) + React/Vite frontend (`frontend/src/`). PostgreSQL; the schema is owned by
the SQLAlchemy models and Alembic migrations in `backend/`. Images are stored in **MinIO** (S3-compatible, served by
the sibling `../infra` stack). Cloudflare R2 is a possible future target only; do not write R2 code unless asked.
Recipe extraction uses the Claude API (vision and text). Recipes are also harvested from Gmail newsletters, website
imports and the browser extension (`browser-extension/`), which sends the page HTML the browser loaded to
`/capture/html`.

The Python (FastAPI) API was retired on 2026-12-28; `6400337` is the last commit that has it. Doc comments in
`backend-rust` that say "port of `backend/app/...`" refer to files in that history.

**Multi-tenant (households).** Every household-owned table has `tenant_id`. Nothing scopes queries automatically:
- Every Rust query on a household-owned table takes a `TenantId` and filters on it, with a cross-household test.
- A new household-owned model inherits `TenantScoped`, gets a migration, and starts any uniqueness rule with `tenant_id`.
- Only `/health`, the sign-in hops and the OAuth callbacks are public. Gmail is still one connection per server.
- Stored images: keys under `tenants/<id>/`, served via `GET /images/{key}`; never return MinIO URLs.

Local dev runs via the root `main.py` (picks free ports, builds and starts the API and Vite, registers the frontend
route with Caddy at `http://recipe-box.localhost`; the API registers its own `/api` route). There is no hosted CI.
`deploy/` holds the self-hosting Docker Compose stack (see `deploy/README.md`).

Key files:

**API (`backend-rust/src/`)**: `app.rs` routes, `main.rs` startup, `config.rs` settings, `auth.rs` sessions and roles,
`recipes.rs`, `search.rs`, `tags.rs`, `capture.rs`, `crawl.rs`, `email_scan.rs`, `households.rs`, `sources.rs`
(source names and tags), `claude.rs` (the only Claude caller).

**Schema and settings (`backend/`)**
- `app/models/models.py`, `app/database/tenancy.py`: the ORM models
- `alembic/`: migrations
- `app/config.py`: settings from `backend/.env`, which `main.py` passes to the API as environment variables
- `scripts/backup_minio.py`: MinIO backup and restore to any S3-compatible store
- `credentials/`: OAuth credentials and tokens; git-ignored

**Frontend**: `frontend/src/App.jsx` (routes), `api/client.js` (Axios, `/api`), `pages/`, `components/`.

**Tests**
- Rust: `cd backend-rust && cargo test --locked`. The contract tests (real Postgres, MinIO, Caddy) need
  `TEST_DATABASE_URL` and `TEST_MINIO_*`; see the README.
- `backend/tests/`: migrations, model/schema drift, the backup script, `.env` template and `main.py`
  (`cd backend && uv run pytest`)
- Frontend: Vitest tests beside each component; `cd frontend && npm run lint && npm test && npm run build`
  after any `.jsx` edit
