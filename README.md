# Recipe Organizer

A full-stack web app for capturing recipes from anywhere: web pages, photos of cookbook
pages, scans and emails. It turns each one into a clean, structured, searchable recipe.
Claude reads the source, whether that's messy HTML or a phone photo, and pulls out the
title, ingredients, steps and images. A household shares one collection.

**Stack:** React 18 (Vite) · Python / FastAPI · SQLAlchemy 2 + Alembic · PostgreSQL ·
S3-compatible object storage (MinIO) · Claude API with vision · Chrome/Edge extension

---

## What it does

- **Capture from a URL.** Paste a link and the backend fetches and parses the page.
  Sites that block server fetches (Serious Eats, Allrecipes and other Dotdash Meredith
  sites) are captured through the browser extension, which sends the page the browser
  already loaded.
- **Capture from a photo or scan.** Upload an image of a cookbook page or a handwritten
  card, and Claude vision extracts a structured recipe.
- **Bulk capture.** Scan a page for recipe links and capture them in one pass.
- **Capture from email.** Connect Gmail to pull recipes out of newsletters. The app
  learns, per sender, which images in an email belong to the recipe.
- **Watch list.** Keep sites you want to revisit on a schedule.
- **Tags and search.** Tags are grouped into categories (cuisine, course, diet,
  ingredient, source), and Claude suggests tags for each recipe. Full-text search
  supports `AND`, `OR`, `NOT`, parentheses and prefix wildcards, combined with tag
  filters.
- **Households.** Recipes belong to a household. The owner invites members, and every
  query and every stored image is scoped to the household.
- **Sign-in.** Sign in with a password (argon2id hashing, email verification and reset),
  passkeys (WebAuthn), or Google. One account can link several of these.

## Engineering notes

- **Tested against real infrastructure.** The pytest integration suite runs against a
  real PostgreSQL database, rebuilt from the Alembic migrations each session. A schema
  test fails if the ORM models and migrations ever drift apart. Front-end components
  have Vitest + React Testing Library tests.
- **Safe fetching.** Outbound URL fetches pass an SSRF guard. Images are kept in a
  private bucket and served only through the API to the household that owns them.
- **Pre-push quality gate** in place of hosted CI. It runs the backend tests and/or the
  front-end lint, tests and build, depending on what the push changes.
- **Built with AI coding agents.** Developed with Claude Code and Codex under the shared
  Dev-Standards rules (Python, FastAPI, database, React, testing and infrastructure),
  loaded through [CLAUDE.md](CLAUDE.md) and [AGENTS.md](AGENTS.md). Larger features
  start from a written spec in [docs/](docs/).

## Stack details

