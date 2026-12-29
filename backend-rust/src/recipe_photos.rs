/*!
 * Copyright (c) 2026 ZombieTech LLC. All rights reserved.
 *
 * SPDX-License-Identifier: PolyForm-Strict-1.0.0
 * See LICENSE in the project root for the full terms.
 *
 * Licensing inquiries: license@zombietech.biz
 */
//! The pictures of a recipe. `recipe_photos` holds every stored one; `recipes.image_key` says
//! which of them is the main picture. A photo may belong to an instruction step.

use axum::Json;
use axum::extract::{DefaultBodyLimit, Multipart, State};
use axum::http::StatusCode;
use axum::routing::{MethodRouter, patch, post};
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool};

use crate::app::AppState;
use crate::auth::{AuthContext, TenantId};
use crate::error::ApiError;
use crate::extract::{ValidJson, ValidPath, present};
use crate::extraction::PhotoRef;
use crate::images::{SUPPORTED_IMAGE_MEDIA_TYPES, storage_unavailable, store_image};
use crate::recipes::RecipeRepository;
use crate::storage::StoredImages;

/// The most pictures taken from one source.
pub const MAX_PHOTOS: usize = 30;
const MAX_UPLOAD_BYTES: usize = 25 * 1024 * 1024;

/// `(id, image key, thumbnail key, step, is main)`.
type PhotoRow = (i32, String, Option<String>, Option<i32>, bool);

#[derive(Debug, Serialize)]
pub struct PhotoOut {
    id: i32,
    url: String,
    thumbnail_url: String,
    step: Option<i32>,
    is_main: bool,
}

async fn list(state: &AppState, tenant: TenantId, recipe_id: i32) -> Result<Vec<PhotoOut>, ApiError> {
    if !RecipeRepository::new(&state.pool).exists(tenant, recipe_id).await? {
        return Err(ApiError::not_found("Recipe not found"));
    }
    let rows: Vec<PhotoRow> = sqlx::query_as(
        "SELECT p.pho_id, p.pho_image_key, p.pho_thumbnail_key, p.pho_step, COALESCE(r.image_key = p.pho_image_key, FALSE) \
         FROM recipe_photos p JOIN recipes r ON r.id = p.pho_recipe_id AND r.tenant_id = p.tenant_id \
         WHERE p.pho_recipe_id = $1 AND p.tenant_id = $2 ORDER BY p.pho_id",
    )
    .bind(recipe_id)
    .bind(tenant.0)
    .fetch_all(&state.pool)
    .await?;
    let served = |key: &str| format!("{}/images/{key}", state.config.api_public_prefix);
    Ok(rows
        .into_iter()
        .map(|(id, image, thumbnail, step, is_main)| PhotoOut {
            id,
            url: served(&image),
            thumbnail_url: served(thumbnail.as_deref().unwrap_or(&image)),
            step,
            is_main,
        })
        .collect())
}

/// Records a stored picture, inside the caller's transaction. False if the household has no
/// such recipe.
pub async fn insert(
    connection: &mut PgConnection,
    tenant: TenantId,
    recipe_id: i32,
    stored: &StoredImages,
    source_url: Option<&str>,
    step: Option<i32>,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "INSERT INTO recipe_photos (tenant_id, pho_recipe_id, pho_image_key, pho_thumbnail_key, pho_source_url, pho_step) \
         SELECT tenant_id, id, $3, $4, $5, $6 FROM recipes WHERE id = $1 AND tenant_id = $2",
    )
    .bind(recipe_id)
    .bind(tenant.0)
    .bind(&stored.image_key)
    .bind(&stored.thumbnail_key)
    .bind(source_url)
    .bind(step)
    .execute(connection)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Makes this photo the main picture, but only if the recipe has none when `only_if_none`.
async fn make_main(pool: &PgPool, tenant: TenantId, recipe_id: i32, image_key: &str, only_if_none: bool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE recipes r SET image_key = p.pho_image_key, thumbnail_key = p.pho_thumbnail_key, image_url = NULL, \
         thumbnail_url = NULL, image_pending = false, updated_at = now() AT TIME ZONE 'UTC' \
         FROM recipe_photos p WHERE r.id = $1 AND r.tenant_id = $2 AND p.pho_recipe_id = r.id AND p.tenant_id = r.tenant_id \
         AND p.pho_image_key = $3 AND (NOT $4 OR COALESCE(r.image_key, '') = '')",
    )
    .bind(recipe_id)
    .bind(tenant.0)
    .bind(image_key)
    .bind(only_if_none)
    .execute(pool)
    .await?;
    Ok(())
}

