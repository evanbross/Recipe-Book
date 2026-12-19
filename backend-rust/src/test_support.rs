//! A freshly migrated Postgres for tests that cross the database boundary.
//!
//! The schema belongs to Alembic (backend/alembic), so it is built the way production
//! builds it: by running the migrations against an empty database.

use std::path::Path;
use std::sync::Arc;
use std::process::Command;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::header::COOKIE;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::response::IntoResponse;
use http_body_util::BodyExt;
use serde_json::Value;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;

use crate::claude::ClaudeClient;
use crate::config::{ClaudeConfig, StorageConfig};
use crate::page_fetcher::PageFetcher;
use crate::storage::Storage;
use tokio::sync::{Mutex, MutexGuard};
use tower::ServiceExt;

/// Tests share one database and rebuild its schema, so they take turns.
static DATABASE_LOCK: Mutex<()> = Mutex::const_new(());

// ai: claude-sonnet-5-5 | 2026-12-17
pub struct TestDatabase {
    pub pool: PgPool,
    _turn: MutexGuard<'static, ()>,
}

impl TestDatabase {
    /// An empty `public` schema migrated to head. Reads `TEST_DATABASE_URL`, the same
    /// variable the Python suite honours, and refuses any database not named `*_test`
    /// because it drops the whole schema (the dev database is a hosted one with real data).
    pub async fn fresh() -> Self {
        let turn = DATABASE_LOCK.lock().await;
        let url = std::env::var("TEST_DATABASE_URL")
            .expect("set TEST_DATABASE_URL to a throwaway database whose name ends in _test");
        let name = url
            .split('?')
            .next()
            .and_then(|base| base.rsplit('/').next())
            .unwrap_or_default();
        assert!(
            name.to_ascii_lowercase().ends_with("_test"),
            "refusing to rebuild database {name:?}: TEST_DATABASE_URL must name a *_test database"
        );

        let pool = PgPoolOptions::new()
            .max_connections(4)
            .acquire_timeout(Duration::from_secs(5))
            .connect(&url)
            .await
            .expect("could not connect to TEST_DATABASE_URL");
        sqlx::raw_sql("DROP SCHEMA public CASCADE; CREATE SCHEMA public;")
            .execute(&pool)
            .await
            .expect("could not reset the public schema");

        let backend = Path::new(env!("CARGO_MANIFEST_DIR")).join("../backend");
        let status = Command::new("uv")
            .args(["run", "--frozen", "alembic", "upgrade", "head"])
            .current_dir(backend)
            // Process environment wins over backend/.env in the backend's Settings, so the
            // migrations run against the test database, never the one in .env.
            .env("DATABASE_URL", &url)
            .status()
            .expect("could not run `uv` (is it on PATH?)");
        assert!(status.success(), "alembic upgrade head failed");

        Self { pool, _turn: turn }
    }
}

// ai: claude-sonnet-5-5 | 2026-12-17
// Rows are inserted with plain SQL against the real schema, so a renamed or retyped column
// fails here. created_at is explicit because the Python models default it in code, not in
// the database.
impl TestDatabase {
    pub async fn household(&self, slug: &str) -> i32 {
        sqlx::query_scalar("INSERT INTO tenants (name, slug, created_at) VALUES ($1, $1, now()) RETURNING id")
            .bind(slug)
            .fetch_one(&self.pool)
            .await
            .expect("insert tenant")
    }

    /// A new user who belongs to the household.
    pub async fn member(&self, tenant_id: i32, email: &str) -> i32 {
        let user_id: i32 =
            sqlx::query_scalar("INSERT INTO users (email, created_at) VALUES ($1, now()) RETURNING id")
                .bind(email)
                .fetch_one(&self.pool)
                .await
                .expect("insert user");
        sqlx::query(
            "INSERT INTO tenant_memberships (tenant_id, user_id, role, created_at) \
             VALUES ($1, $2, 'member', now())",
        )
        .bind(tenant_id)
        .bind(user_id)
        .execute(&self.pool)
        .await
        .expect("insert membership");
        user_id
    }

    /// An existing user joins another household as a plain member.
    pub async fn add_membership(&self, tenant_id: i32, user_id: i32) {
        sqlx::query(
            "INSERT INTO tenant_memberships (tenant_id, user_id, role, created_at) \
             VALUES ($1, $2, 'member', now())",
        )
        .bind(tenant_id)
        .bind(user_id)
        .execute(&self.pool)
        .await
        .expect("insert membership");
    }