| Layer | Technology |
|---|---|
| Frontend | React 18 + Vite |
| Backend | Python 3.14 + FastAPI, managed with [uv](https://docs.astral.sh/uv/) |
| Database | PostgreSQL (local or managed, e.g. Neon) |
| Image Storage | MinIO (S3-compatible) |
| AI Extraction | Anthropic Claude API |
| ORM | SQLAlchemy 2 + Alembic |
| Dev routing | Caddy reverse proxy (`http://recipe-box.localhost`) |

---

## Running the App

### Prerequisites

- **uv** and **Node.js / npm** on `PATH`
- **PostgreSQL** reachable with the credentials in `backend/.env`
- The sibling **`../infra`** repo, checked out next to this one, with its stack running
  (`cd ../infra && docker-compose up -d`). It provides MinIO (`dev_minio`) and the shared
  dev Caddy. It also holds `zt-common` (`../infra/zt-common`), the shared dev-runner,
  Caddy-registration and SMTP code; `uv sync` installs it into `backend/.venv` as an
  editable runtime dependency, so `uv sync` fails if `../infra` is missing. The backend refuses
  to start if MinIO or its bucket is unreachable.

### 1. Install and configure

```bash
cd backend
uv sync                      # creates backend/.venv (Python 3.14, see .python-version) incl. dev deps
cp .env.example .env         # then fill in real values (see Configuration)
uv run alembic upgrade head  # create / migrate the database schema
```

The schema is managed only by Alembic — nothing creates tables automatically at startup.

To run the Rust API in place of FastAPI, install Rust (`rustup`) and set `RECIPE_BACKEND=rust`
in `backend/.env` or the environment; see [Rust backend](#rust-backend).

### 2. Start

From the repo root:

```bash
backend/.venv/Scripts/python main.py       # terminal; Ctrl-C stops everything
backend/.venv/Scripts/python launcher.py   # small GUI window with Open Browser / Restart / Stop
```

`main.py` picks a free port for the backend and for Vite on every start, registers both
with Caddy, and prints a `[READY]` line when they're up.

### URLs

| What | URL |
|---|---|
| **App** | **http://recipe-box.localhost** |
| API (via Caddy) | http://recipe-box.localhost/api/... — Caddy strips `/api` before forwarding |
| API docs | `http://localhost:<backend port>/docs` — use the backend port from the `Direct:` line `main.py` prints |

The hostname comes from `CADDY_APP_NAME` in `backend/.env`. The ports change on each start,
so don't bookmark them.

The interactive API docs only work on the direct backend port. Through Caddy, the docs
page loads its schema from `/openapi.json` without the `/api` prefix, so the request
goes to the frontend and fails.

The frontend calls the API at the relative path `/api`, and Vite has no proxy for it,
so **the UI only works through Caddy**. Without Caddy, only the backend is usable
(directly on its port).

### Browser extension (capture from your browser)

Some sites (Serious Eats, Allrecipes and other Dotdash Meredith sites) block the app's
own page fetch with HTTP 402/403. The **Recipe Box Capture** extension in
`browser-extension/` sends the page as your browser already loaded it to
`POST /capture/html` instead, so those sites work too.

Install it in Chrome or Edge (version 116 or later):

1. Open `chrome://extensions` (or `edge://extensions`) and turn on **Developer mode**.
2. Click **Load unpacked** and choose the `browser-extension/` folder.
3. Pin the extension, open a recipe page, click the icon, pick any tags and press
   **Capture recipe**. (The site's source tag is added automatically.)

The capture keeps running if you close the popup. The icon shows … while it works,
✓ when the recipe is saved, and ! on an error (open the popup to read it). It posts to
`http://recipe-box.localhost` by default; if `CADDY_APP_NAME` is different, set the
address under **Settings** in the popup, which also tests the connection. After you
change any file in `browser-extension/`, click the reload icon on the extension's card.
The extension uses your browser's Recipe Box sign-in, so sign in to the app first.

### Signing in

An account can sign in with a password, a passkey, or Google, and can link any mix of
them under **Settings → Sign-in methods**. Password sign-up sends a verification email
(through `zt-common`'s SMTP code), and forgotten passwords can be reset by email.

Google sign-in uses the same Desktop OAuth client as Gmail
(`backend/credentials/google_credentials.json`). Nothing needs registering in Google
Cloud Console: Google redirects to `http://localhost:<backend port>`, which `main.py`
passes to the backend as `API_PORT`, and the backend then forwards you to the app.
If you start uvicorn yourself, set `API_PORT` to its port or sign-in is disabled.

Who can sign in:

- Emails in `AUTH_ALLOWED_EMAILS` (comma-separated). On first sign-in they join the
  default household, which holds all recipes from before sign-in existed. The first one
  to sign in becomes its **owner**.
- Anyone the owner invites under **Settings → Household**. The invite is accepted the
  next time that person signs in.

Once someone belongs to a household, the membership is what counts: removing them from
`AUTH_ALLOWED_EMAILS` doesn't lock them out. The owner removes them in Settings instead,
which signs them out immediately. Sessions last 30 days (`SESSION_LIFETIME_DAYS`).

Server administrators are listed separately in `AUTH_ADMIN_EMAILS`. They must still be
allowed or invited to sign in. Admin status is global and is not the same as being a
household owner; administrators can configure the outgoing SMTP relay under
**Settings → Outgoing Mail** and send themselves a test message.

---

## Configuration

All settings live in `backend/.env`. Start from `backend/.env.example`, which lists every
key with comments. If `.env` is missing, the backend writes a template and exits. The groups are:

| Group | Keys | Notes |
|---|---|---|
| Database | `POSTGRES_*` or `DATABASE_URL` | Individual vars are assembled into a URL; set `POSTGRES_SSLMODE=require` for managed hosts such as Neon |
| Test database | `POSTGRES_TEST_*` | Used only by pytest — see [Running Tests](#running-tests) |
| Claude | `ANTHROPIC_API_KEY` | From https://console.anthropic.com |
| Image storage | `MINIO_*` | Endpoint, keys and bucket. The bucket stays private: images are served through the API (`GET /images/{key}`) |
| Households | `DEFAULT_TENANT_SLUG`, `API_PUBLIC_PREFIX` | Household allowlisted users join (default `default`); path the browser reaches the API under (default `/api`) |
| Sign-in | `AUTH_ALLOWED_EMAILS`, `AUTH_ADMIN_EMAILS`, `SESSION_LIFETIME_DAYS`, `APP_PUBLIC_URL` | See [Signing in](#signing-in). `APP_PUBLIC_URL` defaults to `http://<CADDY_APP_NAME>.localhost`. `API_PORT` is set by `main.py` |
| Outgoing mail | `SMTP_*` | Environment values are the initial fallback. An administrator can replace them under **Settings → Outgoing Mail**; the saved password is encrypted using `SECRET_KEY`, so keep that key stable |
| App | `SECRET_KEY`, `CORS_ORIGINS` | |
| Caddy | `CADDY_APP_NAME` | App hostname (`<name>.localhost`) |
| Email scanning | `EMAIL_SCAN_*` | Gmail OAuth uses the same credentials as sign-in, in `backend/credentials/` |

---

## Running Tests

The backend has a pytest integration suite that runs against a **real PostgreSQL test
database** (no SQLite, no mocked DB). External services — Claude, MinIO, the web
scraper — are mocked.

### One-time setup

Create a dedicated role and database as a PostgreSQL superuser. The test user must
**own** the database, because each run drops and rebuilds the `public` schema:

```sql
CREATE USER recipe_test_app WITH PASSWORD 'choose-one';
CREATE DATABASE recipe_test OWNER recipe_test_app;
```

Then add to `backend/.env`:

```env
POSTGRES_TEST_HOST=localhost
POSTGRES_TEST_PORT=5432
POSTGRES_TEST_DB=recipe_test
POSTGRES_TEST_USER=recipe_test_app
POSTGRES_TEST_PASSWORD=choose-one
POSTGRES_TEST_SSLMODE=prefer   # local servers usually have SSL off; "require" will fail
```

Alternatively, set `TEST_DATABASE_URL` in the environment; it takes precedence.

### Run

```bash
cd backend
.venv/Scripts/python -m pytest
```

Each session rebuilds the schema with `alembic upgrade head`, and `tests/test_schema.py`
fails if autogenerate would find any difference between the models and that schema — so
a model change without a matching migration (or vice versa) can't slip through. Safety guards:

- The suite refuses to run unless the database name ends in `_test`.
- Only the `POSTGRES_TEST_*` keys are read from `.env`, so the real API keys and the
  main database never reach the test process.

### Pre-push gate

There's no hosted CI. Instead, `.githooks/pre-push` runs the backend tests and/or the
frontend lint + tests + build, depending on what the push changes. Enable it once per clone:

```bash
git config core.hooksPath .githooks
```

Skip it for one push with `git push --no-verify` (e.g. when the test database is down).

### Frontend checks

Vitest + React Testing Library component tests live next to the components
(`*.test.jsx`), with the API client mocked. Run all three after any `.jsx` change:

```bash
cd frontend
npm run lint    # ESLint: no-undef, rules-of-hooks, React Compiler purity rules
npm test        # Vitest (npm run test:watch while iterating)
npm run build
```

---

## Backing Up / Migrating Image Storage

`scripts/backup_minio.py` backs up whichever bucket `backend/.env`'s `MINIO_*`
settings point at.

```bash
cd backend

# Back up every object (bytes + content-type + metadata + tags) to local files
uv run python scripts/backup_minio.py backup
# -> backend/backups/minio/<bucket>-<UTC timestamp>/manifest.json + objects/

# Replay a backup into ANY S3-compatible store (a new MinIO, Garage, R2, ...) --
# this is the actual migration path if the old MinIO instance becomes unreachable.
uv run python scripts/backup_minio.py restore \
  --manifest backend/backups/minio/<bucket>-<timestamp> \
  --endpoint http://localhost:3900 \
  --access-key <key> --secret-key <secret> \
  --bucket recipe-images --create-bucket
```

`backup` only reads from the source bucket; `restore`'s target is always
given explicitly on the command line, never read from this app's own
`.env`, since the point is to populate a *different* store. After a
restore, point `MINIO_ENDPOINT`/`MINIO_ACCESS_KEY`/`MINIO_SECRET_KEY` at the new store.

### Future: Cloudflare R2

R2 is a possible future storage target; it is not wired up today. Because R2 is
S3-compatible, moving to it means restoring a backup into an R2 bucket (above) and
pointing the `MINIO_*` settings at the R2 endpoint. Bucket setup:

1. In [dash.cloudflare.com](https://dash.cloudflare.com) → **R2**, create a bucket (e.g. `recipe-images`)
2. Keep the bucket private: images are served through the API, which checks the household
3. **R2 → Manage R2 API tokens** → create a token with Object Read & Write
4. Use the account's S3 endpoint and the token's access key ID and secret

---

## API Reference

Paths below are the backend's own routes. Through Caddy, prefix them with
`http://recipe-box.localhost/api`. Everything except the routes marked public needs a
signed-in session cookie; without one the API answers 401.

### Key endpoints

| Method | Path | Description |
|---|---|---|
| GET | /health | Health check (public) |
| GET | /auth/login | Start Google sign-in (public; open in the browser) |
| GET | /auth/me | The signed-in user, household and role |
| POST | /auth/logout | End this session |
| GET | /household | Members and pending invites |
| POST | /household/invites | Invite an email (owner only) |
| GET | /recipes | List recipes (`skip`, `limit`) |
| GET | /recipes/{id} | Get single recipe |
| POST | /recipes | Create manually |
| PATCH | /recipes/{id} | Update recipe |
| DELETE | /recipes/{id} | Delete recipe (and its stored images) |
| POST | /capture/url | Capture from web URL |
| POST | /capture/html | Capture from page HTML the browser already loaded (for sites that block server fetches) |
| GET | /images/{key} | A stored recipe image, served only to the household that owns it |
| POST | /capture/image | Extract from image/scan (multipart upload) |
| POST | /capture/file | Extract from a PDF or text file (multipart upload; Rust backend only). Saved with source `file`, named by the file |
| POST | /capture/scan | List links on a page for bulk capture |
| POST | /capture/review | Read a page's recipe into the review queue (`/email/candidates`) instead of the book; skipped as a duplicate when the book or queue has the page or the same ingredients (Rust backend only) |
| GET | /tags | List tags (optional `category_id`) |
| POST | /tags | Create tag |
| POST | /tags/suggest | Claude tag suggestions for a recipe |
| GET | /tags/categories | List tag categories |
| POST | /tags/categories | Create tag category |
| GET | /search | Search + filter by tags |

Password, passkey, email-scanning and watch-list endpoints are listed in the interactive docs.

### Search

- **`q`**: free text. It supports `AND`, `OR`, `NOT` / `-word`, parentheses, and `word*`
  prefix wildcards.
- **`tag_ids`**: comma-separated tag **IDs** (not slugs). Non-numeric entries are ignored.
- **`tag_mode`**: `and` (default; a recipe must have every listed tag) or `or` (any one of them).
- **`page`** and **`page_size`**: paging.

```
GET /search?q=ramen
GET /search?tag_ids=3,7
GET /search?tag_ids=3,7&tag_mode=or
GET /search?q=bread&tag_ids=2
```

---

## Tag System

Tags are organized into **categories** for cross-referencing:

| Category | Example Tags |
|---|---|
| Cuisine | Asian, Italian, Mexican, French |
| Course | Soup, Bread, Dessert, Appetizer |
| Diet | Vegetarian, Gluten-Free, Vegan |
| Ingredient | Chicken, Pasta, Mushroom |
| Source | Added automatically on web capture (site or publisher name) |

A recipe tagged `Asian` + `Soup` appears in searches for either tag on its own, or both
together. Tags and categories can be created in the UI or via the API.

### Seed tags via API

```bash
# Create a category
curl -X POST http://recipe-box.localhost/api/tags/categories \
  -H "Content-Type: application/json" \
  -d '{"name": "Cuisine", "slug": "cuisine"}'

# Create a tag in that category
curl -X POST http://recipe-box.localhost/api/tags \
  -H "Content-Type: application/json" \
  -d '{"name": "Asian", "slug": "asian", "category_id": 1}'
```

---

## Project Structure

```
recipe-box/
├── main.py                  # Dev entry point: free ports, uvicorn + Vite, Caddy registration
├── launcher.py              # Tkinter GUI wrapper around main.py
├── backend/
│   ├── app/
│   │   ├── main.py          # FastAPI app, lifespan startup checks, routers
│   │   ├── config.py        # Settings from .env (pydantic-settings)
│   │   ├── schemas.py       # Pydantic request/response schemas
│   │   ├── database/        # SQLAlchemy engine, session, get_db
│   │   ├── models/          # ORM models
│   │   ├── routes/          # recipes, tags, capture, search, email_scan, watchlist, auth, households
│   │   └── services/        # vision (Claude), storage (MinIO), scraper, sources,
│   │                        # tagger, gmail_client, recipe_capture, ...
│   ├── alembic/             # DB migrations
│   ├── tests/               # pytest integration suite
│   ├── scripts/             # backup_minio.py
│   ├── pyproject.toml       # dependencies (uv)
│   ├── uv.lock
│   └── .env.example
├── frontend/
│   ├── src/
│   │   ├── api/client.js    # Axios client (baseURL /api)
│   │   ├── components/
│   │   ├── pages/           # Home, RecipeDetail, AddRecipe, Search, Settings
│   │   └── utils/
│   └── package.json
├── browser-extension/       # Chrome/Edge extension: capture the open tab via /capture/html
└── backend-rust/            # Rust (Axum) API: finds a free port, registers with Caddy (every route ported)
```

## Rust backend

An Axum API in `backend-rust`, being ported endpoint by endpoint from FastAPI. Ported so far:
the endpoints that only need the database: `/health`, tags (list/create categories,
list/create/delete tags), the watch list (list, due, add, edit, visit, delete), the household
(view, invite, revoke, remove member; owner-only changes), recipes (list, get, create, edit,
delete, which also removes its stored images), `/search`, image serving (`GET /images/{key}`, from the private
MinIO bucket, only for keys the household's recipes use), the whole image picker (candidates, skip, and
`POST /recipes/{id}/select-image`, which fetches the chosen picture, stores it with a 400px thumbnail and records the
sender preference) and tag suggestions (`POST /tags/suggest`, through a Claude client that speaks the documented HTTP
API, since there is no Rust SDK). Fetching a user-supplied URL goes through `page_fetcher.rs`, which refuses
non-http(s) URLs and any host that resolves to a loopback, private, link-local or other non-public address, checks
every redirect hop again, and connects only to the addresses it validated (no second DNS lookup, no proxies).
Recipe capture is ported too: `/capture/url` (fetches the page), `/capture/html` (the browser extension's
route), `/capture/scan` (links on a page, each marked `likely_recipe` when it is a same-site link in the page's content and not an obvious tag, category, paging or file link, and `already_have` when its address is already a recipe's source; the Bulk Import tab starts from the likely ones the book lacks; it sends each ticked page to the review queue with `/capture/review`, where it waits, beside the email candidates, until it is kept (`web_source_url`, `web_image_url` and `web_site_name` on `email_recipe_candidates`; its picture is downloaded when it is kept)), `/capture/image` (a photo, read by Claude vision) and `/capture/file`
(a PDF, sent to Claude as a document, or a text file; the Python backend has no such route). Pages are parsed
with `scraper` (`page_parser.rs`), a complete JSON-LD recipe is used as is and anything else goes to Claude
(`extraction.rs`), and the site's "Source" tag is created on demand (`sources.rs`).
Sign-in is ported too: Google (`auth_routes.rs`, `google_oauth.rs`; it verifies Google's ID token against
Google's published keys; a Desktop OAuth client redirects to localhost, a Web client to `APP_PUBLIC_URL`, which
only this API supports), password sign-in with email verification and reset (`password_routes.rs`, `passwords.rs`;
argon2id hashes are the ones argon2-cffi wrote, in both directions), and passkeys (`passkey_routes.rs`,
`webauthn.rs`; ES256, EdDSA and RS256 against the COSE keys py_webauthn stored, checked against py_webauthn itself
in the tests). Account email goes through `mail.rs` (the SMTP relay settings an admin saves in Settings, encrypted
with the same Fernet key derivation as Python, in `system_settings.rs`), and the admin routes (`/admin/smtp`,
`/admin/purge-recipes`) are in `admin.rs`.
The email scan (`/email/*`) is in `email_scan.rs`: connecting Gmail (`gmail.rs`, which reads and refreshes the same
`backend/credentials/gmail_token.json` the Python API writes), the one-at-a-time background scan, candidates and the
settings. Recipe text is read by `email_parser.rs` (Claude), links by `email_links.rs` and pictures by
`image_candidates.rs`. Every route is ported, so everything works under `RECIPE_BACKEND=rust`. `main.py` passes it
`GOOGLE_TOKEN_FILE` and the `EMAIL_SCAN_*` defaults.
Which mail is scanned is chosen in Settings, under the Gmail connection (Rust API only): `GET /email/folders` lists the
account's own labels with their email counts, shown as a tree of checkboxes: ticking a folder scans it and everything
below it, and unticking a subfolder inside it leaves that subfolder out (the nearest choice on a folder's path decides,
see `folder_state` in `email_rules.rs`; mail in a left-out subfolder is held back even if it is also in a ticked folder).
Sender rules (`email_rules.rs`) name an address or a domain to always scan, from the whole mailbox, or never scan. The rules
are saved per household in `app_settings` and become part of the Gmail searches the scan sends. The scan report has a
"Sender rule…" menu on each row to add one from an email.
A scan never adds a recipe it already has: an email is skipped once its Gmail ID is recorded, a linked page is skipped when
its address is already a recipe's source, and any recipe (from the text or a link) whose ingredients list matches a recipe
in the book, or one waiting in the review queue, is left out and reported as "Already have it" (`known_recipe_with_ingredients`
in `email_scan.rs`; matched on letters and digits only, never on the title).
`main.py` starts it instead of FastAPI when `RECIPE_BACKEND=rust` (default
`python`, set in `backend/.env` or the environment, which wins; the GUI launcher honours
it too): it runs `cargo build`, starts the API on the free port it picked, and registers
only the frontend route itself. You can also run it alone from the repository root with
`cargo run --locked --manifest-path backend-rust/Cargo.toml`. It starts looking for a free port at 8001 (`API_PORT` changes the starting
point) and takes the first one that is free on every interface, so another app
holding 8001 just moves it to 8002. It then registers `/api/*` (prefix stripped)
for `http://<CADDY_APP_NAME>.localhost` (default `recipe-box`) with the shared
Caddy, pointing at the port it actually bound. Browse the app through that
hostname, never a port: the frontend already calls the relative path `/api`.
The `Direct:` line it prints shows the bound port. If Caddy isn't running it
warns, and re-registers about every two minutes until Caddy is up. Ctrl-C
removes the route.

`GET /health` returns HTTP 200 and `{"status":"ok"}`, matching the FastAPI
endpoint (through Caddy: `http://recipe-box.localhost/api/health`).

Every ported endpoint except `/health` needs a signed-in session and answers what FastAPI
does, status codes and `{"detail": ...}` bodies included (validation failures are 422 with
the same `{"detail": [{loc, msg, type}]}` shape; not signed in is 401
`{"detail":"Not signed in."}`; household owner-only changes are 403). Writes from an
untrusted `Origin` are refused with 403, as in `main.py`. It sets and reads the same `recipe_session` cookie in the same
database, so sessions started under either backend keep working after switching. It connects to the database `main.py` resolves from
`backend/.env`; run standalone, export `DATABASE_URL`, `APP_PUBLIC_URL`, `CORS_ORIGINS` and
`API_PUBLIC_PREFIX`, `MINIO_ENDPOINT`, `MINIO_ACCESS_KEY`, `MINIO_SECRET_KEY`, `MINIO_BUCKET_NAME`,
`ANTHROPIC_API_KEY`, `CLAUDE_MODEL`, `SECRET_KEY`, the `SMTP_*` settings and the sign-in settings (`SESSION_LIFETIME_DAYS`,
`REAUTH_WINDOW_MINUTES`, `AUTH_ALLOWED_EMAILS`, `AUTH_ADMIN_EMAILS`, `DEFAULT_TENANT_SLUG`, `GOOGLE_CREDENTIALS_FILE`) yourself
(`main.py` passes them all, resolved by the Python `Settings`; Google redirects to the port it actually bound, so it
needs no setting). The database enforces no
household scoping (the Python ORM adds it), so every Rust query on a household-owned
table takes a `TenantId` and filters on it. It claims
the same Caddy route id as the Python backend (`app-<name>-api`), so run one
backend at a time per hostname. Standalone, it doesn't start Vite or register the
frontend route; `main.py` does both.

At startup it checks that MinIO answers and the bucket exists, and exits if not, as the Python
backend does.

To run it for real on a home server, see [`deploy/README.md`](deploy/README.md): a Docker Compose stack
(Postgres, MinIO, migrations, this API and the built frontend) with `RECIPE_STANDALONE=true`, which skips
the dev Caddy and binds exactly `API_PORT`, and `SETTINGS_FROM_ENV=1` for the Python migration image, which
takes its settings from the environment instead of `backend/.env`.

Known differences from FastAPI: a negative `skip`/`limit` on `GET /recipes` and an explicit `null`
`title`/`tag_ids` on `PATCH /recipes/{id}` are 422 (Python answers 500); the search's
bad-tsquery fallback keeps the tag filter (Python drops it); a storage failure while deleting a
recipe's images is a 502 `Image storage error` and leaves the recipe (Python answers 500).

`cargo test` covers the port search, route shape and cookie handling. One test makes a real Claude call (a fraction
of a cent) and is never run by the hook: `TEST_ANTHROPIC_API_KEY=... CLAUDE_MODEL=... cargo test -- --ignored the_real_api_accepts`.
`TEST_DATABASE_URL=<a *_test database>` plus `TEST_MINIO_ENDPOINT`, `TEST_MINIO_ACCESS_KEY` and
`TEST_MINIO_SECRET_KEY` (the local dev MinIO; each test makes and removes its own `rbx-test-*` bucket, and an
endpoint that isn't this machine is refused) with `cargo test -- --include-ignored` adds the
contract tests: the real dev Caddy (throwaway hostname), and the sign-in and
every endpoint's SQL against a schema freshly built by `alembic upgrade head` (needs `uv`).
Like the Python suite it drops that database's `public` schema, and refuses any name
not ending in `_test`. The pre-push hook runs the unit tests and clippy when
`backend-rust/` changes, and the contract tests too when `TEST_DATABASE_URL` and `TEST_MINIO_*` are all set.

---

## License

Source-available under the [PolyForm Strict License 1.0.0](LICENSE). You may read and
run it for noncommercial purposes; it may not be modified, redistributed or used
commercially without permission. Copyright © 2026 ZombieTech LLC.