/// Stores `bytes` as one more photo of the recipe; it becomes the main one if there is none.
async fn add(
    state: &AppState,
    tenant: TenantId,
    recipe_id: i32,
    bytes: Vec<u8>,
    media_type: &str,
    source_url: Option<&str>,
    step: Option<i32>,
) -> Result<(), ApiError> {
    if !SUPPORTED_IMAGE_MEDIA_TYPES.contains(&media_type) {
        return Err(ApiError::Detail(StatusCode::UNSUPPORTED_MEDIA_TYPE, format!("Unsupported image type: {media_type}")));
    }
    let stored = store_image(state, tenant, bytes, media_type, &[("source-type", "photo"), ("app-name", "recipe-box")])
        .await
        .map_err(|error| error.into_api_error(&format!("recipe {recipe_id}")))?;
    let saved = async {
        let mut connection = state.pool.acquire().await?;
        insert(&mut connection, tenant, recipe_id, &stored, source_url, step).await
    }
    .await;
    if !matches!(saved, Ok(true)) {
        if let Err(error) = state.storage.delete(&[&stored.image_key, &stored.thumbnail_key]).await {
            tracing::warn!("[photos] could not remove an unsaved photo {}: {error}", stored.image_key);
        }
        saved?;
        return Err(ApiError::not_found("Recipe not found"));
    }
    make_main(&state.pool, tenant, recipe_id, &stored.image_key, true).await?;
    state.storage.tag_with_recipe_id(&[&stored.image_key, &stored.thumbnail_key], recipe_id).await;
    Ok(())
}

async fn download(state: &AppState, tenant: TenantId, recipe_id: i32, url: &str, step: Option<i32>) -> Result<(), ApiError> {
    let fetched = state.fetcher.fetch(url).await.map_err(|error| {
        tracing::warn!("[photos] could not fetch {url}: {error}");
        ApiError::Detail(StatusCode::UNPROCESSABLE_ENTITY, format!("Failed to fetch image: {error}"))
    })?;
    add(state, tenant, recipe_id, fetched.bytes, &fetched.content_type, Some(url), step).await
}

/// Downloads a source's pictures into the recipe, the main one first. A picture the recipe
/// already has is skipped, and one that can't be had is logged and skipped. Returns how many
/// were added.
pub async fn save_from_source(state: &AppState, tenant: TenantId, recipe_id: i32, photos: &[PhotoRef]) -> usize {
    let mut saved = 0;
    for photo in photos.iter().take(MAX_PHOTOS) {
        let known: Result<bool, sqlx::Error> = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM recipe_photos WHERE tenant_id = $1 AND pho_recipe_id = $2 AND pho_source_url = $3)",
        )
        .bind(tenant.0)
        .bind(recipe_id)
        .bind(&photo.url)
        .fetch_one(&state.pool)
        .await;
        match known {
            Ok(false) => {}
            Ok(true) => continue,
            Err(error) => {
                tracing::warn!("[photos] recipe {recipe_id}: {error}");
                break;
            }
        }
        match download(state, tenant, recipe_id, &photo.url, photo.step).await {
            Ok(()) => saved += 1,
            Err(error) => tracing::warn!("[photos] recipe {recipe_id}: skipped {}: {error:?}", photo.url),
        }
    }
    saved
}

pub async fn list_photos(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidPath(recipe_id): ValidPath<i32>,
) -> Result<Json<Vec<PhotoOut>>, ApiError> {
    Ok(Json(list(&state, auth.tenant_id, recipe_id).await?))
}

#[derive(Deserialize)]
pub struct AddPhotoRequest {
    image_url: String,
}

/// `POST /recipes/{id}/photos`: adds the picture at an address.
pub async fn add_photo(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidPath(recipe_id): ValidPath<i32>,
    ValidJson(payload): ValidJson<AddPhotoRequest>,
) -> Result<Json<Vec<PhotoOut>>, ApiError> {
    // Checked first, so nothing is fetched for a recipe that isn't the household's.
    list(&state, auth.tenant_id, recipe_id).await?;
    download(&state, auth.tenant_id, recipe_id, &payload.image_url, None).await?;
    Ok(Json(list(&state, auth.tenant_id, recipe_id).await?))
}

/// `POST /recipes/{id}/photos/upload`: adds a picture from the user's device.
pub fn upload_route() -> MethodRouter<AppState> {
    post(upload_photo).layer(DefaultBodyLimit::max(MAX_UPLOAD_BYTES))
}

