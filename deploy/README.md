<!--
  Copyright (c) 2026 ZombieTech LLC. All rights reserved.

  SPDX-License-Identifier: PolyForm-Strict-1.0.0
  See LICENSE in the project root for the full terms.

  Licensing inquiries: license@zombietech.biz
-->

# Self-hosting Recipe Box

Runs the app on one machine (a home server, say) with Docker Compose, so you can reach it from
your phone and laptop. Five containers: Postgres, MinIO (recipe images), the migrations (a one-off),
the Rust API and a web container (the React app plus the proxy that sends `/api` to the API).

The migrations and the image backup are commands of the API's own binary, `recipe-api`.

## What was tested

Built and run end to end on Docker 29: all images build, the migrations run on an empty database,
the API starts, the web container serves the app and proxies `/api`, a password sign-up (with the
verification email) signs in with an HttpOnly session cookie, recipes and notes save and survive a
restart, `docker stop` ends the API in about a second, and `backup.sh` writes a database dump and the
image manifest. A backup was also restored into an emptied stack (Docker 29 on Windows): the account,
password, recipe, notes, tag and images all came back. It also runs on the Lenovo (Ubuntu 24.04), served by
Tailscale on port 8443, where the same restore worked. Google sign-in and Gmail work there against real
Google. Since the migrations and image backup moved into `recipe-api` (2026-12-31), the stack was built and
started again on an empty database, and an image was backed up and restored into a new bucket. On the Lenovo,
`migrate` took over the live database and two backups in a row ran, the second reusing every image from the
first. A database restore has not been repeated since that change. **Not tested**: Cloudflare Tunnel.

## Set up

1. Install Docker Engine with the Compose plugin on the server.
2. Clone this repository. It builds on its own.
3. In `deploy/`, copy `.env.example` to `.env` and fill in the required values. Generate each password
   or key with `openssl rand -hex 24` (hex keeps them safe inside the database URL).
4. `docker compose up -d --build`. The first build compiles the Rust API in release mode, which takes
   a while on a small machine; later builds reuse the cached dependencies.
5. `docker compose ps` should show `postgres` (with `COMPOSE_PROFILES=local-db`), `minio`, `api` (healthy) and `web` running. `migrate`,
   `minio-init` and `minio-perms` run once and exit with status 0.

The app is then at `http://localhost:8080` on that machine. It is bound to the machine itself on
purpose (`WEB_BIND=127.0.0.1`), so nothing else on your network can reach it until you decide how.

## Reaching it from your phone: Tailscale

Tailscale makes the server and your devices one private network, with no open ports on your router,
and can give the app a real HTTPS address, which passkeys and secure cookies need.

1. Install Tailscale on the server and on each phone and laptop; sign in to the same account.
2. In the Tailscale admin console, turn on **MagicDNS** and **HTTPS certificates**.
3. On the server: `sudo tailscale serve --bg 8080`. It prints the address, like
   `https://lenovo.your-tailnet.ts.net`.
   Check `tailscale serve status` first: if another app already has that address, this command replaces
   it. Use `sudo tailscale serve --bg --https=8443 8080` instead, and the address ends in `:8443`.
4. Put exactly that address in `.env` as `APP_PUBLIC_URL` (no trailing slash), then
   `docker compose up -d`. The API only accepts writes from that origin, so a mismatch shows up as
   "Request from an untrusted origin."

Later, to open it to people outside your tailnet, add a Cloudflare Tunnel (a `cloudflared` container
pointing at `http://web:80`), set `APP_PUBLIC_URL` to its public address, and put Cloudflare Access in
front of it. Don't expose the app directly without something like that.

## Signing in

