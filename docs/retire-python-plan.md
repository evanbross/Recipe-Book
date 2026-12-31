<!--
  Copyright (c) 2026 ZombieTech LLC. All rights reserved.

  SPDX-License-Identifier: PolyForm-Strict-1.0.0
  See LICENSE in the project root for the full terms.

  Licensing inquiries: license@zombietech.biz
-->

# Plan: retire the rest of the Python

Written 2026-12-30. Goal: no Python, `uv` or `zt-common` needed to build, test, deploy or back up
Recipe Box. `6400337` removed the API; this removes what stayed behind.

## What is left

| Python | Replaced by |
| --- | --- |
| `backend/alembic`, `app/models`, `app/database` | `sqlx` migrations in `backend-rust/migrations/` |
| `backend/app/config.py` | defaults in `backend-rust/src/config.rs`, plus `.env` loading |
| `backend/scripts/backup_minio.py` | `recipe-api backup-images` / `restore-images` |
| `main.py`, `launcher.py` | see Decision 1 |
| `deploy/Dockerfile.tools` | the API image |
| `backend/tests/`, `pyproject.toml`, `uv.lock` | Rust tests; the rest is deleted |

## Decisions for you

1. **Local development.** You have not run the app on the PC since it moved to bamboo.
   - **Recommended: delete `main.py` and `launcher.py`.** For occasional local runs, `cargo run` and
     `npm run dev`, with Vite proxying `/api`. The app is then at `http://localhost:5173`, not
     `recipe-box.localhost`, so passkeys registered for that hostname would not work locally.
   - Or port `main.py` to a `recipe-api dev` command. It keeps the hostname and free ports, at the
     cost of rewriting the process and Caddy handling that `zt-common` provides.
2. **When migrations run.** **Recommended: only on `recipe-api migrate`**, which the Compose
   `migrate` service runs. Migrating at API startup would let a local run of an unmerged branch
   change the live Neon database that bamboo uses.

The steps below assume both recommendations.

## Step 1: `sqlx` migrations

- Add the `migrate` feature to `sqlx`, and a `build.rs` with
  `cargo:rerun-if-changed=migrations`.
- Create `migrations/0001_baseline.sql` from `pg_dump --schema-only --no-owner --no-privileges` of a
  **local** database freshly built by Alembic at head (016). Then, by hand:
  - leave out `alembic_version`;
  - remove `pg_dump`'s `\` meta-commands, which `sqlx` cannot run, and the line that empties
    `search_path`, which would stop `sqlx` finding its own table;
  - add the one seed row: the `default` household that migration 007 inserts.
- Add `backend-rust/migrations/*.sql text eol=lf` to `.gitattributes`. `sqlx` checksums the file's
  bytes, so a CRLF checkout on Windows and an LF one on bamboo would disagree about the same database.
- Add `recipe-api migrate`. It needs only `DATABASE_URL`, so handle it in `main.rs` before the other
  settings are read and before the storage check.

| Database it finds | What it does |
| --- | --- |
| Empty | runs every migration |
| `alembic_version` is `016`, nothing recorded by `sqlx` | `skip` up to version 1, then runs the rest |
| `alembic_version` is anything else, nothing recorded by `sqlx` | stops with an error, changes nothing |
| Already recorded by `sqlx` | runs what is pending |

`skip` records a migration without running it and does not look at the schema, so step 5 compares
the schema first. `sqlx` takes an advisory lock, which needs a direct connection, not Neon's
`-pooler` host. The PC's `.env` is direct; check bamboo's.

**Tests** (real Postgres, `*_test` database): each row of the table above; adoption keeps existing
rows. Before deleting Alembic, compare a schema dump of an Alembic-built database with one of a
`sqlx`-built database. They must match apart from the two bookkeeping tables. `TestDatabase::fresh`
then uses the embedded migrator instead of `uv run alembic`.

## Step 2: settings

- `config.rs` takes over what `config.py` resolved: `DATABASE_URL` or the `POSTGRES_*` parts (with
  the password percent-encoded), and the defaults for everything `main.py` passed down.
- Load `.env` from the repository root (`dotenvy`); real environment variables win, as they do now.
- Keep `.env.example` as the list of keys. Drop the write-a-template-and-exit behaviour and
  `SETTINGS_FROM_ENV`.
- On the PC, move `backend/.env` to `.env` and `backend/credentials/` to `credentials/`. Update
  `.gitignore` and `.dockerignore` **before** moving them: both hold secrets, and neither should
  reach git or an image.

**Tests:** each default, both ways of naming the database, and a password with `@` and `/` in it.

## Step 3: image backup

- Port `backup-images` and `restore-images` to Rust on the existing S3 client.
- Keep the manifest format, so backups already on bamboo still restore.
- Keep the two protections the script has: refuse object keys that would write outside the output
  folder, and collapse repeated spaces in metadata (Neon rejects the signature otherwise).
- Restore's target stays explicit on the command line, never read from the app's settings.

**Tests:** a backup and restore between two local MinIO buckets keeps bytes, content type, metadata
and tags; a manifest written by the Python script restores; an unsafe key is refused.

## Step 4: deployment and tidy-up

- `compose.yaml`: `migrate` uses `recipe-box-api` with `command: ["recipe-api", "migrate"]`. Remove
  `SETTINGS_FROM_ENV`, the `infra` build context and `INFRA_DIR`.
- `Dockerfile.api` copies `migrations/` and `build.rs`. Delete `Dockerfile.tools`.
- `backup.sh` calls the new command.
- Delete `backend/`, `main.py` and `launcher.py`.
- `.githooks/pre-push`: drop the `backend/` block.
- Update `README.md`, `deploy/README.md`, `AGENTS.md`, `KIMI.md`, `CLAUDE.md` (drop
  `PYTHON_STANDARDS.md` and the SQLAlchemy and Pydantic sections) and the messages that say "and uv".

Comments in `backend-rust` that describe behaviour "as in Python" can stay. They refer to history.

## Step 5: switch over

The PC and bamboo share the live Neon database, so this is one short, deliberate step.

1. Make a Neon branch of `production` as a snapshot, and run `deploy/backup.sh`.
2. Compare a schema-only dump of Neon's `public` schema with that of an empty database after
   `recipe-api migrate` (on 2026-12-31 it matched the Alembic-built schema, leaving out the two
   bookkeeping tables). Resolve any difference before going on.
3. Rehearse: run `recipe-api migrate` against another Neon branch, and check the app's reads there.
4. Merge, then on bamboo `git pull` and `docker compose up -d --build`. `migrate` adopts the database.
5. Check: `_sqlx_migrations` has version 1, sign-in works, a recipe and its photos load, and
   `backup.sh` succeeds.

**Rollback:** leave `alembic_version` in place. The old commit still finds the database at `016`.
This stops being true once a `sqlx` migration 2 changes the schema, so drop that table in a later
migration, after the new setup has run for a while.

**Old backups:** a dump taken at 016 is adopted like Neon. An older one must be upgraded with Alembic
from `1a643b2` before the new code will accept it.

## Order

Steps 1 to 4 go on one branch, a commit per step, and can all be built and tested locally without
touching Neon. Only step 5 affects live data.