async fn upload_photo(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidPath(recipe_id): ValidPath<i32>,
    mut form: Multipart,
) -> Result<Json<Vec<PhotoOut>>, ApiError> {
    list(&state, auth.tenant_id, recipe_id).await?;
    let unreadable = |_| ApiError::bad_request("The upload could not be read.");
    while let Some(field) = form.next_field().await.map_err(unreadable)? {
        if field.name() != Some("file") {
            continue;
        }
        let media_type = field.content_type().unwrap_or("image/jpeg").to_owned();
        let bytes = field.bytes().await.map_err(unreadable)?.to_vec();
        add(&state, auth.tenant_id, recipe_id, bytes, &media_type, None, None).await?;
        return Ok(Json(list(&state, auth.tenant_id, recipe_id).await?));
    }
    Err(ApiError::invalid_field("file", "Field required"))
}

#[derive(Deserialize)]
pub struct PhotoChanges {
    /// Absent: leave it. Null: a photo of the whole recipe.
    #[serde(default, deserialize_with = "present")]
    step: Option<Option<i32>>,
    #[serde(default)]
    main: bool,
}

fn photo_not_found() -> ApiError {
    ApiError::not_found("Photo not found")
}

async fn photo_keys(pool: &PgPool, tenant: TenantId, recipe_id: i32, photo_id: i32) -> Result<(String, Option<String>), ApiError> {
    sqlx::query_as("SELECT pho_image_key, pho_thumbnail_key FROM recipe_photos WHERE pho_id = $1 AND pho_recipe_id = $2 AND tenant_id = $3")
        .bind(photo_id)
        .bind(recipe_id)
        .bind(tenant.0)
        .fetch_optional(pool)
        .await?
        .ok_or_else(photo_not_found)
}

async fn change_photo(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidPath((recipe_id, photo_id)): ValidPath<(i32, i32)>,
    ValidJson(changes): ValidJson<PhotoChanges>,
) -> Result<Json<Vec<PhotoOut>>, ApiError> {
    let tenant = auth.tenant_id;
    let (image_key, _) = photo_keys(&state.pool, tenant, recipe_id, photo_id).await?;
    if let Some(step) = changes.step {
        if step.is_some_and(|step| step < 1) {
            return Err(ApiError::invalid_field("step", "Steps are numbered from 1"));
        }
        sqlx::query("UPDATE recipe_photos SET pho_step = $3 WHERE pho_id = $1 AND tenant_id = $2")
            .bind(photo_id)
            .bind(tenant.0)
            .bind(step)
            .execute(&state.pool)
            .await?;
    }
    if changes.main {
        make_main(&state.pool, tenant, recipe_id, &image_key, false).await?;
    }
    Ok(Json(list(&state, tenant, recipe_id).await?))
}

/// The objects go first, as for a deleted recipe: if storage is down the photo stays and the
/// delete can be retried. Removing the main picture promotes the oldest other photo.
async fn delete_photo(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidPath((recipe_id, photo_id)): ValidPath<(i32, i32)>,
) -> Result<Json<Vec<PhotoOut>>, ApiError> {
    let tenant = auth.tenant_id;
    let (image_key, thumbnail_key) = photo_keys(&state.pool, tenant, recipe_id, photo_id).await?;
    let keys: Vec<&str> = [Some(image_key.as_str()), thumbnail_key.as_deref()].into_iter().flatten().collect();
    if let Err(error) = state.storage.delete(&keys).await {
        tracing::error!("[photos] photo {photo_id} not deleted: {error}");
        return Err(storage_unavailable());
    }
    let mut transaction = state.pool.begin().await?;
    sqlx::query("DELETE FROM recipe_photos WHERE pho_id = $1 AND tenant_id = $2")
        .bind(photo_id)
        .bind(tenant.0)
        .execute(&mut *transaction)
        .await?;
    sqlx::query(
        "UPDATE recipes SET (image_key, thumbnail_key) = (SELECT pho_image_key, pho_thumbnail_key FROM recipe_photos \
         WHERE pho_recipe_id = $1 AND tenant_id = $2 ORDER BY pho_id LIMIT 1), updated_at = now() AT TIME ZONE 'UTC' \
         WHERE id = $1 AND tenant_id = $2 AND image_key = $3",
    )
    .bind(recipe_id)
    .bind(tenant.0)
    .bind(&image_key)
    .execute(&mut *transaction)
    .await?;
    transaction.commit().await?;
    Ok(Json(list(&state, tenant, recipe_id).await?))
}

