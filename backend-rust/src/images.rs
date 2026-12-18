use axum::Json;
use axum::extract::State;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use sqlx::PgPool;

use crate::app::AppState;
use crate::auth::{AuthContext, TenantId};
use crate::error::ApiError;
use crate::extract::ValidPath;
use crate::recipes::RecipeRepository;

/// Keys are random (uuid), so what is under one never changes: let the browser keep it.
/// "private" keeps shared caches from storing one household's images.
const CACHE_CONTROL_VALUE: &str = "private, max-age=604800, immutable";
const FALLBACK_CONTENT_TYPE: &str = "application/octet-stream";

fn image_not_found() -> ApiError {
    ApiError::not_found("Image not found")
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// What a failed storage call looks like to the client: 502, with no detail (the cause is
/// logged where it happened, since it can name hosts and keys).
pub fn storage_unavailable() -> ApiError {
    ApiError::Detail(StatusCode::BAD_GATEWAY, "Image storage error".to_owned())
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// `GET /images/{key}`. The bucket stays private: an object is served only when one of the
/// household's own recipes references its key, so another household's key is a 404,
/// indistinguishable from a key that doesn't exist.
pub async fn get_image(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidPath(key): ValidPath<String>,
) -> Result<Response, ApiError> {
    if !RecipeRepository::new(&state.pool).references_image(auth.tenant_id, &key).await? {
        return Err(image_not_found());
    }
    let object = match state.storage.get(&key).await {
        Ok(Some(object)) => object,
        Ok(None) => return Err(image_not_found()),
        Err(error) => {
            tracing::warn!("[images] storage error for {key}: {error}");
            return Err(storage_unavailable());
        }
    };
    let content_type = HeaderValue::from_str(&object.content_type)
        .unwrap_or_else(|_| HeaderValue::from_static(FALLBACK_CONTENT_TYPE));
    Ok((
        [(CONTENT_TYPE, content_type), (CACHE_CONTROL, HeaderValue::from_static(CACHE_CONTROL_VALUE))],
        object.content,
    )
        .into_response())
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// Same fields, names and order as `ImageCandidateOut` in backend/app/schemas.py.
#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct ImageCandidateOut {
    id: i32,
    image_url: String,
    score: i32,
    rank: i32,
    sender_domain: Option<String>,
}

async fn candidates(pool: &PgPool, tenant: TenantId, recipe_id: i32) -> Result<Vec<ImageCandidateOut>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, image_url, score, rank, sender_domain FROM recipe_image_candidates \
         WHERE recipe_id = $1 AND tenant_id = $2 ORDER BY rank, id",
    )
    .bind(recipe_id)
    .bind(tenant.0)
    .fetch_all(pool)
    .await
}

