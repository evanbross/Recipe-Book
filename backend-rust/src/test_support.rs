//! A freshly migrated Postgres for tests that cross the database boundary.
//!
//! The schema belongs to Alembic (backend/alembic), so it is built the way production
//! builds it: by running the migrations against an empty database.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::header::COOKIE;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::Value;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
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

    pub async fn remove_member(&self, tenant_id: i32, user_id: i32) {
        sqlx::query("DELETE FROM tenant_memberships WHERE tenant_id = $1 AND user_id = $2")
            .bind(tenant_id)
            .bind(user_id)
            .execute(&self.pool)
            .await
            .expect("delete membership");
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
/// One request through the real router, with an optional session cookie.
pub async fn get(app: &Router, path: &str, session_token: Option<&str>) -> (StatusCode, Value) {
    let mut request = Request::builder().uri(path);
    if let Some(token) = session_token {
        request = request.header(COOKIE, format!("theme=dark; recipe_session={token}"));
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::empty()).expect("build request"))
        .await
        .expect("router is infallible");
    let status = response.status();
    let bytes = response.into_body().collect().await.expect("read body").to_bytes();
    (status, serde_json::from_slice(&bytes).expect("JSON body"))
}