/// `PATCH` and `DELETE /recipes/{id}/photos/{photo_id}`.
pub fn photo_route() -> MethodRouter<AppState> {
    patch(change_photo).delete(delete_photo)
}

#[cfg(test)]
mod tests {
    use axum::http::{Method, StatusCode};
    use image::ImageFormat;
    use serde_json::{Value, json};

    use super::*;
    use crate::page_fetcher::PageFetcher;
    use crate::test_support::{StaticPage, TestDatabase, TestStorage, encoded_image, get, send, serve_pages};

    /// `(main, step)` of each photo, in order.
    fn shape(photos: &Value) -> Vec<(bool, Option<i64>)> {
        photos.as_array().unwrap().iter().map(|p| (p["is_main"].as_bool().unwrap(), p["step"].as_i64())).collect()
    }

    // ai: claude-sonnet-5-6 | 2026-12-29
    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL, TEST_MINIO_* (the local dev MinIO) and uv"]
    async fn keeps_a_sources_pictures_and_lets_them_be_rearranged_and_removed() {
        let database = TestDatabase::fresh().await;
        let bucket = TestStorage::fresh().await;
        let me = database.signed_in("ours", false).await;
        let other = database.signed_in("theirs", false).await;
        let recipe = database.recipe(me.tenant_id, "Meatloaf", None, &[]).await;
        let png = encoded_image(60, 40, ImageFormat::Png);
        let (port, _) = serve_pages(vec![
            StaticPage::ok("/a.png", "image/png", png.clone()),
            StaticPage::ok("/b.png", "image/png", png),
            StaticPage::status("/gone.png", 404),
        ])
        .await;
        let app = database.app_with_fetcher(bucket.storage.clone(), PageFetcher::for_tests(&[port], 1 << 20));
        let mut state = database.state();
        state.storage = bucket.storage.clone();
        state.fetcher = PageFetcher::for_tests(&[port], 1 << 20);
        let at = |name: &str| format!("http://127.0.0.1:{port}/{name}");
        let found = [
            PhotoRef { url: at("a.png"), step: None },
            PhotoRef { url: at("gone.png"), step: None },
            PhotoRef { url: at("b.png"), step: Some(2) },
        ];
        let tenant = TenantId(me.tenant_id);

        assert_eq!(save_from_source(&state, tenant, recipe, &found).await, 2, "one that can't be had is skipped");
        assert_eq!(save_from_source(&state, tenant, recipe, &found).await, 0, "nothing is stored twice");
        assert_eq!(save_from_source(&state, TenantId(other.tenant_id), recipe, &found).await, 0);
        assert_eq!(bucket.keys().await.len(), 4, "nothing is left over from the other household's attempt");

        let path = format!("/recipes/{recipe}/photos");
        let token = Some(me.token.as_str());
        let (status, photos) = get(&app, &path, token).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(shape(&photos), [(true, None), (false, Some(2))]);
        let (first, second) = (photos[0]["id"].as_i64().unwrap(), photos[1]["id"].as_i64().unwrap());
        for (method, url) in [(Method::GET, path.clone()), (Method::DELETE, format!("{path}/{first}"))] {
            let (status, _) = send(&app, method, &url, Some(&other.token), None, None).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{url}");
        }

        let change = json!({"main": true, "step": null});
        let (status, photos) = send(&app, Method::PATCH, &format!("{path}/{second}"), token, None, Some(change)).await;
        assert_eq!(status, StatusCode::OK, "{photos}");
        assert_eq!(shape(&photos), [(false, None), (true, None)]);
        let (_, saved) = get(&app, &format!("/recipes/{recipe}"), token).await;
        assert_eq!(saved["image_url"], photos[1]["url"]);
        assert_eq!(get(&app, photos[0]["url"].as_str().unwrap().trim_start_matches("/api"), token).await.0, StatusCode::OK);

        let (status, photos) = send(&app, Method::DELETE, &format!("{path}/{second}"), token, None, None).await;
        assert_eq!(status, StatusCode::OK, "{photos}");
        assert_eq!(shape(&photos), [(true, None)], "the other photo takes over as the main one");
        assert_eq!(bucket.keys().await.len(), 2);

        let (status, _) = send(&app, Method::DELETE, &format!("/recipes/{recipe}"), token, None, None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(bucket.keys().await.is_empty(), "deleting the recipe removes every photo");
        bucket.cleanup().await;
    }
}
