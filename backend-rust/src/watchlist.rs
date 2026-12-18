use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use chrono::NaiveDateTime;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use crate::app::AppState;
use crate::auth::{AuthContext, TenantId};
use crate::error::{ApiError, FieldIssue};
use crate::extract::{ValidJson, ValidPath};
use crate::wire::{naive_timestamp, naive_timestamp_option};

/// `WatchedSiteCreate.check_every_days` default.
const DEFAULT_CHECK_EVERY_DAYS: i32 = 7;

// ai: claude-sonnet-5-5 | 2026-12-17
/// Same fields, names and order as `WatchedSiteOut` in backend/app/schemas.py.
#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct WatchedSiteOut {
    id: i32,
    name: String,
    url: String,
    check_every_days: i32,
    #[serde(serialize_with = "naive_timestamp_option")]
    last_visited_at: Option<NaiveDateTime>,
    #[serde(serialize_with = "naive_timestamp")]
    created_at: NaiveDateTime,
    due: bool,
}

// Macros so the SQL stays a `&'static str` (see tags.rs). `due` is computed here, once: a
// site is due when never visited, or when its interval has elapsed (`WatchedSiteOut.due`).
// The naive timestamps hold UTC, so they are compared with UTC "now".
macro_rules! site_columns {
    () => {
        "id, name, url, check_every_days, last_visited_at, created_at, \
         (last_visited_at IS NULL OR extract(epoch FROM ((now() AT TIME ZONE 'UTC') - last_visited_at)) \
          >= check_every_days * 86400) AS due"
    };
}

// ai: claude-sonnet-5-5 | 2026-12-17
pub struct WatchedSiteRepository<'a> {
    pool: &'a PgPool,
}

impl<'a> WatchedSiteRepository<'a> {
    pub fn new(pool: &'a PgPool) -> Self {
        Self { pool }
    }

    pub async fn list(&self, tenant: TenantId, only_due: bool) -> Result<Vec<WatchedSiteOut>, sqlx::Error> {
        // The due list's order isn't specified by the Python route (it reads in table
        // order); name order is what the full list uses and is the stable choice.
        let sites: Vec<WatchedSiteOut> = sqlx::query_as(concat!(
            "SELECT ", site_columns!(), " FROM watched_sites WHERE tenant_id = $1 ORDER BY name, id"
        ))
        .bind(tenant.0)
        .fetch_all(self.pool)
        .await?;
        Ok(if only_due { sites.into_iter().filter(|site| site.due).collect() } else { sites })
    }

    pub async fn create(
        &self,
        tenant: TenantId,
        name: &str,
        url: &str,
        check_every_days: i32,
    ) -> Result<WatchedSiteOut, sqlx::Error> {
        // `created_at` has a Python-side default only, so it is set here.
        sqlx::query_as(concat!(
            "INSERT INTO watched_sites (tenant_id, name, url, check_every_days, created_at) \
             VALUES ($1, $2, $3, $4, now() AT TIME ZONE 'UTC') RETURNING ", site_columns!()
        ))
        .bind(tenant.0)
        .bind(name)
        .bind(url)
        .bind(check_every_days)
        .fetch_one(self.pool)
        .await
    }

    /// Only the fields that are `Some` change. `None` if the household has no such site.
    pub async fn update(
        &self,
        tenant: TenantId,
        site_id: i32,
        name: Option<&str>,
        url: Option<&str>,
        check_every_days: Option<i32>,
    ) -> Result<Option<WatchedSiteOut>, sqlx::Error> {
        sqlx::query_as(concat!(
            "UPDATE watched_sites SET name = COALESCE($3, name), url = COALESCE($4, url), \
             check_every_days = COALESCE($5, check_every_days) \
             WHERE id = $1 AND tenant_id = $2 RETURNING ", site_columns!()
        ))
        .bind(site_id)
        .bind(tenant.0)
        .bind(name)
        .bind(url)
        .bind(check_every_days)
        .fetch_optional(self.pool)
        .await
    }

