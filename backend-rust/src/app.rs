use axum::routing::get;
use axum::{Json, Router};
use serde::Serialize;
use sqlx::PgPool;

use crate::tags;

// ai: claude-sonnet-5-5 | 2026-12-17
/// Shared by every handler. Cloning is cheap: `PgPool` is a handle to one shared pool.
#[derive(Clone)]
pub struct AppState {
    pub pool: PgPool,
}

// ai: gpt-6 | 2026-12-14
#[derive(Serialize)]
struct Health {
    status: &'static str,
}

// ai: gpt-6 | 2026-12-14
async fn health() -> Json<Health> {
    Json(Health { status: "ok" })
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// Every route. Paths are the backend's own: Caddy strips `/api` before forwarding.
/// A route is public unless its handler takes an `AuthContext`; add new ones the same
/// way the Python `main.py` does, deliberately, since `/health` is the only public one.
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/tags/categories", get(tags::list_categories))
        .with_state(state)
}