// ai: claude-sonnet-5-5 | 2026-12-17
pub async fn list_image_candidates(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidPath(recipe_id): ValidPath<i32>,
) -> Result<Json<Vec<ImageCandidateOut>>, ApiError> {
    let recipes = RecipeRepository::new(&state.pool);
    if !recipes.exists(auth.tenant_id, recipe_id).await? {
        return Err(ApiError::not_found("Recipe not found"));
    }
    Ok(Json(candidates(&state.pool, auth.tenant_id, recipe_id).await?))
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// `DELETE /recipes/{id}/image-pending`: dismiss the image picker without choosing.
pub async fn skip_image_selection(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidPath(recipe_id): ValidPath<i32>,
) -> Result<StatusCode, ApiError> {
    if !RecipeRepository::new(&state.pool).clear_image_pending(auth.tenant_id, recipe_id).await? {
        return Err(ApiError::not_found("Recipe not found"));
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use axum::http::{Method, StatusCode};
    use serde_json::json;

    use crate::test_support::{TestDatabase, TestStorage, get, send, send_raw};

    const ORIGINAL: &str = "tenants/1/originals/aaa.jpg";
    const THUMBNAIL: &str = "tenants/1/thumbnails/aaa.jpg";

    async fn recipe_with_image(database: &TestDatabase, tenant_id: i32, title: &str, image: &str, thumb: &str) -> i32 {
        let id = database.recipe(tenant_id, title, None, &[]).await;
        sqlx::query("UPDATE recipes SET image_key = $2, thumbnail_key = $3 WHERE id = $1")
            .bind(id)
            .bind(image)
            .bind(thumb)
            .execute(&database.pool)
            .await
            .unwrap();
        id
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL, TEST_MINIO_* (the local dev MinIO) and uv"]
    async fn serves_an_image_only_to_a_household_whose_recipe_references_its_key() {
        let database = TestDatabase::fresh().await;
        let bucket = TestStorage::fresh().await;
        let me = database.signed_in("ours", false).await;
        let other = database.signed_in("theirs", false).await;
        recipe_with_image(&database, me.tenant_id, "Mine", ORIGINAL, THUMBNAIL).await;
        recipe_with_image(&database, other.tenant_id, "Theirs", "tenants/2/originals/bbb.png", "tenants/2/thumbnails/bbb.jpg").await;
        recipe_with_image(&database, me.tenant_id, "Gone", "tenants/1/originals/missing.jpg", "tenants/1/thumbnails/missing.jpg").await;
        bucket.put(ORIGINAL, b"original-bytes", "image/jpeg").await;
        bucket.put(THUMBNAIL, b"thumb-bytes", "image/jpeg").await;
        bucket.put("tenants/2/originals/bbb.png", b"secret", "image/png").await;
        bucket.put("tenants/1/originals/unreferenced.jpg", b"orphan", "image/jpeg").await;
        let app = database.app_with_storage(bucket.storage.clone());

        let (status, headers, body) = send_raw(&app, Method::GET, &format!("/images/{ORIGINAL}"), Some(&me.token), None, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, b"original-bytes");
        assert_eq!(headers["content-type"], "image/jpeg");
        assert_eq!(headers["cache-control"], "private, max-age=604800, immutable");
        let (_, _, thumb) = send_raw(&app, Method::GET, &format!("/images/{THUMBNAIL}"), Some(&me.token), None, None).await;
        assert_eq!(thumb, b"thumb-bytes", "a thumbnail key is served too");

        let missing = json!({"detail": "Image not found"});
        for key in [
            "tenants/2/originals/bbb.png",
            "tenants/1/originals/unreferenced.jpg",
            "tenants/1/originals/missing.jpg",
            "nonsense",
        ] {
            let (status, body) = get(&app, &format!("/images/{key}"), Some(&me.token)).await;
            assert_eq!((status, body), (StatusCode::NOT_FOUND, missing.clone()), "{key}");
        }
        let (status, _) = get(&app, &format!("/images/{ORIGINAL}"), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        bucket.cleanup().await;
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL and uv"]
    async fn a_storage_outage_is_a_502_without_detail_and_fails_fast() {
        let database = TestDatabase::fresh().await;
        let me = database.signed_in("ours", false).await;
        recipe_with_image(&database, me.tenant_id, "Mine", ORIGINAL, THUMBNAIL).await;
        let app = database.app();

        let started = Instant::now();
        let (status, body) = get(&app, &format!("/images/{ORIGINAL}"), Some(&me.token)).await;

        assert_eq!((status, body), (StatusCode::BAD_GATEWAY, json!({"detail": "Image storage error"})));
        assert!(started.elapsed() < Duration::from_secs(15), "took {:?}", started.elapsed());
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL, TEST_MINIO_* (the local dev MinIO) and uv"]
    async fn deleting_a_recipe_removes_its_stored_images_and_only_its_own() {
        let database = TestDatabase::fresh().await;
        let bucket = TestStorage::fresh().await;
        let me = database.signed_in("ours", false).await;
        let id = recipe_with_image(&database, me.tenant_id, "Mine", ORIGINAL, THUMBNAIL).await;
        let keep = recipe_with_image(&database, me.tenant_id, "Keep", "tenants/1/originals/keep.jpg", "tenants/1/thumbnails/keep.jpg").await;
        for key in [ORIGINAL, THUMBNAIL, "tenants/1/originals/keep.jpg", "tenants/1/thumbnails/keep.jpg"] {
            bucket.put(key, b"x", "image/jpeg").await;
        }
        let app = database.app_with_storage(bucket.storage.clone());

        let (status, _) = send(&app, Method::DELETE, &format!("/recipes/{id}"), Some(&me.token), None, None).await;

        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(!bucket.exists(ORIGINAL).await && !bucket.exists(THUMBNAIL).await);
        assert!(bucket.exists("tenants/1/originals/keep.jpg").await, "other recipes' images stay");
        let (status, _) = get(&app, &format!("/recipes/{keep}"), Some(&me.token)).await;
        assert_eq!(status, StatusCode::OK);
        bucket.cleanup().await;
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL and uv"]
    async fn if_storage_is_down_the_recipe_is_not_deleted() {
        let database = TestDatabase::fresh().await;
        let me = database.signed_in("ours", false).await;
        let id = recipe_with_image(&database, me.tenant_id, "Mine", ORIGINAL, THUMBNAIL).await;
        let app = database.app();

        let (status, body) = send(&app, Method::DELETE, &format!("/recipes/{id}"), Some(&me.token), None, None).await;

        assert_eq!((status, body), (StatusCode::BAD_GATEWAY, json!({"detail": "Image storage error"})));
        let (status, _) = get(&app, &format!("/recipes/{id}"), Some(&me.token)).await;
        assert_eq!(status, StatusCode::OK, "so the delete can be retried");
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL and uv"]
    async fn lists_image_candidates_by_rank_within_the_household() {
        let database = TestDatabase::fresh().await;
        let me = database.signed_in("ours", false).await;
        let other = database.signed_in("theirs", false).await;
        let mine = database.recipe(me.tenant_id, "Mine", None, &[]).await;
        let theirs = database.recipe(other.tenant_id, "Theirs", None, &[]).await;
        for (tenant, recipe, url, score, rank, domain) in [
            (me.tenant_id, mine, "https://a.example/second.jpg", 60, 1, Some("a.example")),
            (me.tenant_id, mine, "https://a.example/first.jpg", 90, 0, None),
            (other.tenant_id, theirs, "https://b.example/x.jpg", 50, 0, None),
        ] {
            sqlx::query(
                "INSERT INTO recipe_image_candidates (tenant_id, recipe_id, image_url, score, rank, selected, sender_domain, created_at) \
                 VALUES ($1, $2, $3, $4, $5, false, $6, now() AT TIME ZONE 'UTC')",
            )
            .bind(tenant).bind(recipe).bind(url).bind(score).bind(rank).bind(domain)
            .execute(&database.pool)
            .await
            .unwrap();
        }
        let app = database.app();

        let (status, body) = get(&app, &format!("/recipes/{mine}/image-candidates"), Some(&me.token)).await;

        assert_eq!(status, StatusCode::OK);
        let urls: Vec<_> = body.as_array().unwrap().iter().map(|c| c["image_url"].clone()).collect();
        assert_eq!(urls, [json!("https://a.example/first.jpg"), json!("https://a.example/second.jpg")]);
        assert_eq!(body[0]["score"], 90);
        assert_eq!((&body[0]["sender_domain"], &body[1]["sender_domain"]), (&json!(null), &json!("a.example")));
        assert!(body[0].get("selected").is_none(), "only the fields ImageCandidateOut has");
        for recipe in [theirs, 999_999] {
            let (status, body) = get(&app, &format!("/recipes/{recipe}/image-candidates"), Some(&me.token)).await;
            assert_eq!((status, body), (StatusCode::NOT_FOUND, json!({"detail": "Recipe not found"})));
        }
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL and uv"]
    async fn skipping_image_selection_clears_the_flag_and_touches_updated_at_only_if_it_was_set() {
        let database = TestDatabase::fresh().await;
        let me = database.signed_in("ours", false).await;
        let other = database.signed_in("theirs", false).await;
        let pending = database.recipe(me.tenant_id, "Pending", None, &[]).await;
        let settled = database.recipe(me.tenant_id, "Settled", None, &[]).await;
        let theirs = database.recipe(other.tenant_id, "Theirs", None, &[]).await;
        sqlx::query("UPDATE recipes SET image_pending = (id = ANY($1)), updated_at = updated_at - interval '1 day'")
            .bind(vec![pending, theirs])
            .execute(&database.pool)
            .await
            .unwrap();
        let app = database.app();
        let token = Some(me.token.as_str());
        let (_, pending_before) = get(&app, &format!("/recipes/{pending}"), token).await;
        let (_, settled_before) = get(&app, &format!("/recipes/{settled}"), token).await;

        for id in [pending, settled] {
            let (status, _) = send(&app, Method::DELETE, &format!("/recipes/{id}/image-pending"), token, None, None).await;
            assert_eq!(status, StatusCode::NO_CONTENT);
        }

        let (_, pending_after) = get(&app, &format!("/recipes/{pending}"), token).await;
        let (_, settled_after) = get(&app, &format!("/recipes/{settled}"), token).await;
        assert_eq!(pending_after["image_pending"], false);
        assert_ne!(pending_after["updated_at"], pending_before["updated_at"], "a real change moves it");
        assert_eq!(settled_after["updated_at"], settled_before["updated_at"], "no change, no bump");

        let (status, body) = send(&app, Method::DELETE, &format!("/recipes/{theirs}/image-pending"), token, None, None).await;
        assert_eq!((status, body), (StatusCode::NOT_FOUND, json!({"detail": "Recipe not found"})));
        let still: bool = sqlx::query_scalar("SELECT image_pending FROM recipes WHERE id = $1")
            .bind(theirs)
            .fetch_one(&database.pool)
            .await
            .unwrap();
        assert!(still, "another household's flag is untouched");
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL and uv"]
    async fn every_image_route_needs_a_session() {
        let database = TestDatabase::fresh().await;
        let app = database.app();

        for (method, path) in [
            (Method::GET, "/images/tenants/1/originals/a.jpg"),
            (Method::GET, "/recipes/1/image-candidates"),
            (Method::DELETE, "/recipes/1/image-pending"),
        ] {
            let (status, _) = send(&app, method.clone(), path, None, None, None).await;

            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
        }
    }
}

#[cfg(test)]
mod storage_tests {
    use crate::config::StorageConfig;
    use crate::storage::Storage;
    use crate::test_support::TestStorage;

    #[tokio::test]
    #[ignore = "needs TEST_MINIO_* (the local dev MinIO)"]
    async fn the_startup_check_passes_for_a_bucket_that_exists_and_names_one_that_does_not() {
        let bucket = TestStorage::fresh().await;
        bucket.storage.check().await.expect("bucket exists");
        let config = |name: &str| StorageConfig {
            endpoint: std::env::var("TEST_MINIO_ENDPOINT").unwrap(),
            access_key: std::env::var("TEST_MINIO_ACCESS_KEY").unwrap(),
            secret_key: std::env::var("TEST_MINIO_SECRET_KEY").unwrap(),
            bucket: name.to_owned(),
        };

        let error = Storage::new(&config("rbx-test-no-such-bucket")).check().await.unwrap_err();
        assert!(error.to_string().contains("rbx-test-no-such-bucket"), "{error}");

        let wrong_keys = StorageConfig { secret_key: "wrong".to_owned(), ..config("whatever") };
        assert!(Storage::new(&wrong_keys).check().await.is_err(), "bad credentials are refused");
        bucket.cleanup().await;
    }
}