    pub async fn delete(&self, tenant: TenantId, site_id: i32) -> Result<bool, sqlx::Error> {
        let result = sqlx::query("DELETE FROM watched_sites WHERE id = $1 AND tenant_id = $2")
            .bind(site_id)
            .bind(tenant.0)
            .execute(self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Records a visit now, which restarts the interval. `None` if there is no such site.
    pub async fn mark_visited(&self, tenant: TenantId, site_id: i32) -> Result<Option<WatchedSiteOut>, sqlx::Error> {
        sqlx::query_as(concat!(
            "UPDATE watched_sites SET last_visited_at = now() AT TIME ZONE 'UTC' \
             WHERE id = $1 AND tenant_id = $2 RETURNING ", site_columns!()
        ))
        .bind(site_id)
        .bind(tenant.0)
        .fetch_optional(self.pool)
        .await
    }
}

fn check_every_days_at_least_one(days: i32) -> Result<i32, ApiError> {
    if days < 1 {
        return Err(ApiError::Validation(vec![FieldIssue::body_field(
            "check_every_days",
            "Input should be greater than or equal to 1",
        )]));
    }
    Ok(days)
}

fn site_not_found() -> ApiError {
    ApiError::not_found("Site not found.")
}

// ai: claude-sonnet-5-5 | 2026-12-17
pub async fn list_sites(
    State(state): State<AppState>,
    auth: AuthContext,
) -> Result<Json<Vec<WatchedSiteOut>>, ApiError> {
    Ok(Json(WatchedSiteRepository::new(&state.pool).list(auth.tenant_id, false).await?))
}

// ai: claude-sonnet-5-5 | 2026-12-17
pub async fn list_due_sites(
    State(state): State<AppState>,
    auth: AuthContext,
) -> Result<Json<Vec<WatchedSiteOut>>, ApiError> {
    Ok(Json(WatchedSiteRepository::new(&state.pool).list(auth.tenant_id, true).await?))
}

#[derive(Deserialize)]
pub struct WatchedSiteCreate {
    name: String,
    url: String,
    #[serde(default = "default_check_every_days")]
    check_every_days: i32,
}

fn default_check_every_days() -> i32 {
    DEFAULT_CHECK_EVERY_DAYS
}

// ai: claude-sonnet-5-5 | 2026-12-17
pub async fn create_site(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidJson(payload): ValidJson<WatchedSiteCreate>,
) -> Result<(StatusCode, Json<WatchedSiteOut>), ApiError> {
    let days = check_every_days_at_least_one(payload.check_every_days)?;
    let site = WatchedSiteRepository::new(&state.pool)
        .create(auth.tenant_id, &payload.name, &payload.url, days)
        .await?;
    Ok((StatusCode::CREATED, Json(site)))
}

/// A field that is missing or null is left as it is (`model_dump(exclude_none=True)`).
#[derive(Deserialize)]
pub struct WatchedSiteUpdate {
    name: Option<String>,
    url: Option<String>,
    check_every_days: Option<i32>,
}

// ai: claude-sonnet-5-5 | 2026-12-17
pub async fn update_site(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidPath(site_id): ValidPath<i32>,
    ValidJson(payload): ValidJson<WatchedSiteUpdate>,
) -> Result<Json<WatchedSiteOut>, ApiError> {
    let days = payload.check_every_days.map(check_every_days_at_least_one).transpose()?;
    WatchedSiteRepository::new(&state.pool)
        .update(auth.tenant_id, site_id, payload.name.as_deref(), payload.url.as_deref(), days)
        .await?
        .map(Json)
        .ok_or_else(site_not_found)
}

// ai: claude-sonnet-5-5 | 2026-12-17
pub async fn delete_site(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidPath(site_id): ValidPath<i32>,
) -> Result<StatusCode, ApiError> {
    if WatchedSiteRepository::new(&state.pool).delete(auth.tenant_id, site_id).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(site_not_found())
    }
}

// ai: claude-sonnet-5-5 | 2026-12-17
pub async fn mark_visited(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidPath(site_id): ValidPath<i32>,
) -> Result<Json<WatchedSiteOut>, ApiError> {
    WatchedSiteRepository::new(&state.pool)
        .mark_visited(auth.tenant_id, site_id)
        .await?
        .map(Json)
        .ok_or_else(site_not_found)
}

#[cfg(test)]
mod tests {
    use axum::http::{Method, StatusCode};
    use serde_json::json;