    /// A session for `token`, as the Python backend stores it (only the hash), expiring
    /// `expires_in_seconds` from now (negative: already expired).
    pub async fn session(&self, token: &str, user_id: i32, tenant_id: i32, expires_in_seconds: i64) {
        sqlx::query(
            "INSERT INTO user_sessions (token_hash, user_id, tenant_id, created_at, expires_at) \
             VALUES ($1, $2, $3, now(), now() + ($4::bigint * interval '1 second'))",
        )
        .bind(crate::auth::hash_session_token(token))
        .bind(user_id)
        .bind(tenant_id)
        .bind(expires_in_seconds)
        .execute(&self.pool)
        .await
        .expect("insert session");
    }

    pub async fn category(&self, tenant_id: i32, name: &str, slug: &str) -> i32 {
        sqlx::query_scalar(
            "INSERT INTO tag_categories (tenant_id, name, slug) VALUES ($1, $2, $3) RETURNING id",
        )
        .bind(tenant_id)
        .bind(name)
        .bind(slug)
        .fetch_one(&self.pool)
        .await
        .expect("insert tag category")
    }
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// One request through the real router, with an optional session cookie, `Origin` header and
/// JSON body; the response's status, headers and raw body.
pub async fn send_raw(
    app: &Router,
    method: Method,
    path: &str,
    session_token: Option<&str>,
    origin: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut request = Request::builder().method(method).uri(path);
    if let Some(token) = session_token {
        request = request.header(COOKIE, format!("theme=dark; recipe_session={token}"));
    }
    if let Some(origin) = origin {
        request = request.header("origin", origin);
    }
    let request = match body {
        Some(body) => request
            .header("content-type", "application/json")
            .body(Body::from(body.to_string())),
        None => request.body(Body::empty()),
    }
    .expect("build request");
    let response = app.clone().oneshot(request).await.expect("router is infallible");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.expect("read body").to_bytes();
    (status, headers, bytes.to_vec())
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// Like `send_raw`, with the body read as JSON (`Value::Null` if it isn't, e.g. a 204's).
pub async fn send(
    app: &Router,
    method: Method,
    path: &str,
    session_token: Option<&str>,
    origin: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let (status, _, bytes) = send_raw(app, method, path, session_token, origin, body).await;
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

// ai: claude-sonnet-5-5 | 2026-12-17
pub async fn get(app: &Router, path: &str, session_token: Option<&str>) -> (StatusCode, Value) {
    send(app, Method::GET, path, session_token, None, None).await
}

/// A signed-in member of a household who is the household's owner, with a session token.
pub struct SignedIn {
    pub tenant_id: i32,
    pub user_id: i32,
    pub token: String,
}

impl TestDatabase {
    /// A household with one signed-in member (`owner` makes them its owner).
    pub async fn signed_in(&self, slug: &str, owner: bool) -> SignedIn {
        let tenant_id = self.household(slug).await;
        let user_id = self.member(tenant_id, &format!("{slug}@example.com")).await;
        if owner {
            sqlx::query("UPDATE tenant_memberships SET role = 'owner' WHERE tenant_id = $1 AND user_id = $2")
                .bind(tenant_id)
                .bind(user_id)
                .execute(&self.pool)
                .await
                .expect("make owner");
        }
        let token = format!("{slug}-token");
        self.session(&token, user_id, tenant_id, 3600).await;
        SignedIn { tenant_id, user_id, token }
    }

    pub async fn tag(&self, tenant_id: i32, category_id: Option<i32>, name: &str, slug: &str) -> i32 {
        sqlx::query_scalar(
            "INSERT INTO tags (tenant_id, name, slug, category_id) VALUES ($1, $2, $3, $4) RETURNING id",
        )
        .bind(tenant_id)
        .bind(name)
        .bind(slug)
        .bind(category_id)
        .fetch_one(&self.pool)
        .await
        .expect("insert tag")
    }

    pub async fn watched_site(&self, tenant_id: i32, name: &str, url: &str) -> i32 {
        sqlx::query_scalar(
            "INSERT INTO watched_sites (tenant_id, name, url, check_every_days, created_at) \
             VALUES ($1, $2, $3, 7, now() AT TIME ZONE 'UTC') RETURNING id",
        )
        .bind(tenant_id)
        .bind(name)
        .bind(url)
        .fetch_one(&self.pool)
        .await
        .expect("insert watched site")
    }

    /// A recipe with the given title and ingredients; `tag_ids` are linked to it.
    pub async fn recipe(&self, tenant_id: i32, title: &str, ingredients: Option<&str>, tag_ids: &[i32]) -> i32 {
        let recipe_id: i32 = sqlx::query_scalar(
            "INSERT INTO recipes (tenant_id, title, ingredients, source_type, image_pending, created_at, updated_at) \
             VALUES ($1, $2, $3, 'manual', false, now() AT TIME ZONE 'UTC', now() AT TIME ZONE 'UTC') RETURNING id",
        )
        .bind(tenant_id)
        .bind(title)
        .bind(ingredients)
        .fetch_one(&self.pool)
        .await
        .expect("insert recipe");
        for tag_id in tag_ids {
            sqlx::query("INSERT INTO recipe_tags (recipe_id, tag_id) VALUES ($1, $2)")
                .bind(recipe_id)
                .bind(tag_id)
                .execute(&self.pool)
                .await
                .expect("link tag");
        }
        recipe_id
    }

    /// The state `app()` is built from, for tests that change part of it (the config, the
    /// Google client) before building the router with `crate::app::router`.
    pub fn state(&self) -> crate::app::AppState {
        crate::app::AppState::for_tests(self.pool.clone(), unreachable_storage(), unreachable_claude(), PageFetcher::new())
    }

    /// The router with image storage pointed at nothing: any call that reaches it fails
    /// fast (connection refused), which is what the "storage is down" tests want.
    pub fn app(&self) -> Router {
        self.app_with(unreachable_storage(), unreachable_claude())
    }

    pub fn app_with_storage(&self, storage: Storage) -> Router {
        self.app_with(storage, unreachable_claude())
    }

    /// The router with Claude pointed at `claude` (usually `fake_api`'s stand-in).
    pub fn app_with_claude(&self, claude: ClaudeClient) -> Router {
        self.app_with(unreachable_storage(), claude)
    }

    /// The router with storage on a test bucket and `fetcher` allowed to reach a stand-in
    /// web server (see `PageFetcher::for_tests`).
    pub fn app_with_fetcher(&self, storage: Storage, fetcher: PageFetcher) -> Router {
        self.app_with_all(storage, unreachable_claude(), fetcher)
    }

    /// The router with every outside dependency chosen by the test.
    pub fn app_with_all(&self, storage: Storage, claude: ClaudeClient, fetcher: PageFetcher) -> Router {
        crate::app::router(crate::app::AppState::for_tests(self.pool.clone(), storage, claude, fetcher))
    }

    fn app_with(&self, storage: Storage, claude: ClaudeClient) -> Router {
        crate::app::router(crate::app::AppState::for_tests(self.pool.clone(), storage, claude, PageFetcher::new()))
    }
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// A throwaway bucket on the local dev MinIO, so tests never touch the app's own bucket.
/// Reads `TEST_MINIO_ENDPOINT`, `TEST_MINIO_ACCESS_KEY` and `TEST_MINIO_SECRET_KEY`, and
/// refuses an endpoint that isn't this machine. Call `cleanup` at the end of the test; a
/// test that panics first leaves its `rbx-test-*` bucket behind, which is harmless.
pub struct TestStorage {
    pub storage: Storage,
}

impl TestStorage {
    pub async fn fresh() -> Self {
        let var = |name: &str| {
            std::env::var(name).unwrap_or_else(|_| panic!("set {name} to run the storage contract tests"))
        };
        let endpoint = var("TEST_MINIO_ENDPOINT");
        assert!(
            ["//localhost:", "//127.0.0.1:"].iter().any(|local| endpoint.contains(local)),
            "refusing to create test buckets on {endpoint}: TEST_MINIO_ENDPOINT must be this machine"
        );
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let bucket = format!("rbx-test-{}-{nanos}", std::process::id());
        let storage = Storage::new(&StorageConfig {
            endpoint,
            access_key: var("TEST_MINIO_ACCESS_KEY"),
            secret_key: var("TEST_MINIO_SECRET_KEY"),
            bucket,
        });
        storage.client().create_bucket().bucket(storage.bucket()).send().await.expect("create test bucket");
        Self { storage }
    }

    pub async fn put(&self, key: &str, bytes: &[u8], content_type: &str) {
        self.storage
            .client()
            .put_object()
            .bucket(self.storage.bucket())
            .key(key)
            .content_type(content_type)
            .body(bytes.to_vec().into())
            .send()
            .await
            .expect("put test object");
    }

    /// Every key in the bucket.
    pub async fn keys(&self) -> Vec<String> {
        let listed =
            self.storage.client().list_objects_v2().bucket(self.storage.bucket()).send().await.expect("list test bucket");
        listed.contents().iter().filter_map(|object| object.key().map(str::to_owned)).collect()
    }

    pub async fn exists(&self, key: &str) -> bool {
        self.storage.client().head_object().bucket(self.storage.bucket()).key(key).send().await.is_ok()
    }

    /// Empties and removes the bucket.
    pub async fn cleanup(self) {
        let client = self.storage.client();
        let listed = client.list_objects_v2().bucket(self.storage.bucket()).send().await.expect("list test bucket");
        for object in listed.contents() {
            if let Some(key) = object.key() {
                client.delete_object().bucket(self.storage.bucket()).key(key).send().await.expect("delete object");
            }
        }
        client.delete_bucket().bucket(self.storage.bucket()).send().await.expect("delete test bucket");
    }
}

pub fn unreachable_storage() -> Storage {
    Storage::new(&StorageConfig {
        endpoint: "http://127.0.0.1:1".to_owned(),
        access_key: "unused".to_owned(),
        secret_key: "unused".to_owned(),
        bucket: "unused".to_owned(),
    })
}

fn unreachable_claude() -> ClaudeClient {
    claude_at("http://127.0.0.1:1")
}

/// A Claude client pointed at `base_url`, with a made-up key and model.
pub fn claude_at(base_url: &str) -> ClaudeClient {
    ClaudeClient::new(&ClaudeConfig {
        api_key: "sk-test".to_owned(),
        model: "claude-test-model".to_owned(),
        base_url: base_url.to_owned(),
    })
    .expect("build claude client")
}

/// Every request a `fake_api` received: its headers and JSON body.
pub type Seen = Arc<std::sync::Mutex<Vec<(axum::http::HeaderMap, Value)>>>;

/// The (status, body) answers a `fake_api` has left to give.
type Replies = Arc<std::sync::Mutex<Vec<(u16, Value)>>>;

// ai: claude-sonnet-5-5 | 2026-12-17
/// A stand-in for api.anthropic.com on a local port: answers with each of `replies`
/// (status, body) in turn, the last one repeating, and records every request. Returns its
/// base URL.
pub async fn fake_api(replies: Vec<(u16, Value)>) -> (String, Seen) {
    use axum::extract::State;
    use axum::routing::post;

    let seen: Seen = Arc::default();
    let queue = Arc::new(std::sync::Mutex::new(replies));
    let app = Router::new()
        .route(
            "/v1/messages",
            post(
                |State((seen, queue)): State<(Seen, Replies)>,
                 headers: axum::http::HeaderMap,
                 axum::Json(body): axum::Json<Value>| async move {
                    seen.lock().unwrap().push((headers, body));
                    let mut queue = queue.lock().unwrap();
                    let (status, reply) = if queue.len() > 1 { queue.remove(0) } else { queue[0].clone() };
                    (StatusCode::from_u16(status).unwrap(), axum::Json(reply))
                },
            ),
        )
        .with_state((seen.clone(), queue));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}"), seen)
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// Serves `routes` on a free loopback port, standing in for a website; returns the port.
pub async fn serve(routes: Router) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    port
}

/// An encoded image of `width` x `height` in `format`.
pub fn encoded_image(width: u32, height: u32, format: image::ImageFormat) -> Vec<u8> {
    use image::{DynamicImage, Rgba, RgbaImage};

    let canvas = DynamicImage::ImageRgba8(RgbaImage::from_pixel(width, height, Rgba([200, 80, 40, 255])));
    let canvas = if format == image::ImageFormat::Jpeg { DynamicImage::ImageRgb8(canvas.to_rgb8()) } else { canvas };
    let mut out = std::io::Cursor::new(Vec::new());
    canvas.write_to(&mut out, format).unwrap();
    out.into_inner()
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// One page of a stand-in website.
pub struct StaticPage {
    pub path: &'static str,
    pub status: u16,
    pub content_type: &'static str,
    pub body: Vec<u8>,
}

impl StaticPage {
    pub fn ok(path: &'static str, content_type: &'static str, body: impl Into<Vec<u8>>) -> Self {
        Self { path, status: 200, content_type, body: body.into() }
    }

    pub fn status(path: &'static str, status: u16) -> Self {
        Self { path, status, content_type: "text/plain", body: Vec::new() }
    }
}

/// The paths a stand-in site was asked for, in order.
pub type Requested = Arc<std::sync::Mutex<Vec<String>>>;

/// Serves `pages` on a free loopback port (anything else is a 404) and records every path
/// requested. Returns the port.
pub async fn serve_pages(pages: Vec<StaticPage>) -> (u16, Requested) {
    let requested: Requested = Arc::default();
    let table = Arc::new(pages);
    let app = Router::new().fallback({
        let requested = requested.clone();
        move |uri: axum::http::Uri| {
            let (requested, table) = (requested.clone(), table.clone());
            async move {
                requested.lock().unwrap().push(uri.path().to_owned());
                let Some(page) = table.iter().find(|page| page.path == uri.path()) else {
                    return StatusCode::NOT_FOUND.into_response();
                };
                let mut reply = axum::response::Response::new(Body::from(page.body.clone()));
                *reply.status_mut() = StatusCode::from_u16(page.status).unwrap();
                reply.headers_mut().insert("content-type", page.content_type.parse().unwrap());
                reply
            }
        }
    });
    (serve(app).await, requested)
}

/// A multipart form part: field name, optionally (filename, content type), and the bytes.
pub type FormPart<'a> = (&'a str, Option<(&'a str, &'a str)>, &'a [u8]);

// ai: claude-sonnet-5-5 | 2026-12-18
/// POSTs a multipart form through the real router.
pub async fn send_form(app: &Router, path: &str, session_token: Option<&str>, parts: &[FormPart<'_>]) -> (StatusCode, Value) {
    const BOUNDARY: &str = "----recipe-box-test-boundary";
    let mut body = Vec::new();
    for (name, file, bytes) in parts {
        body.extend_from_slice(format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"").as_bytes());
        if let Some((filename, content_type)) = file {
            body.extend_from_slice(format!("; filename=\"{filename}\"\r\nContent-Type: {content_type}").as_bytes());
        }
        body.extend_from_slice(b"\r\n\r\n");
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    let mut request = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header("content-type", format!("multipart/form-data; boundary={BOUNDARY}"));
    if let Some(token) = session_token {
        request = request.header(COOKIE, format!("recipe_session={token}"));
    }
    let response = app.clone().oneshot(request.body(Body::from(body)).expect("build request")).await.expect("router is infallible");
    let status = response.status();
    let bytes = response.into_body().collect().await.expect("read body").to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

// ai: claude-sonnet-5-5 | 2026-12-19
/// Runs `script` in the Python backend's own environment (`uv run --frozen python`), with the
/// app's settings stubbed so its modules import without a database, and returns the JSON the
/// script's last line prints. `input` reaches it as `json.load(sys.stdin)`. `None` when `uv`
/// isn't installed (the caller skips); a script that fails is a test failure, not a skip.
pub fn ask_python(script: &str, input: &Value) -> Option<Value> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let backend = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../backend");
    // `-I` ignores the working directory, so the backend's `app` package is put on the path.
    let program = format!("import sys, json; sys.path.insert(0, '.')\n{script}");
    let mut child = Command::new("uv")
        .args(["run", "--frozen", "python", "-I", "-c", &program])
        .current_dir(backend)
        .env("DATABASE_URL", "postgresql://u:p@localhost:1/x")
        .env("MINIO_ENDPOINT", "http://localhost:1")
        .env("MINIO_ACCESS_KEY", "a")
        .env("MINIO_SECRET_KEY", "b")
        .env("MINIO_BUCKET_NAME", "c")
        .env("ANTHROPIC_API_KEY", "k")
        .env("SECRET_KEY", "s")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    child.stdin.take().expect("piped stdin").write_all(input.to_string().as_bytes()).expect("send the input");
    let output = child.wait_with_output().expect("wait for python");
    assert!(output.status.success(), "python failed: {}", String::from_utf8_lossy(&output.stderr));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let last = stdout.lines().last().unwrap_or_default();
    Some(serde_json::from_str(last).unwrap_or_else(|error| panic!("python printed no JSON ({error}): {stdout}")))
}