- Put your email in `AUTH_ALLOWED_EMAILS`, and in `AUTH_ADMIN_EMAILS` to be an administrator.
- **Password sign-up needs outgoing email** to send the verification link, so fill in the `SMTP_*`
  settings in `.env` first (any provider's SMTP relay will do), or set them as an admin in the app once
  you can sign in another way.
- **Passkeys** work once the app is on its HTTPS address.
- **Google sign-in and connecting Gmail from your phone or laptop** need a *Web application* OAuth client
  (below). A *Desktop* client, like the one local development uses, sends the browser back to
  `http://localhost:8001`, which on your phone is the phone.

### Google sign-in and Gmail

Do this once `APP_PUBLIC_URL` is your HTTPS address.

1. In Google Cloud Console, under **APIs & Services → Credentials**, create an **OAuth client ID** of type
   **Web application**.
2. Add both of these as **Authorized redirect URIs**, using your own `APP_PUBLIC_URL`:
   ```
   https://lenovo.your-tailnet.ts.net/api/auth/callback
   https://lenovo.your-tailnet.ts.net/api/email/auth/callback
   ```
3. Download the client's JSON file, save it as `google_credentials.json` and copy it into the API's volume:
   `docker compose cp google_credentials.json api:/data/credentials/`. The API reads it on each use, so no
   restart is needed.
4. For Gmail, the Google Cloud project needs the Gmail API enabled, and while the consent screen is in
   *Testing* your address must be listed as a test user. Google expires a testing app's refresh tokens after
   seven days, so publish the app if you don't want to reconnect every week.

Keep the Desktop file in `credentials/`, at the repository root, for local development.

## Using a database elsewhere, shared with another machine

Set `DATABASE_URL` in `deploy/.env` to use a hosted Postgres such as Neon, and remove `COMPOSE_PROFILES=local-db`
so the bundled one isn't started (`docker compose --profile local-db rm -sf postgres` removes a running one and
keeps its data).
`backup.sh` dumps whichever is in use. To restore, run `pg_restore --no-owner -d "$DATABASE_URL"` with a
client at least as new as the server.

The database only records where each image is, so another machine sharing it must share this image store too.
Publish it to your tailnet with `tailscale serve --bg --tcp=9100 tcp://127.0.0.1:9100`, then give the other
machine's `.env` `MINIO_ENDPOINT=http://<this machine>.<tailnet>.ts.net:9100` and the `MINIO_ACCESS_KEY`,
`MINIO_SECRET_KEY` and `SECRET_KEY` from `deploy/.env`.

## Keeping images in Neon Object Storage

Create a private bucket called `recipe-images` and a credential with both storage scopes:

```
neon buckets create recipe-images --project-id <project> --branch <branch>
neon credentials create --project-id <project> --branch <branch> --scope storage:read --scope storage:write
```