    use crate::test_support::{TestDatabase, get, send};

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn adds_lists_updates_visits_and_deletes_sites_within_the_household() {
        let database = TestDatabase::fresh().await;
        let me = database.signed_in("ours", false).await;
        let other = database.signed_in("theirs", false).await;
        let app = database.app();
        let token = Some(me.token.as_str());

        let (status, created) = send(
            &app, Method::POST, "/watchlist", token, None,
            Some(json!({"name": "Zeta Kitchen", "url": "https://zeta.example"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(created["check_every_days"], 7);
        assert_eq!((&created["last_visited_at"], &created["due"]), (&json!(null), &json!(true)));
        let created_at = created["created_at"].as_str().unwrap();
        assert!(!created_at.ends_with('Z'), "naive timestamp, like pydantic: {created_at}");
        let id = created["id"].as_i64().unwrap();

        send(
            &app, Method::POST, "/watchlist", token, None,
            Some(json!({"name": "Alpha Eats", "url": "https://alpha.example", "check_every_days": 3})),
        )
        .await;
        database.watched_site(other.tenant_id, "Theirs", "https://theirs.example").await;

        let (_, all) = get(&app, "/watchlist", token).await;
        let names: Vec<_> = all.as_array().unwrap().iter().map(|site| site["name"].clone()).collect();
        assert_eq!(names, [json!("Alpha Eats"), json!("Zeta Kitchen")]);

        // Visiting restarts the interval, so only the unvisited site is still due.
        let (status, visited) = send(&app, Method::POST, &format!("/watchlist/{id}/visit"), token, None, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(visited["due"], false);
        assert!(visited["last_visited_at"].is_string());
        let (_, due) = get(&app, "/watchlist/due", token).await;
        assert_eq!(due.as_array().unwrap().len(), 1);
        assert_eq!(due[0]["name"], "Alpha Eats");

        // A visit longer ago than the interval makes it due again.
        sqlx::query(
            "UPDATE watched_sites SET last_visited_at = (now() AT TIME ZONE 'UTC') - interval '8 days' WHERE id = $1",
        )
        .bind(id as i32)
        .execute(&database.pool)
        .await
        .unwrap();
        let (_, due) = get(&app, "/watchlist/due", token).await;
        assert_eq!(due.as_array().unwrap().len(), 2);

        // PATCH changes only what is sent; null leaves a field alone.
        let (status, patched) = send(
            &app, Method::PATCH, &format!("/watchlist/{id}"), token, None,
            Some(json!({"url": "https://zeta.example/new", "name": null, "check_every_days": 30})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            (&patched["name"], &patched["url"], &patched["check_every_days"], &patched["due"]),
            (&json!("Zeta Kitchen"), &json!("https://zeta.example/new"), &json!(30), &json!(false))
        );

        let (status, body) = send(
            &app, Method::PATCH, &format!("/watchlist/{id}"), token, None, Some(json!({"check_every_days": 0})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["detail"][0]["loc"], json!(["body", "check_every_days"]));
        let (status, _) = send(&app, Method::POST, "/watchlist", token, None, Some(json!({"name": "x"}))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        let (status, _) = send(&app, Method::DELETE, &format!("/watchlist/{id}"), token, None, None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (_, left) = get(&app, "/watchlist", token).await;
        assert_eq!(left.as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn another_households_site_cannot_be_read_changed_visited_or_deleted() {
        let database = TestDatabase::fresh().await;
        let me = database.signed_in("ours", false).await;
        let other = database.signed_in("theirs", false).await;
        let theirs = database.watched_site(other.tenant_id, "Theirs", "https://theirs.example").await;
        let app = database.app();
        let token = Some(me.token.as_str());
        let missing = json!({"detail": "Site not found."});

        for (method, path, body) in [
            (Method::PATCH, format!("/watchlist/{theirs}"), Some(json!({"name": "Mine now"}))),
            (Method::DELETE, format!("/watchlist/{theirs}"), None),
            (Method::POST, format!("/watchlist/{theirs}/visit"), None),
            (Method::DELETE, "/watchlist/999999".to_owned(), None),
        ] {
            let (status, found) = send(&app, method.clone(), &path, token, None, body).await;
            assert_eq!((status, found), (StatusCode::NOT_FOUND, missing.clone()), "{method} {path}");
        }

        let (_, theirs_after) = get(&app, "/watchlist", Some(other.token.as_str())).await;
        assert_eq!(theirs_after[0]["name"], "Theirs");
        assert_eq!(theirs_after[0]["last_visited_at"], json!(null));
        let (_, mine) = get(&app, "/watchlist", token).await;
        assert_eq!(mine, json!([]));
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn every_watchlist_route_needs_a_session() {
        let database = TestDatabase::fresh().await;
        let app = database.app();

        for (method, path) in [
            (Method::GET, "/watchlist"),
            (Method::GET, "/watchlist/due"),
            (Method::POST, "/watchlist"),
            (Method::PATCH, "/watchlist/1"),
            (Method::DELETE, "/watchlist/1"),
            (Method::POST, "/watchlist/1/visit"),
        ] {
            let (status, _) = send(&app, method.clone(), path, None, None, Some(json!({}))).await;

            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
        }
    }
}
