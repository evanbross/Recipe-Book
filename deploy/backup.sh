#!/usr/bin/env bash
# Backs up the database and the recipe images into deploy/backups/<UTC timestamp>/, and keeps
# the newest BACKUP_KEEP of them (default 14). Run it from anywhere; schedule it with cron:
#   30 3 * * *  /path/to/recipe-box/deploy/backup.sh >> /var/log/recipe-box-backup.log 2>&1
#
# This is a copy on the SAME machine: it protects against a bad migration or a deleted recipe,
# not against the disk dying. Copy deploy/backups somewhere else too (see README.md).
set -euo pipefail

# Git Bash on Windows rewrites arguments that look like Unix paths (/out/images) before docker
# sees them. Harmless everywhere else.
export MSYS_NO_PATHCONV=1

cd "$(dirname "$0")"
keep="${BACKUP_KEEP:-14}"
stamp="$(date -u +%Y%m%dT%H%M%SZ)"
dir="backups/$stamp"
# ai: claude-sonnet-5-6 | 2026-12-31
# The newest complete backup: images unchanged since then are hard-linked, not downloaded again.
previous="$(ls -1d backups/*/images/manifest.json 2>/dev/null | sort | tail -n1 || true)"
mkdir -p "$dir"

# Remove the half-written folder if anything below fails, so a broken backup is never kept
# looking like a good one.
trap 'status=$?; if [ "$status" -ne 0 ]; then rm -rf "$dir"; echo "backup failed ($status); removed $dir" >&2; fi' EXIT

# Custom format: compressed, and pg_restore can restore all or part of it.
# An external database (DATABASE_URL in .env) is dumped with a client at least as new as it.
url="$(sed -n "s/^DATABASE_URL=//p" .env | tr -d "'\r")"
if [ -n "$url" ]; then
  URL="$url" docker run --rm -e URL postgres:18-alpine@sha256:8b91ad9fee480dd9c050dd82285299bd6922db2a7cf19afb00fdb936ec561ce5 \
    sh -c 'pg_dump "$URL" --schema=public --format=custom' > "$dir/database.dump"
else
  docker compose exec -T postgres sh -c 'pg_dump -U "$POSTGRES_USER" -d "$POSTGRES_DB" --format=custom' > "$dir/database.dump"
fi
if [ ! -s "$dir/database.dump" ]; then
  echo "the database dump is empty" >&2
  exit 1
fi

# Every image with its content type, metadata and tags, in a form any S3 store can take back.
# All of backups/ is one mount, because a hard link can't cross two.
docker compose run --rm -T --no-deps --user "$(id -u):$(id -g)" -v "./backups:/backups" \
  migrate recipe-api backup-images --out "/$dir/images" ${previous:+--previous "/${previous%/manifest.json}"}

# Newest first; everything past the first $keep goes.
ls -1d backups/*/ | sort -r | tail -n +"$((keep + 1))" | xargs -r rm -rf

echo "backup written to deploy/$dir (all backups together: $(du -sh backups | cut -f1))"
