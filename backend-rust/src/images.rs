use axum::Json;
use axum::extract::State;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use crate::app::AppState;
use crate::auth::{AuthContext, TenantId};
use crate::error::ApiError;
use crate::extract::{ValidJson, ValidPath};
use crate::imaging;
use crate::recipes::{RecipeOut, RecipeRepository, recipe_out};
use crate::storage::StoredImages;

/// Keys are random (uuid), so what is under one never changes: let the browser keep it.
/// "private" keeps shared caches from storing one household's images.
const CACHE_CONTROL_VALUE: &str = "private, max-age=604800, immutable";
const FALLBACK_CONTENT_TYPE: &str = "application/octet-stream";
/// `services/media_types.py`: what the Claude vision API accepts, so any stored image can
/// also be sent for extraction. The one list; there is no copy of it elsewhere in Rust.
pub const SUPPORTED_IMAGE_MEDIA_TYPES: [&str; 4] = ["image/jpeg", "image/png", "image/webp", "image/gif"];
/// `title[:512]` in Python's upload metadata.
pub const METADATA_TITLE_CHARS: usize = 512;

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
pub async fn get_image(State(state): State<AppState>, auth: AuthContext, ValidPath(key): ValidPath<String>) -> Result<Response, ApiError> {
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
    let content_type = HeaderValue::from_str(&object.content_type).unwrap_or_else(|_| HeaderValue::from_static(FALLBACK_CONTENT_TYPE));
    Ok(([(CONTENT_TYPE, content_type), (CACHE_CONTROL, HeaderValue::from_static(CACHE_CONTROL_VALUE))], object.content).into_response())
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

/// `text` cut to `max_chars` characters (Python's `value[:n]`).
pub fn clipped(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// Why an image could not be stored.
#[derive(Debug)]
pub enum StoreImageError {
    /// The bytes aren't an image the thumbnailer can decode.
    Unreadable,
    /// MinIO refused or couldn't be reached (logged where it happened).
    Storage,
    /// The thumbnail task itself died.
    Internal,
}

impl StoreImageError {
    /// The response a route gives for it.
    pub fn into_api_error(self, context: &str) -> ApiError {
        tracing::warn!("[images] could not store an image for {context}: {self:?}");
        match self {
            Self::Unreadable => ApiError::Detail(StatusCode::UNPROCESSABLE_ENTITY, "The image could not be read.".to_owned()),
            Self::Storage => storage_unavailable(),
            Self::Internal => ApiError::Detail(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error.".to_owned()),
        }
    }
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// Makes the thumbnail and stores both the image and it under the household's prefix. The
/// thumbnail is made first, so an unreadable image is refused before anything is written.
/// Used by every route that stores a picture (select-image, capture).
pub async fn store_image(
    state: &AppState,
    tenant: TenantId,
    bytes: Vec<u8>,
    media_type: &str,
    metadata: &[(&str, &str)],
) -> Result<StoredImages, StoreImageError> {
    // Decoding is CPU-bound; off the async workers so other requests keep being served.
    let for_thumbnail = bytes.clone();
    let thumbnail = tokio::task::spawn_blocking(move || imaging::make_thumbnail(&for_thumbnail))
        .await
        .map_err(|error| {
            tracing::error!("[images] thumbnail task failed: {error}");
            StoreImageError::Internal
        })?
        .map_err(|_| StoreImageError::Unreadable)?;
    state.storage.upload_image(tenant.0, bytes, media_type, thumbnail, metadata).await.map_err(|error| {
        tracing::warn!("[images] upload failed: {error}");
        StoreImageError::Storage
    })
}

#[derive(Deserialize)]
pub struct SelectImageRequest {
    image_url: String,
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// `POST /recipes/{id}/select-image`: fetch the chosen picture, store it with a thumbnail,
/// and make it the recipe's image.
///
/// Order matters because the steps can't be undone together: everything that can be refused
/// (404, fetch, type, unreadable image) happens before anything is written; the objects are
/// stored next; the row changes in one transaction last. If that transaction fails the
/// stored objects are removed again, and the replaced image's objects are removed only after
/// it commits, so no failure leaves a recipe pointing at a missing image.
pub async fn select_image(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidPath(recipe_id): ValidPath<i32>,
    ValidJson(payload): ValidJson<SelectImageRequest>,
) -> Result<Json<RecipeOut>, ApiError> {
    let recipes = RecipeRepository::new(&state.pool);
    let title = recipes.title(auth.tenant_id, recipe_id).await?.ok_or_else(|| ApiError::not_found("Recipe not found"))?;

    let fetched = state.fetcher.fetch(&payload.image_url).await.map_err(|error| {
        tracing::warn!("[images] could not fetch {}: {error}", payload.image_url);
        ApiError::Detail(StatusCode::UNPROCESSABLE_ENTITY, format!("Failed to fetch image: {error}"))
    })?;
    if !SUPPORTED_IMAGE_MEDIA_TYPES.contains(&fetched.content_type.as_str()) {
        return Err(ApiError::Detail(StatusCode::UNSUPPORTED_MEDIA_TYPE, format!("Unsupported image type: {}", fetched.content_type)));
    }

    let short_title = clipped(&title, METADATA_TITLE_CHARS);
    let captured_at = Utc::now().to_rfc3339();
    let stored = store_image(
        &state,
        auth.tenant_id,
        fetched.bytes,
        &fetched.content_type,
        &[("source-type", "email"), ("recipe-title", &short_title), ("captured-at", &captured_at), ("app-name", "recipe-box")],
    )
    .await
    .map_err(|error| error.into_api_error(&format!("recipe {recipe_id}")))?;

    let previous = match recipes.select_image(auth.tenant_id, recipe_id, &payload.image_url, &stored).await {
        Ok(Some(previous)) => previous,
        outcome => {
            remove_objects(&state, &[&stored.image_key, &stored.thumbnail_key]).await;
            return match outcome {
                Err(error) => Err(error.into()),
                _ => Err(ApiError::not_found("Recipe not found")), // deleted while we were fetching
            };
        }
    };

    // Committed: the new image is the recipe's. Replaced objects are garbage now, and
    // tagging is bookkeeping; neither can fail the request.
    let (old_image, old_thumbnail) = previous;
    let old: Vec<&str> = [old_image.as_deref(), old_thumbnail.as_deref()].into_iter().flatten().collect();
    remove_objects(&state, &old).await;
    state.storage.tag_with_recipe_id(&[&stored.image_key, &stored.thumbnail_key], recipe_id).await;
    tracing::info!("[images] recipe {recipe_id} now uses {}", stored.image_key);

    Ok(Json(recipe_out(&state, auth.tenant_id, recipe_id).await?))
}

/// Best-effort delete of objects nothing references (logged, never returned).
async fn remove_objects(state: &AppState, keys: &[&str]) {
    if let Err(error) = state.storage.delete(keys).await {
        tracing::warn!("[images] could not remove unreferenced objects {keys:?}: {error}");
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use axum::http::{Method, StatusCode};
    use serde_json::json;

    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::Router;
    use axum::body::Body;
    use axum::http::header::CONTENT_TYPE;
    use axum::response::Response;
    use axum::routing::get as get_route;
    use image::ImageFormat;

    use crate::page_fetcher::PageFetcher;
    use crate::test_support::{TestDatabase, TestStorage, encoded_image, get, send, send_raw, serve, unreachable_storage};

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
        for key in ["tenants/2/originals/bbb.png", "tenants/1/originals/unreferenced.jpg", "tenants/1/originals/missing.jpg", "nonsense"] {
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
        let keep =
            recipe_with_image(&database, me.tenant_id, "Keep", "tenants/1/originals/keep.jpg", "tenants/1/thumbnails/keep.jpg").await;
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
            .bind(tenant)
            .bind(recipe)
            .bind(url)
            .bind(score)
            .bind(rank)
            .bind(domain)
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
        let still: bool =
            sqlx::query_scalar("SELECT image_pending FROM recipes WHERE id = $1").bind(theirs).fetch_one(&database.pool).await.unwrap();
        assert!(still, "another household's flag is untouched");
    }

    /// A stand-in website: `/a.png` and `/b.jpg` are real images, `/page` is HTML, `/junk` is
    /// bytes that claim to be a PNG, `/gone` is a 404. Counts the requests it serves.
    async fn image_site() -> (u16, Arc<AtomicUsize>) {
        let hits = Arc::new(AtomicUsize::new(0));
        let typed = |content_type: &'static str, body: Vec<u8>| {
            let hits = hits.clone();
            get_route(move || async move {
                hits.fetch_add(1, Ordering::SeqCst);
                let mut reply = Response::new(Body::from(body.clone()));
                reply.headers_mut().insert(CONTENT_TYPE, content_type.parse().unwrap());
                reply
            })
        };
        let routes = Router::new()
            .route("/a.png", typed("image/png", encoded_image(900, 600, ImageFormat::Png)))
            .route("/b.jpg", typed("image/jpeg", encoded_image(100, 100, ImageFormat::Jpeg)))
            .route("/page", typed("text/html; charset=utf-8", b"<html></html>".to_vec()))
            .route("/junk", typed("image/png", b"definitely not a png".to_vec()))
            .route("/gone", get_route(|| async { axum::http::StatusCode::NOT_FOUND }));
        (serve(routes).await, hits)
    }

    async fn candidate(database: &TestDatabase, tenant: i32, recipe: i32, url: &str, rank: i32, sender: Option<&str>) {
        sqlx::query(
            "INSERT INTO recipe_image_candidates (tenant_id, recipe_id, image_url, score, rank, selected, sender_domain, created_at) \
             VALUES ($1, $2, $3, 50, $4, false, $5, now() AT TIME ZONE 'UTC')",
        )
        .bind(tenant)
        .bind(recipe)
        .bind(url)
        .bind(rank)
        .bind(sender)
        .execute(&database.pool)
        .await
        .unwrap();
    }

    async fn set_pending(database: &TestDatabase, recipe: i32) {
        sqlx::query("UPDATE recipes SET image_pending = true WHERE id = $1").bind(recipe).execute(&database.pool).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL, TEST_MINIO_* (the local dev MinIO) and uv"]
    async fn selecting_an_image_stores_it_with_a_thumbnail_and_records_the_choice() {
        let database = TestDatabase::fresh().await;
        let bucket = TestStorage::fresh().await;
        let me = database.signed_in("ours", false).await;
        let (port, _) = image_site().await;
        let recipe = database.recipe(me.tenant_id, "Crème brûlée", None, &[]).await;
        set_pending(&database, recipe).await;
        let first = format!("http://127.0.0.1:{port}/a.png");
        let second = format!("http://127.0.0.1:{port}/b.jpg");
        candidate(&database, me.tenant_id, recipe, &first, 0, Some("news.example")).await;
        candidate(&database, me.tenant_id, recipe, &second, 1, Some("news.example")).await;
        let app = database.app_with_fetcher(bucket.storage.clone(), PageFetcher::for_tests(&[port], 1 << 20));
        let token = Some(me.token.as_str());

        let (status, recipe_out) =
            send(&app, Method::POST, &format!("/recipes/{recipe}/select-image"), token, None, Some(json!({"image_url": first}))).await;

        assert_eq!(status, StatusCode::OK, "{recipe_out}");
        assert_eq!(recipe_out["image_pending"], false);
        let image_url = recipe_out["image_url"].as_str().unwrap();
        let thumbnail_url = recipe_out["thumbnail_url"].as_str().unwrap();
        let prefix = format!("/api/images/tenants/{}/", me.tenant_id);
        assert!(image_url.starts_with(&format!("{prefix}originals/")) && image_url.ends_with(".png"), "{image_url}");
        assert!(thumbnail_url.starts_with(&format!("{prefix}thumbnails/")) && thumbnail_url.ends_with(".jpg"), "{thumbnail_url}");
        let image_key = image_url.trim_start_matches("/api/images/");
        let thumbnail_key = thumbnail_url.trim_start_matches("/api/images/");

        // The objects are what was fetched, the thumbnail is a real 400-wide JPEG, and both
        // carry the linking metadata and the recipe-id tag.
        let (status, _, original_bytes) = send_raw(&app, Method::GET, &format!("/images/{image_key}"), token, None, None).await;
        assert_eq!((status, original_bytes), (StatusCode::OK, encoded_image(900, 600, ImageFormat::Png)));
        let (_, headers, thumbnail_bytes) = send_raw(&app, Method::GET, &format!("/images/{thumbnail_key}"), token, None, None).await;
        assert_eq!(headers["content-type"], "image/jpeg");
        let thumbnail = image::load_from_memory_with_format(&thumbnail_bytes, ImageFormat::Jpeg).unwrap();
        assert_eq!((thumbnail.width(), thumbnail.height()), (400, 267));
        let head = bucket.storage.client().head_object().bucket(bucket.storage.bucket()).key(image_key).send().await.unwrap();
        let metadata = head.metadata().unwrap();
        assert_eq!(metadata["app-name"], "recipe-box");
        assert_eq!(metadata["tenant-id"], me.tenant_id.to_string());
        assert_eq!(metadata["recipe-title"], "Crme brle", "non-ASCII is dropped, not an upload failure");
        assert!(image_key.contains(&metadata["object-group-id"]) && thumbnail_key.contains(&metadata["object-group-id"]));
        let tags = bucket.storage.client().get_object_tagging().bucket(bucket.storage.bucket()).key(thumbnail_key).send().await.unwrap();
        assert_eq!((tags.tag_set()[0].key(), tags.tag_set()[0].value()), ("recipe-id", recipe.to_string().as_str()));

        let picked: Vec<(String, bool)> = sqlx::query_as("SELECT image_url, selected FROM recipe_image_candidates ORDER BY rank")
            .fetch_all(&database.pool)
            .await
            .unwrap();
        assert_eq!(picked, [(first.clone(), true), (second.clone(), false)]);
        let preference = |database: &TestDatabase| {
            let pool = database.pool.clone();
            async move {
                sqlx::query_as::<_, (String, Option<String>, Option<i32>, i32)>(
                    "SELECT sender_domain, url_domain, preferred_rank, selection_count FROM email_image_preferences",
                )
                .fetch_all(&pool)
                .await
                .unwrap()
            }
        };
        assert_eq!(preference(&database).await, [("news.example".to_owned(), Some(format!("127.0.0.1:{port}")), Some(0), 1)]);

        // Choosing again replaces the image: the previous objects are removed, the
        // preference is updated in place, and the flag stays cleared.
        let (status, again) =
            send(&app, Method::POST, &format!("/recipes/{recipe}/select-image"), token, None, Some(json!({"image_url": second}))).await;
        assert_eq!(status, StatusCode::OK, "{again}");
        assert!(again["image_url"].as_str().unwrap().ends_with(".jpg"));
        assert!(!bucket.exists(image_key).await && !bucket.exists(thumbnail_key).await, "the replaced image is gone");
        assert_eq!(bucket.keys().await.len(), 2, "only the new original and thumbnail remain");
        assert_eq!(preference(&database).await, [("news.example".to_owned(), Some(format!("127.0.0.1:{port}")), Some(1), 2)]);
        bucket.cleanup().await;
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL, TEST_MINIO_* (the local dev MinIO) and uv"]
    async fn a_url_that_is_not_a_candidate_is_accepted_but_records_no_preference() {
        let database = TestDatabase::fresh().await;
        let bucket = TestStorage::fresh().await;
        let me = database.signed_in("ours", false).await;
        let (port, _) = image_site().await;
        let recipe = database.recipe(me.tenant_id, "Soup", None, &[]).await;
        candidate(&database, me.tenant_id, recipe, "https://elsewhere.example/c.jpg", 0, Some("news.example")).await;
        let app = database.app_with_fetcher(bucket.storage.clone(), PageFetcher::for_tests(&[port], 1 << 20));

        let (status, _) = send(
            &app,
            Method::POST,
            &format!("/recipes/{recipe}/select-image"),
            Some(&me.token),
            None,
            Some(json!({"image_url": format!("http://127.0.0.1:{port}/a.png")})),
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        let (preferences, selected): (i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM email_image_preferences), (SELECT count(*) FROM recipe_image_candidates WHERE selected)",
        )
        .fetch_one(&database.pool)
        .await
        .unwrap();
        assert_eq!((preferences, selected), (0, 0));
        bucket.cleanup().await;
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL, TEST_MINIO_* (the local dev MinIO) and uv"]
    async fn a_refused_selection_stores_nothing_and_changes_nothing() {
        let database = TestDatabase::fresh().await;
        let bucket = TestStorage::fresh().await;
        let me = database.signed_in("ours", false).await;
        let other = database.signed_in("theirs", false).await;
        let (port, hits) = image_site().await;
        let mine = database.recipe(me.tenant_id, "Mine", None, &[]).await;
        let theirs = database.recipe(other.tenant_id, "Theirs", None, &[]).await;
        set_pending(&database, mine).await;
        let app = database.app_with_fetcher(bucket.storage.clone(), PageFetcher::for_tests(&[port], 1 << 20));
        let strict = database.app_with_storage(bucket.storage.clone());
        let token = Some(me.token.as_str());
        let site = |path: &str| json!({"image_url": format!("http://127.0.0.1:{port}{path}")});
        let select = |app: &Router, recipe: i32, body: serde_json::Value| {
            let app = app.clone();
            let token = me.token.clone();
            async move { send(&app, Method::POST, &format!("/recipes/{recipe}/select-image"), Some(&token), None, Some(body)).await }
        };

        // Not the household's recipe: 404, and the site is never contacted.
        let (status, body) = select(&app, theirs, site("/a.png")).await;
        assert_eq!((status, body), (StatusCode::NOT_FOUND, json!({"detail": "Recipe not found"})));
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        for (path, expected_status, expected_detail) in [
            ("/gone", StatusCode::UNPROCESSABLE_ENTITY, "Failed to fetch image: the server answered HTTP 404"),
            ("/page", StatusCode::UNSUPPORTED_MEDIA_TYPE, "Unsupported image type: text/html"),
            ("/junk", StatusCode::UNPROCESSABLE_ENTITY, "The image could not be read."),
        ] {
            let (status, body) = select(&app, mine, site(path)).await;
            assert_eq!((status, body), (expected_status, json!({"detail": expected_detail})), "{path}");
        }
        // The default fetcher won't reach a loopback server at all (SSRF guard), and says so
        // without naming an address.
        let (status, body) = select(&strict, mine, site("/a.png")).await;
        assert_eq!(
            (status, body),
            (StatusCode::UNPROCESSABLE_ENTITY, json!({"detail": "Failed to fetch image: that address is not allowed"}))
        );
        let (status, body) = select(&app, mine, json!({"nope": 1})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

        assert!(bucket.keys().await.is_empty(), "nothing was uploaded");
        let (recipe_body_status, recipe_body) = get(&app, &format!("/recipes/{mine}"), token).await;
        assert_eq!(recipe_body_status, StatusCode::OK);
        assert_eq!(recipe_body["image_pending"], true, "the picker is still open");
        assert!(recipe_body["image_url"].is_null());
        bucket.cleanup().await;
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL and uv"]
    async fn if_storage_is_down_the_selection_fails_and_the_picker_stays_open() {
        let database = TestDatabase::fresh().await;
        let me = database.signed_in("ours", false).await;
        let (port, _) = image_site().await;
        let recipe = database.recipe(me.tenant_id, "Mine", None, &[]).await;
        set_pending(&database, recipe).await;
        let app = database.app_with_fetcher(unreachable_storage(), PageFetcher::for_tests(&[port], 1 << 20));

        let started = Instant::now();
        let (status, body) = send(
            &app,
            Method::POST,
            &format!("/recipes/{recipe}/select-image"),
            Some(&me.token),
            None,
            Some(json!({"image_url": format!("http://127.0.0.1:{port}/a.png")})),
        )
        .await;

        assert_eq!((status, body), (StatusCode::BAD_GATEWAY, json!({"detail": "Image storage error"})));
        assert!(started.elapsed() < Duration::from_secs(15), "took {:?}", started.elapsed());
        let (_, after) = get(&app, &format!("/recipes/{recipe}"), Some(&me.token)).await;
        assert_eq!(after["image_pending"], true);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL, TEST_MINIO_* (the local dev MinIO) and uv"]
    async fn a_recipe_deleted_while_its_image_downloads_leaves_no_stored_objects() {
        let database = TestDatabase::fresh().await;
        let bucket = TestStorage::fresh().await;
        let me = database.signed_in("ours", false).await;
        let recipe = database.recipe(me.tenant_id, "Doomed", None, &[]).await;
        // The stand-in site deletes the recipe in the middle of serving the image.
        let pool = database.pool.clone();
        let png = encoded_image(50, 50, ImageFormat::Png);
        let port = serve(Router::new().route(
            "/a.png",
            get_route(move || {
                let (pool, png) = (pool.clone(), png.clone());
                async move {
                    sqlx::query("DELETE FROM recipes WHERE id = $1").bind(recipe).execute(&pool).await.unwrap();
                    let mut reply = Response::new(Body::from(png));
                    reply.headers_mut().insert(CONTENT_TYPE, "image/png".parse().unwrap());
                    reply
                }
            }),
        ))
        .await;
        let app = database.app_with_fetcher(bucket.storage.clone(), PageFetcher::for_tests(&[port], 1 << 20));

        let (status, body) = send(
            &app,
            Method::POST,
            &format!("/recipes/{recipe}/select-image"),
            Some(&me.token),
            None,
            Some(json!({"image_url": format!("http://127.0.0.1:{port}/a.png")})),
        )
        .await;

        assert_eq!((status, body), (StatusCode::NOT_FOUND, json!({"detail": "Recipe not found"})));
        assert!(bucket.keys().await.is_empty(), "the objects uploaded for it were removed again");
        bucket.cleanup().await;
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
            (Method::POST, "/recipes/1/select-image"),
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