Copy the existing images across (`recipe-api backup-images`, then `restore-images` with the new store's details),
then set `IMAGE_STORE_ENDPOINT`, `IMAGE_STORE_ACCESS_KEY` (the credential's `token_id`) and
`IMAGE_STORE_SECRET_KEY` (its `s3_secret_access_key`) in `deploy/.env` and run `docker compose up -d`.
A machine sharing the database puts the same three values in the `MINIO_*` settings of its `.env`.
`backup.sh` backs up whichever store is in use. The bundled MinIO still runs, holding whatever it had
before the switch; images added afterwards are only in Neon.

## Updating

If `.env` has no `DATABASE_URL` and was made before the `local-db` profile, add `COMPOSE_PROFILES=local-db` to it.

```
git pull
docker compose up -d --build
```

The `migrate` container runs every new database migration before the API starts, and the API will not
start if a migration fails.

A database that Alembic built (before the schema moved to `sqlx`) is taken over as it stands if it is at
revision 016. An older one, or an older dump, has to be upgraded with Alembic from commit `1a643b2` first.

## Importing a website

Add Recipe -> Bulk Import -> Import a site. A bare site address imports the whole site (from its
sitemap, or by following links); a longer address imports that section only. A run stops after the
number of recipes you choose (50 by default), and Resume carries on from the pages still unchecked.
A progress bar along the bottom of the window shows the run, with a Stop button.

The importer stays on the one site, obeys its `robots.txt` and waits a few seconds between requests.
It takes only pages that publish complete recipe data, so reading them costs no Claude calls, and
they wait in the review queue until you keep them. A run continues if you close the browser, but not
if the `api` container restarts; press Resume afterwards.

## Restoring missing steps

Recipes saved from pages that group their steps into sections once kept only the section names.
This reads those pages again and restores the steps; text you have edited is left alone. Name a
host to limit it to one site.

```bash
docker compose exec api recipe-api repair-instructions thewoksoflife.com
```

## Categories

New recipes are sorted into your tags by Claude (every tag except the ones under **Source**), which is a
small paid call per recipe. To categorize recipes that are already in the book, run this once; a household
with no tags of its own first gets a starter set (Chicken, Beef, Pork, Soup, Stew and so on):

```
docker compose exec api recipe-api categorize
```

It skips recipes that already have a category, so it is safe to run again.

After adding tags of your own, offer just those to every recipe, including ones already categorized:

```
docker compose exec api recipe-api categorize --tags "Asian,Smoked Meats"
```

This only adds the named tags, one paid call per recipe that doesn't have all of them yet.

## Backups

`./backup.sh` writes `backups/<UTC time>/` holding `database.dump` (Postgres custom format) and
`images/` (every recipe image with its metadata, via `recipe-api backup-images`), and keeps the
newest 14 (`BACKUP_KEEP`). Each folder holds every image, but one unchanged since the backup before is a
hard link to the same file, so only new images are downloaded and take space. It also means the backups
share one copy of each image; copy them elsewhere with `rsync -H` to keep it that way. Schedule it, for example daily at 03:30:

```
30 3 * * *  /path/to/recipe-box/deploy/backup.sh >> /var/log/recipe-box-backup.log 2>&1
```

**These are on the same disk as the data.** They guard against a bad update or a deleted recipe, not a
failed disk, so also copy `backups/` to another machine (`rsync`, a USB drive, a cloud bucket). The
database is the part you can't recreate; the images are recipes you can re-capture.

### Restoring

A backup holds the database and the images only. Keep a copy of `deploy/.env` somewhere safe too: without
the same `SECRET_KEY`, settings stored encrypted in the database (the SMTP password) can't be read. The
Gmail token and Google OAuth file (volume `appdata`) are not backed up either; after losing them, add the
OAuth file again and reconnect Gmail.

With `.env` in place, start the stack (`docker compose up -d`), then run both commands from `deploy/`,
replacing `<time>` with the backup's folder name. The first replaces the database, the second puts the
images back:

```
docker compose exec -T postgres pg_restore -U recipe_user -d recipe_db --clean --if-exists < backups/<time>/database.dump

docker compose run --rm -T --no-deps -v "./backups/<time>/images:/in:ro" migrate sh -c 'recipe-api restore-images --manifest /in --endpoint "$MINIO_ENDPOINT" --access-key "$MINIO_ACCESS_KEY" --secret-key "$MINIO_SECRET_KEY" --bucket "$MINIO_BUCKET_NAME"'
```

In Git Bash on Windows, run `export MSYS_NO_PATHCONV=1` first, so `/in` isn't rewritten.

## What lives where

| Thing | Where |
| --- | --- |
| Database | volume `pgdata` |
| Recipe images | volume `miniodata`, or the store `IMAGE_STORE_*` names (private either way; the API serves them to signed-in households only) |
| Gmail token, Google OAuth file | volume `appdata`, at `/data/credentials` |
| Secrets | `deploy/.env`, which git ignores |

Only two ports are published, both on the server's loopback: `8080` (the app) and `8001` (the API, which
only a Desktop OAuth client's redirect needs). Postgres and MinIO are reachable only from the other containers.

`docker compose down` keeps your data; `docker compose down -v` deletes it.

## Known limits

- MinIO's own image is no longer published, so this uses the same frozen community mirror as the dev
  setup (pinned by digest). It works, but it gets no updates. The app talks plain S3, so it can move to
  another S3 store later.
- Keep an eye on `ANTHROPIC_API_KEY` spend: every capture, scan and tag suggestion is a paid call.
