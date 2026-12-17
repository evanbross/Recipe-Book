use axum::Json;
use axum::extract::State;
use serde::Serialize;
use sqlx::PgPool;

use crate::app::AppState;
use crate::auth::{AuthContext, TenantId};
use crate::error::ApiError;

// ai: claude-sonnet-5-5 | 2026-12-17
/// Same fields, names and order as `TagCategoryOut` in backend/app/schemas.py.
#[derive(Debug, Serialize)]
pub struct TagCategoryOut {
    id: i32,
    name: String,
    slug: String,
}

// ai: claude-sonnet-5-5 | 2026-12-17
pub struct TagCategoryRepository<'a> {
    pool: &'a PgPool,
}

impl<'a> TagCategoryRepository<'a> {
    pub fn new(pool: &'a PgPool) -> Self {
        Self { pool }
    }

    /// The household's categories, by name. `ORDER BY name` runs in the database exactly as
    /// the Python backend's does, so both order by the same collation.
    pub async fn list(&self, tenant: TenantId) -> Result<Vec<TagCategoryOut>, sqlx::Error> {
        let rows: Vec<(i32, String, String)> = sqlx::query_as(
            "SELECT id, name, slug FROM tag_categories WHERE tenant_id = $1 ORDER BY name",
        )
        .bind(tenant.0)
        .fetch_all(self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(id, name, slug)| TagCategoryOut { id, name, slug })
            .collect())
    }
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// `GET /tags/categories` (reached as `/api/tags/categories` through Caddy).
pub async fn list_categories(
    State(state): State<AppState>,
    auth: AuthContext,
) -> Result<Json<Vec<TagCategoryOut>>, ApiError> {
    let categories = TagCategoryRepository::new(&state.pool)
        .list(auth.tenant_id)
        .await?;
    Ok(Json(categories))
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use serde_json::json;

    use crate::app::{AppState, router};
    use crate::test_support::{TestDatabase, get};

    // These cross the database boundary: they run the real SQL against a schema built by
    // Alembic. Run with `TEST_DATABASE_URL=<a *_test database> cargo test -- --ignored`.

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn lists_only_the_signed_in_households_categories_ordered_by_name() {
        let database = TestDatabase::fresh().await;
        let ours = database.household("ours").await;
        let theirs = database.household("theirs").await;
        let user = database.member(ours, "me@example.com").await;
        database.session("good-token", user, ours, 3600).await;
        let course = database.category(ours, "Course", "course").await;
        let cuisine = database.category(ours, "Cuisine", "cuisine").await;
        database.category(theirs, "Diet", "diet").await;
        let app = router(AppState { pool: database.pool.clone() });

        let (status, body) = get(&app, "/tags/categories", Some("good-token")).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!([
                {"id": course, "name": "Course", "slug": "course"},
                {"id": cuisine, "name": "Cuisine", "slug": "cuisine"},
            ])
        );
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn refuses_requests_without_a_live_session_of_a_current_member() {
        let database = TestDatabase::fresh().await;
        let household = database.household("home").await;
        let user = database.member(household, "me@example.com").await;
        let removed = database.member(household, "gone@example.com").await;
        database.category(household, "Course", "course").await;
        database.session("expired-token", user, household, -60).await;
        database.session("removed-token", removed, household, 3600).await;
        database.remove_member(household, removed).await;
        let app = router(AppState { pool: database.pool.clone() });

        for token in [None, Some("unknown-token"), Some("expired-token"), Some("removed-token")] {
            let (status, body) = get(&app, "/tags/categories", token).await;

            assert_eq!(status, StatusCode::UNAUTHORIZED, "token {token:?}");
            assert_eq!(body, json!({"detail": "Not signed in."}), "token {token:?}");
        }
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn health_needs_no_session() {
        let database = TestDatabase::fresh().await;
        let app = router(AppState { pool: database.pool.clone() });

        let (status, body) = get(&app, "/health", None).await;

        assert_eq!((status, body), (StatusCode::OK, json!({"status": "ok"})));
    }
}
