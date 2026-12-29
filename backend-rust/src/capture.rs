//! Recipe capture: `/capture/url`, `/capture/html`, `/capture/scan` and `/capture/image`.
//! Port of `backend/app/routes/capture.py` and `services/recipe_capture.py`.
//!
//! The order of work matters, because the slow steps (fetch, Claude, image upload) can't be
//! rolled back with the database: everything slow happens first, with no connection held,
//! and the database is written once, in one transaction, last. If that write fails the
//! image that was uploaded for it is removed again.

use axum::Json;
use axum::extract::{DefaultBodyLimit, Multipart, State};
use axum::http::StatusCode;
use axum::routing::{MethodRouter, post};
use chrono::Utc;
use reqwest::Url;
use serde::{Deserialize, Serialize};

use crate::app::AppState;
use crate::auth::{AuthContext, TenantId};
use crate::auto_tag;
use crate::email_scan::{self, PageToQueue, QueuedPage};
use crate::error::{ApiError, FieldIssue};
use crate::exclusions::Excluded;
use crate::extract::ValidJson;
use crate::extraction::{self, CaptureResult};
use crate::images::{METADATA_TITLE_CHARS, SUPPORTED_IMAGE_MEDIA_TYPES, StoreImageError, clipped, store_image};
use crate::page_fetcher::{FetchError, Fetched};
use crate::page_parser::{self, ParsedPage};
use crate::recipe_photos;
use crate::recipes::{NewRecipe, RecipeOut, RecipeRepository, recipe_out};
use crate::sources;
use crate::storage::StoredImages;

/// `source_url` and `source_image_url` are cut to this in upload metadata.
const METADATA_URL_CHARS: usize = 1024;
/// `MAX_CAPTURE_HTML_CHARS` in schemas.py: the most page HTML a client may send. Recipe pages
/// run 0.3-2 MB; this leaves headroom without letting one request hold an unbounded string.
const MAX_HTML_CHARS: usize = 5 * 1024 * 1024;
/// A request carrying that many characters, at up to 4 bytes each in UTF-8, plus the rest of the JSON.
const MAX_REQUEST_BYTES: usize = MAX_HTML_CHARS * 4 + 1024 * 1024;
/// The most a photo upload may be. Python sets no limit; one is needed so a request can't hold unbounded memory.
const MAX_UPLOAD_BYTES: usize = 25 * 1024 * 1024;
/// `CaptureHtmlRequest.url`'s `max_length`.
const MAX_PAGE_URL_CHARS: usize = 2048;

/// Statuses bot-protection layers (Cloudflare, Akamai, Dotdash Meredith's 402) answer
/// automated fetches with. Only these get the "use your browser" advice; a 404 or 500 means
/// something else and must not send the user off to the extension.
const BLOCKED_STATUSES: [u16; 4] = [401, 402, 403, 429];
const NOT_FOUND_STATUSES: [u16; 2] = [404, 410];

// ai: claude-sonnet-5-5 | 2026-12-18
/// Why a capture failed, in the terms the routes report. Details go to the log, never the client.
#[derive(Debug)]
enum CaptureError {
    /// The URL points at a private or local address (or isn't http(s)).
    UnsafeUrl,
    /// The page couldn't be fetched; `status` is set when the site answered with an HTTP error.
    Fetch { url: String, status: Option<u16> },
    /// Neither JSON-LD nor Claude produced a recipe.
    Extraction,
    /// The recipe couldn't be written to the database.
    Save,
    /// Something in our own process failed (a worker thread died).
    Internal,
}

/// `'https://www.seriouseats.com/x'` as `'seriouseats.com'`, for messages.
fn site_name(url: &str) -> String {
    let host = Url::parse(url).ok().and_then(|parsed| parsed.host_str().map(str::to_owned)).unwrap_or_else(|| "The site".to_owned());
    host.strip_prefix("www.").map(str::to_owned).unwrap_or(host)
}

fn fetch_error_message(url: &str, status: Option<u16>) -> String {
    let site = site_name(url);
    match status {
        None => format!("Failed to fetch URL: could not reach {site}."),
        Some(code) if BLOCKED_STATUSES.contains(&code) => format!(
            "{site} blocks automated downloads (HTTP {code}), so the app can't fetch this page itself. \
             Open the recipe in your browser and capture it with the Recipe Box Capture browser \
             extension, or upload a screenshot of the recipe instead."
        ),
        Some(code) if NOT_FOUND_STATUSES.contains(&code) => {
            format!("Failed to fetch URL: {site} says the page doesn't exist (HTTP {code}). Check the link.")
        }
        Some(code) => format!("Failed to fetch URL: {site} returned an error (HTTP {code}). Try again later."),
    }
}

impl From<CaptureError> for ApiError {
    fn from(error: CaptureError) -> Self {
        match error {
            CaptureError::UnsafeUrl => ApiError::bad_request("URL not allowed: it points to a private or local address."),
            CaptureError::Fetch { url, status } => ApiError::Detail(StatusCode::UNPROCESSABLE_ENTITY, fetch_error_message(&url, status)),
            CaptureError::Extraction => ApiError::Detail(StatusCode::UNPROCESSABLE_ENTITY, "Claude extraction failed.".to_owned()),
            CaptureError::Save => ApiError::Detail(StatusCode::INTERNAL_SERVER_ERROR, "Database error saving recipe".to_owned()),
            CaptureError::Internal => ApiError::Detail(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error.".to_owned()),
        }
    }
}

/// The page, or why it couldn't be had. A host that doesn't resolve is "could not reach"
/// (Python called it a blocked address, which it isn't).
async fn fetch_page(state: &AppState, url: &str) -> Result<Fetched, CaptureError> {
    state.fetcher.fetch(url).await.map_err(|error| match error {
        FetchError::NotAllowed => CaptureError::UnsafeUrl,
        FetchError::Status(code) => CaptureError::Fetch { url: url.to_owned(), status: Some(code) },
        other => {
            tracing::warn!("[capture] could not fetch {url}: {other}");
            CaptureError::Fetch { url: url.to_owned(), status: None }
        }
    })
}

/// Parsing a page is CPU-bound (megabytes of HTML), so it runs off the async workers.
async fn parse_page(html: String, final_url: String) -> Result<ParsedPage, CaptureError> {
    tokio::task::spawn_blocking(move || page_parser::parse_page_html(&html, &final_url)).await.map_err(|error| {
        tracing::error!("[capture] page parsing task failed: {error}");
        CaptureError::Internal
    })
}

// ai: claude-sonnet-5-6 | 2026-12-29
/// What only the page itself has: its notes block, and step pictures (from JSON-LD, with
/// their addresses made absolute) even when Claude read the text.
pub(crate) fn from_page(mut extracted: CaptureResult, page: &ParsedPage) -> CaptureResult {
    if page.notes.is_some() {
        extracted.notes = page.notes.clone();
    }
    if extracted.photos.is_empty()
        && let Some(jsonld) = &page.jsonld_recipe
    {
        extracted.photos = extraction::extract_from_jsonld(jsonld).photos;
    }
    for photo in &mut extracted.photos {
        photo.url = page_parser::join_url(&page.final_url, &photo.url);
    }
    extracted
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// JSON-LD when it has both ingredients and instructions, otherwise Claude reads the page text.
async fn extract(state: &AppState, source_url: &str, page: &ParsedPage) -> Result<CaptureResult, CaptureError> {
    if let Some(jsonld) = &page.jsonld_recipe {
        let extracted = extraction::extract_from_jsonld(jsonld);
        if extracted.ingredients.as_deref().is_some_and(|text| !text.is_empty())
            && extracted.instructions.as_deref().is_some_and(|text| !text.is_empty())
        {
            return Ok(from_page(extracted, page));
        }
        // JSON-LD was present but incomplete; Claude fills the gaps.
    }
    extraction::extract_from_text(&state.claude, &page.text).await.map(|extracted| from_page(extracted, page)).map_err(|error| {
        tracing::warn!("[capture] Extraction failed for {source_url}: {error}");
        CaptureError::Extraction
    })
}

/// The OG image first, then the JSON-LD one.
pub(crate) fn best_image_url(page: &ParsedPage) -> Option<String> {
    if let Some(og) = &page.og_image_url {
        return Some(og.clone());
    }
    let jsonld_image = page.jsonld_recipe.as_ref().and_then(page_parser::extract_jsonld_image_url)?;
    Some(page_parser::join_url(&page.final_url, &jsonld_image))
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// Downloads the page's image into storage. Never fatal: `None` means "link the external
/// URL instead".
pub(crate) async fn store_page_image(
    state: &AppState,
    tenant: TenantId,
    image_url: &str,
    title: &str,
    source_url: &str,
) -> Option<StoredImages> {
    let fetched = match state.fetcher.fetch(image_url).await {
        Ok(fetched) => fetched,
        Err(error) => {
            tracing::warn!("[capture] Image download failed for {image_url} ({error}); linking it instead");
            return None;
        }
    };
    if !SUPPORTED_IMAGE_MEDIA_TYPES.contains(&fetched.content_type.as_str()) {
        tracing::warn!("[capture] Image at {image_url} has unsupported type '{}'; linking it instead", fetched.content_type);
        return None;
    }
    let (title, source_url, image_url_clipped) =
        (clipped(title, METADATA_TITLE_CHARS), clipped(source_url, METADATA_URL_CHARS), clipped(image_url, METADATA_URL_CHARS));
    let captured_at = Utc::now().to_rfc3339();
    let metadata = [
        ("recipe-title", title.as_str()),
        ("source-type", "web"),
        ("source-url", source_url.as_str()),
        ("source-image-url", image_url_clipped.as_str()),
        ("captured-at", captured_at.as_str()),
        ("app-name", "recipe-box"),
    ];
    match store_image(state, tenant, fetched.bytes, &fetched.content_type, &metadata).await {
        Ok(stored) => Some(stored),
        Err(error) => {
            tracing::warn!("[capture] Image store failed for {image_url} ({error:?}); linking it instead");
            None
        }
    }
}

/// Removes an uploaded image whose recipe was never saved, so it isn't orphaned in storage.
pub(crate) async fn discard_image(state: &AppState, stored: &StoredImages) {
    if let Err(error) = state.storage.delete(&[&stored.image_key, &stored.thumbnail_key]).await {
        tracing::warn!("[capture] Could not remove orphaned image {}: {error}", stored.image_key);
    }
}

pub(crate) fn new_recipe(
    extracted: CaptureResult,
    source_url: Option<String>,
    source_type: &str,
    source_originator: Option<String>,
) -> NewRecipe {
    NewRecipe {
        title: extracted.title,
        description: extracted.description,
        ingredients: extracted.ingredients,
        instructions: extracted.instructions,
        servings: extracted.servings,
        prep_time: extracted.prep_time,
        cook_time: extracted.cook_time,
        source_url,
        source_type: source_type.to_owned(),
        source_originator,
        notes: extracted.notes,
        image_key: None,
        thumbnail_key: None,
        image_url: None,
    }
}

/// Stores the recipe (and, for a page, its source tag) in one transaction. If that fails the
/// uploaded image is removed, since nothing will ever reference it.
async fn save(
    state: &AppState,
    tenant: TenantId,
    mut recipe: NewRecipe,
    source_name: Option<&str>,
    tag_ids: &[i32],
    stored: Option<&StoredImages>,
) -> Result<i32, CaptureError> {
    if let Some(stored) = stored {
        recipe.image_key = Some(stored.image_key.clone());
        recipe.thumbnail_key = Some(stored.thumbnail_key.clone());
        recipe.image_url = None;
    }
    let outcome = async {
        let mut transaction = state.pool.begin().await?;
        let mut ids = tag_ids.to_vec();
        if let Some(name) = source_name.filter(|name| !name.is_empty())
            && let Some(source_tag) = sources::get_or_create_source_tag(&mut transaction, tenant, name).await?
        {
            ids.push(source_tag);
        }
        let recipe_id = RecipeRepository::create_in(&mut transaction, tenant, &recipe, &ids).await?;
        transaction.commit().await?;
        Ok::<i32, sqlx::Error>(recipe_id)
    }
    .await;
    match outcome {
        Ok(recipe_id) => {
            auto_tag::spawn(state, tenant, vec![recipe_id]);
            Ok(recipe_id)
        }
        Err(error) => {
            tracing::error!("[capture] Database save failed for {:?}: {error}", recipe.source_url);
            if let Some(stored) = stored {
                discard_image(state, stored).await;
            }
            Err(CaptureError::Save)
        }
    }
}

/// After the save: tag the stored objects with the recipe id (best effort) and return the recipe.
async fn finish(state: &AppState, tenant: TenantId, recipe_id: i32, stored: Option<&StoredImages>) -> Result<Json<RecipeOut>, ApiError> {
    if let Some(stored) = stored {
        state.storage.tag_with_recipe_id(&[&stored.image_key, &stored.thumbnail_key], recipe_id).await;
    }
    tracing::info!("[capture] Saved recipe {recipe_id}");
    Ok(Json(recipe_out(state, tenant, recipe_id).await?))
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// The pipeline both page routes share, after the page is in hand.
async fn capture_page(
    state: &AppState,
    tenant: TenantId,
    source_url: &str,
    page: ParsedPage,
    tag_ids: &[i32],
) -> Result<Json<RecipeOut>, ApiError> {
    let extracted = extract(state, source_url, &page).await?;
    let source_name = sources::resolve_source_name(&page.final_url, page.jsonld_recipe.as_ref());
    let image_url = best_image_url(&page);
    let stored = match &image_url {
        Some(url) => store_page_image(state, tenant, url, &extracted.title, source_url).await,
        None => None,
    };

    let photos = extracted.photos.clone();
    let mut recipe = new_recipe(extracted, Some(source_url.to_owned()), "web", source_name.clone().filter(|name| !name.is_empty()));
    if stored.is_none() {
        recipe.image_url = image_url;
    }
    let recipe_id = save(state, tenant, recipe, source_name.as_deref(), tag_ids, stored.as_ref()).await?;
    recipe_photos::save_from_source(state, tenant, recipe_id, &photos).await;
    finish(state, tenant, recipe_id, stored.as_ref()).await
}

#[derive(Deserialize)]
pub struct CaptureUrlRequest {
    url: String,
    #[serde(default)]
    tag_ids: Vec<i32>,
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// `POST /capture/url`: fetch the page server-side, read the recipe, store its image, save it.
pub async fn capture_from_url(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidJson(payload): ValidJson<CaptureUrlRequest>,
) -> Result<Json<RecipeOut>, ApiError> {
    tracing::info!("[capture] Starting URL capture for {}", payload.url);
    let fetched = fetch_page(&state, &payload.url).await?;
    let page = parse_page(fetched.text(), fetched.final_url.to_string()).await?;
    capture_page(&state, auth.tenant_id, &payload.url, page, &payload.tag_ids).await
}

#[derive(Deserialize)]
pub struct ReviewRequest {
    url: String,
}

#[derive(Serialize)]
pub struct ReviewResponse {
    /// `queued`, `duplicate` or `excluded`.
    status: &'static str,
    title: String,
    /// Why a duplicate was left out.
    reason: Option<String>,
}

// ai: claude-sonnet-5-5 | 2026-12-23
/// `POST /capture/review`: fetch the page and read its recipe like `/capture/url`, but put it in
/// the review queue (`/email/candidates`) instead of the book, unless the book or the queue
/// already has it. The picture is only downloaded when the candidate is kept.
pub async fn capture_for_review(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidJson(payload): ValidJson<ReviewRequest>,
) -> Result<(StatusCode, Json<ReviewResponse>), ApiError> {
    tracing::info!("[capture] Starting review capture for {}", payload.url);
    let fetched = fetch_page(&state, &payload.url).await?;
    let page = parse_page(fetched.text(), fetched.final_url.to_string()).await?;
    let extracted = extract(&state, &payload.url, &page).await?;
    // ai: claude-sonnet-5-6 | 2026-12-28
    if let Some(word) = Excluded::load(&state.pool, auth.tenant_id).await?.word_in(&extracted.title) {
        let reason = Some(format!("Title has the excluded word \"{word}\""));
        return Ok((StatusCode::OK, Json(ReviewResponse { status: "excluded", title: extracted.title, reason })));
    }
    let image_url = best_image_url(&page);
    let site_name = sources::resolve_source_name(&page.final_url, page.jsonld_recipe.as_ref()).filter(|name| !name.is_empty());
    let to_queue = PageToQueue { source_url: &payload.url, image_url: image_url.as_deref(), site_name: site_name.as_deref() };
    let queued = email_scan::queue_page_candidate(&state.pool, auth.tenant_id, to_queue, &extracted).await.map_err(|error| {
        tracing::error!("[capture] Could not queue {} for review: {error}", payload.url);
        ApiError::from(CaptureError::Save)
    })?;
    Ok(match queued {
        QueuedPage::Queued => (StatusCode::CREATED, Json(ReviewResponse { status: "queued", title: extracted.title, reason: None })),
        QueuedPage::Duplicate(reason) => {
            (StatusCode::OK, Json(ReviewResponse { status: "duplicate", title: extracted.title, reason: Some(reason) }))
        }
    })
}

#[derive(Deserialize)]
pub struct CaptureHtmlRequest {
    url: String,
    html: String,
    #[serde(default)]
    tag_ids: Vec<i32>,
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// `CaptureHtmlRequest`'s constraints: the URL is trimmed, http(s), at most 2048 characters;
/// the HTML is 1 character to 5 Mi characters. Returns the trimmed URL.
fn validate_html_request(payload: &CaptureHtmlRequest) -> Result<String, ApiError> {
    let url = payload.url.trim().to_owned();
    let mut issues = Vec::new();
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        issues.push(FieldIssue::body_field("url", "String should match pattern '^https?://'"));
    } else if url.chars().count() > MAX_PAGE_URL_CHARS {
        issues.push(FieldIssue::body_field("url", format!("String should have at most {MAX_PAGE_URL_CHARS} characters")));
    }
    if payload.html.is_empty() {
        issues.push(FieldIssue::body_field("html", "String should have at least 1 character"));
    } else if payload.html.chars().count() > MAX_HTML_CHARS {
        issues.push(FieldIssue::body_field("html", format!("String should have at most {MAX_HTML_CHARS} characters")));
    }
    if issues.is_empty() { Ok(url) } else { Err(ApiError::Validation(issues)) }
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// `POST /capture/html`: capture from page HTML the caller's own browser already loaded (the
/// extension), for sites that refuse server-side fetches. The page itself is never fetched,
/// only its image, through the same guarded fetcher as every other fetch.
pub async fn capture_from_html(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidJson(payload): ValidJson<CaptureHtmlRequest>,
) -> Result<Json<RecipeOut>, ApiError> {
    let url = validate_html_request(&payload)?;
    tracing::info!("[capture] Starting HTML capture for {url} ({} chars)", payload.html.chars().count());
    let page = parse_page(payload.html, url.clone()).await?;
    capture_page(&state, auth.tenant_id, &url, page, &payload.tag_ids).await
}

#[derive(Deserialize)]
pub struct ScanRequest {
    url: Option<String>,
    html: Option<String>,
    base_url: Option<String>,
}

#[derive(Serialize)]
pub struct ScannedLink {
    url: String,
    title: Option<String>,
    same_origin: bool,
    /// Could be a recipe page (see `page_parser::PageLink`).
    likely_recipe: bool,
    /// This address is already the source of a recipe in the household's book.
    already_have: bool,
    /// The household's excluded word the link's title or address contains.
    excluded_word: Option<String>,
}

#[derive(Serialize)]
pub struct ScanResponse {
    links: Vec<ScannedLink>,
    total: usize,
    source_url: Option<String>,
}

fn unprocessable(message: &str) -> ApiError {
    ApiError::Detail(StatusCode::UNPROCESSABLE_ENTITY, message.to_owned())
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// `POST /capture/scan`: the links on a page (fetched from `url`, or given as `html` with its
/// `base_url`), for the bulk-capture review, marking the ones that look like recipe pages and
/// the ones already in the book. Nothing is saved.
pub async fn scan_for_links(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidJson(payload): ValidJson<ScanRequest>,
) -> Result<Json<ScanResponse>, ApiError> {
    let url = payload.url.filter(|url| !url.is_empty());
    let html = payload.html.filter(|html| !html.is_empty());
    if url.is_none() && html.is_none() {
        return Err(unprocessable("Provide either 'url' or 'html'."));
    }
    let base_url = payload.base_url.filter(|base| !base.is_empty());
    if html.is_some() && base_url.is_none() {
        return Err(unprocessable("'base_url' is required when providing 'html'."));
    }

    let (html, source_url) = match (url, html, base_url) {
        (_, Some(html), Some(base)) => (html, base),
        (Some(url), None, _) => {
            let fetched = state.fetcher.fetch(&url).await.map_err(|error| match error {
                FetchError::NotAllowed => {
                    tracing::warn!("[scan] Blocked fetch of {url}");
                    ApiError::bad_request("URL not allowed: it points to a private or local address.")
                }
                other => {
                    tracing::warn!("[scan] Failed to fetch {url}: {other}");
                    unprocessable("Failed to fetch URL.")
                }
            })?;
            (fetched.text(), fetched.final_url.to_string())
        }
        _ => return Err(unprocessable("Provide either 'url' or 'html'.")),
    };

    let base = source_url.clone();
    let links = tokio::task::spawn_blocking(move || page_parser::extract_links(&html, &base)).await.map_err(|error| {
        tracing::error!("[scan] Link extraction failed for {source_url}: {error}");
        ApiError::Detail(StatusCode::INTERNAL_SERVER_ERROR, "Failed to extract links from the page.".to_owned())
    })?;
    let addresses: Vec<&str> = links.iter().map(|link| link.url.as_str()).collect();
    let known: std::collections::HashSet<String> =
        sqlx::query_scalar("SELECT source_url FROM recipes WHERE tenant_id = $1 AND source_url = ANY($2)")
            .bind(auth.tenant_id.0)
            .bind(&addresses)
            .fetch_all(&state.pool)
            .await?
            .into_iter()
            .collect();
    let excluded = Excluded::load(&state.pool, auth.tenant_id).await?;
    let links: Vec<ScannedLink> = links
        .into_iter()
        .map(|link| ScannedLink {
            // ai: claude-sonnet-5-6 | 2026-12-28
            // Some link texts are only "Read more", so the address is read too.
            excluded_word: link
                .title
                .as_deref()
                .and_then(|title| excluded.word_in(title))
                .or_else(|| {
                    excluded.word_in(&link.url.trim_end_matches('/').rsplit('/').next().unwrap_or_default().replace(['-', '_'], " "))
                })
                .map(str::to_owned),
            already_have: known.contains(&link.url),
            url: link.url,
            title: link.title,
            same_origin: link.same_origin,
            likely_recipe: link.likely_recipe,
        })
        .collect();
    Ok(Json(ScanResponse { total: links.len(), links, source_url: Some(source_url) }))
}

/// `tag_ids` form field: a comma-separated list; entries that aren't plain digits are skipped.
fn parse_tag_ids(field: &str) -> Vec<i32> {
    field
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty() && entry.chars().all(|c| c.is_ascii_digit()))
        .filter_map(|entry| entry.parse().ok())
        .collect()
}

/// The multipart form of `/capture/image` and `/capture/file`.
struct Upload {
    bytes: Vec<u8>,
    /// The file part's `Content-Type`, when the browser sent one.
    media_type: Option<String>,
    /// The file's name as the browser gave it.
    file_name: Option<String>,
    tag_ids: Vec<i32>,
}

fn bad_form(error: axum::extract::multipart::MultipartError) -> ApiError {
    ApiError::Validation(vec![FieldIssue::new("body", error.body_text())])
}

async fn read_upload(mut form: Multipart) -> Result<Upload, ApiError> {
    let mut file: Option<(Vec<u8>, Option<String>, Option<String>)> = None;
    let mut tag_ids = Vec::new();
    while let Some(field) = form.next_field().await.map_err(bad_form)? {
        match field.name() {
            Some("file") => {
                let media_type = field.content_type().map(str::to_owned).filter(|kind| !kind.is_empty());
                let file_name = field.file_name().map(str::to_owned).filter(|name| !name.is_empty());
                file = Some((field.bytes().await.map_err(bad_form)?.to_vec(), media_type, file_name));
            }
            Some("tag_ids") => tag_ids = parse_tag_ids(&field.text().await.map_err(bad_form)?),
            _ => {}
        }
    }
    let (bytes, media_type, file_name) = file.ok_or_else(|| ApiError::invalid_field("file", "Field required"))?;
    Ok(Upload { bytes, media_type, file_name, tag_ids })
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// `POST /capture/image`: a photo or scan goes to Claude vision, is stored, and is saved as a recipe.
pub async fn capture_from_image(State(state): State<AppState>, auth: AuthContext, form: Multipart) -> Result<Json<RecipeOut>, ApiError> {
    let upload = read_upload(form).await?;
    // A part with no type is taken for a JPEG, as the Python route does.
    let media_type = upload.media_type.clone().unwrap_or_else(|| "image/jpeg".to_owned());
    if !SUPPORTED_IMAGE_MEDIA_TYPES.contains(&media_type.as_str()) {
        return Err(ApiError::Detail(StatusCode::UNSUPPORTED_MEDIA_TYPE, format!("Unsupported media type: {media_type}")));
    }

    let extracted = extraction::extract_from_image(&state.claude, &upload.bytes, &media_type).await.map_err(|error| {
        tracing::warn!("[capture:image] Claude extraction failed: {error}");
        ApiError::from(CaptureError::Extraction)
    })?;

    let title = clipped(&extracted.title, METADATA_TITLE_CHARS);
    let captured_at = Utc::now().to_rfc3339();
    let metadata =
        [("recipe-title", title.as_str()), ("source-type", "image"), ("captured-at", captured_at.as_str()), ("app-name", "recipe-box")];
    let stored = store_image(&state, auth.tenant_id, upload.bytes, &media_type, &metadata)
        .await
        .map_err(|error: StoreImageError| error.into_api_error("image capture"))?;

    let recipe = new_recipe(extracted, None, "image", None);
    let recipe_id = save(&state, auth.tenant_id, recipe, None, &upload.tag_ids, Some(&stored)).await?;
    finish(&state, auth.tenant_id, recipe_id, Some(&stored)).await
}

/// What kind of document an uploaded file is.
#[derive(Debug, PartialEq, Eq)]
enum FileKind {
    Pdf,
    Text,
}

// ai: claude-sonnet-5-5 | 2026-12-19
/// A PDF or a text file, by the type the browser sent, or by the file's extension when it sent
/// none (browsers often send nothing, or `application/octet-stream`, for `.md`). `None` for
/// anything else, including photos: those go to `/capture/image`.
fn file_kind(media_type: Option<&str>, file_name: Option<&str>) -> Option<FileKind> {
    let media_type = media_type.map(|kind| kind.split(';').next().unwrap_or(kind).trim().to_ascii_lowercase());
    match media_type.as_deref() {
        Some("application/pdf") => return Some(FileKind::Pdf),
        Some("text/plain" | "text/markdown") => return Some(FileKind::Text),
        Some("" | "application/octet-stream") | None => {}
        Some(_) => return None,
    }
    let extension = file_name?.rsplit_once('.')?.1.to_ascii_lowercase();
    match extension.as_str() {
        "pdf" => Some(FileKind::Pdf),
        "txt" | "md" | "markdown" => Some(FileKind::Text),
        _ => None,
    }
}

/// Claude takes a PDF up to 32 MB in a request, and the file travels base64-encoded (a third larger).
const MAX_PDF_BYTES: usize = 20 * 1024 * 1024;
/// How much of a file's name the card shows as the recipe's originator.
const ORIGINATOR_CHARS: usize = 100;

// ai: claude-sonnet-5-5 | 2026-12-19
/// A file's name as a source name: no folders, no extension (`C:\recipes\Grandma's soup.pdf`
/// gives `Grandma's soup`). `None` when nothing is left.
fn file_originator(file_name: &str) -> Option<String> {
    let base = file_name.rsplit(['/', '\\']).next().unwrap_or(file_name);
    let stem = base.rsplit_once('.').map_or(base, |(stem, _)| stem).trim();
    let name = clipped(stem, ORIGINATOR_CHARS);
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

// ai: claude-sonnet-5-5 | 2026-12-19
/// `POST /capture/file`: a PDF (sent to Claude as a document) or a text file (read as text) is
/// saved as a recipe whose source is the file, named by its file name. The file itself is not
/// kept, only the recipe read from it.
pub async fn capture_from_file(State(state): State<AppState>, auth: AuthContext, form: Multipart) -> Result<Json<RecipeOut>, ApiError> {
    let upload = read_upload(form).await?;
    let Some(kind) = file_kind(upload.media_type.as_deref(), upload.file_name.as_deref()) else {
        return Err(ApiError::Detail(StatusCode::UNSUPPORTED_MEDIA_TYPE, "Unsupported file type. Use a PDF or a text file.".to_owned()));
    };
    if upload.bytes.is_empty() {
        return Err(unprocessable("The file is empty."));
    }

    let outcome = match kind {
        FileKind::Pdf => {
            if upload.bytes.len() > MAX_PDF_BYTES {
                return Err(ApiError::Detail(StatusCode::PAYLOAD_TOO_LARGE, "That PDF is over 20 MB.".to_owned()));
            }
            extraction::extract_from_pdf(&state.claude, &upload.bytes).await
        }
        FileKind::Text => {
            let Ok(text) = String::from_utf8(upload.bytes) else {
                return Err(unprocessable("The file is not UTF-8 text."));
            };
            if text.trim().is_empty() {
                return Err(unprocessable("The file is empty."));
            }
            extraction::extract_from_text(&state.claude, &text).await
        }
    };
    let extracted = outcome.map_err(|error| {
        tracing::warn!("[capture:file] Claude extraction failed: {error}");
        ApiError::from(CaptureError::Extraction)
    })?;

    let originator = upload.file_name.as_deref().and_then(file_originator);
    let recipe = new_recipe(extracted, None, "file", originator);
    let recipe_id = save(&state, auth.tenant_id, recipe, None, &upload.tag_ids, None).await?;
    finish(&state, auth.tenant_id, recipe_id, None).await
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// The capture routes, with the body sizes each needs: a page's HTML or a photo is far over
/// axum's 2 MB default.
pub fn routes() -> axum::Router<AppState> {
    let sized = |handler: MethodRouter<AppState>, limit: usize| handler.layer(DefaultBodyLimit::max(limit));
    axum::Router::new()
        .route("/capture/url", post(capture_from_url))
        .route("/capture/review", post(capture_for_review))
        .route("/capture/html", sized(post(capture_from_html), MAX_REQUEST_BYTES))
        .route("/capture/scan", sized(post(scan_for_links), MAX_REQUEST_BYTES))
        .route("/capture/image", sized(post(capture_from_image), MAX_UPLOAD_BYTES + 1024 * 1024))
        .route("/capture/file", sized(post(capture_from_file), MAX_UPLOAD_BYTES + 1024 * 1024))
}

#[cfg(test)]
mod tests {
    use axum::Router;
    use axum::http::{Method, StatusCode};
    use image::ImageFormat;
    use serde_json::{Value, json};

    use crate::page_fetcher::PageFetcher;
    use crate::test_support::{
        StaticPage, TestDatabase, TestStorage, claude_at, encoded_image, fake_api, get, send, send_form, serve_pages,
    };

    const FULL_JSONLD: &str = r#"{"@type": "Recipe", "name": "Site Pie", "publisher": {"name": "The Blog Co"},
        "recipeIngredient": ["2 cups flour"], "recipeInstructions": ["Mix.", "Bake."], "recipeYield": "8",
        "prepTime": "PT15M", "cookTime": "PT1H"}"#;

    fn page(jsonld: Option<&str>, og_image: Option<&str>, body: &str) -> String {
        let jsonld = jsonld.map(|data| format!(r#"<script type="application/ld+json">{data}</script>"#)).unwrap_or_default();
        let og = og_image.map(|url| format!(r#"<meta property="og:image" content="{url}">"#)).unwrap_or_default();
        format!("<html><head><title>T</title>{og}{jsonld}</head><body><nav>Menu</nav><main>{body}</main></body></html>")
    }

    fn claude_says(text: &str) -> (u16, Value) {
        (200, json!({"content": [{"type": "text", "text": text}], "stop_reason": "end_turn"}))
    }

    async fn recipe_count(database: &TestDatabase) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM recipes").fetch_one(&database.pool).await.unwrap()
    }

    fn tag_names(recipe: &Value) -> Vec<String> {
        let mut names: Vec<String> =
            recipe["tags"].as_array().unwrap().iter().map(|tag| tag["name"].as_str().unwrap().to_owned()).collect();
        names.sort();
        names
    }

    fn url_body(port: u16, path: &str) -> Value {
        json!({"url": format!("http://127.0.0.1:{port}{path}")})
    }

    /// A router whose fetcher may reach the stand-in site on `port`, with Claude at `claude`.
    fn app_for(database: &TestDatabase, bucket: &TestStorage, claude_url: Option<&str>, port: u16) -> Router {
        let claude = claude_at(claude_url.unwrap_or("http://127.0.0.1:1"));
        database.app_with_all(bucket.storage.clone(), claude, PageFetcher::for_tests(&[port], 1 << 20))
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL, TEST_MINIO_* (the local dev MinIO) and uv"]
    async fn captures_a_page_with_a_complete_json_ld_recipe_without_calling_claude() {
        let database = TestDatabase::fresh().await;
        let bucket = TestStorage::fresh().await;
        let me = database.signed_in("ours", false).await;
        let other = database.signed_in("theirs", false).await;
        let mine = database.tag(me.tenant_id, None, "Dinner", "dinner").await;
        let foreign = database.tag(other.tenant_id, None, "Foreign", "foreign").await;
        let (port, requested) = serve_pages(vec![
            StaticPage::ok("/recipe", "text/html; charset=utf-8", page(Some(FULL_JSONLD), Some("/pie.png"), "<h1>Pie</h1>")),
            StaticPage::ok("/pie.png", "image/png", encoded_image(800, 400, ImageFormat::Png)),
        ])
        .await;
        let (claude_url, claude_seen) = fake_api(vec![claude_says("{}")]).await;
        let app = app_for(&database, &bucket, Some(&claude_url), port);
        let token = Some(me.token.as_str());
        let source_url = format!("http://127.0.0.1:{port}/recipe");

        let (status, recipe) =
            send(&app, Method::POST, "/capture/url", token, None, Some(json!({"url": source_url, "tag_ids": [mine, foreign, 999_999]})))
                .await;

        assert_eq!(status, StatusCode::OK, "{recipe}");
        assert_eq!(recipe["title"], "Site Pie");
        assert_eq!(recipe["ingredients"], "2 cups flour");
        assert_eq!(recipe["instructions"], "1. Mix.\n2. Bake.");
        assert_eq!(
            (recipe["servings"].as_str(), recipe["prep_time"].as_str(), recipe["cook_time"].as_str()),
            (Some("8"), Some("15 minutes"), Some("1 hour"))
        );
        assert_eq!((recipe["source_type"].as_str(), recipe["source_url"].as_str()), (Some("web"), Some(source_url.as_str())));
        assert_eq!(recipe["source_originator"], "The Blog Co", "the card names the site the way its source tag does");
        assert_eq!(tag_names(&recipe), ["Dinner", "The Blog Co"], "the household's tag, the source tag, not another household's");
        assert!(claude_seen.lock().unwrap().is_empty(), "complete JSON-LD needs no Claude call");
        assert_eq!(*requested.lock().unwrap(), ["/recipe", "/pie.png"]);

        let image_url = recipe["image_url"].as_str().unwrap();
        assert!(
            image_url.starts_with(&format!("/api/images/tenants/{}/originals/", me.tenant_id)) && image_url.ends_with(".png"),
            "{image_url}"
        );
        assert!(recipe["thumbnail_url"].as_str().unwrap().contains("/thumbnails/"));
        let keys = bucket.keys().await;
        assert_eq!(keys.len(), 2);
        let tags = bucket.storage.client().get_object_tagging().bucket(bucket.storage.bucket()).key(&keys[0]).send().await.unwrap();
        assert_eq!(tags.tag_set()[0].value(), recipe["id"].to_string());
        let head = bucket.storage.client().head_object().bucket(bucket.storage.bucket()).key(&keys[0]).send().await.unwrap();
        let metadata = head.metadata().unwrap();
        assert_eq!((metadata["source-type"].as_str(), metadata["recipe-title"].as_str()), ("web", "Site Pie"));
        assert_eq!(metadata["source-url"], source_url);

        // A second capture from the same site reuses the Source category and tag.
        let (status, _) = send(&app, Method::POST, "/capture/url", token, None, Some(url_body(port, "/recipe"))).await;
        assert_eq!(status, StatusCode::OK);
        let (categories, tags): (i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM tag_categories WHERE tenant_id = $1 AND slug = 'source'), \
             (SELECT count(*) FROM tags WHERE tenant_id = $1 AND name = 'The Blog Co')",
        )
        .bind(me.tenant_id)
        .fetch_one(&database.pool)
        .await
        .unwrap();
        assert_eq!((categories, tags), (1, 1));
        assert_eq!(recipe_count(&database).await, 2);
        bucket.cleanup().await;
    }

    // ai: claude-sonnet-5-5 | 2026-12-23
    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL, TEST_MINIO_* (the local dev MinIO) and uv"]
    async fn a_page_sent_for_review_waits_in_the_queue_until_kept_and_is_skipped_when_already_known() {
        let database = TestDatabase::fresh().await;
        let bucket = TestStorage::fresh().await;
        let me = database.signed_in("ours", false).await;
        let renamed = FULL_JSONLD.replace("Site Pie", "Same Pie Other Name");
        let (port, _) = serve_pages(vec![
            StaticPage::ok("/recipe", "text/html; charset=utf-8", page(Some(FULL_JSONLD), Some("/pie.png"), "<h1>Pie</h1>")),
            StaticPage::ok("/renamed", "text/html; charset=utf-8", page(Some(&renamed), None, "<h1>Pie</h1>")),
            StaticPage::ok("/pie.png", "image/png", encoded_image(800, 400, ImageFormat::Png)),
        ])
        .await;
        let app = app_for(&database, &bucket, None, port);
        let token = Some(me.token.as_str());
        let source_url = format!("http://127.0.0.1:{port}/recipe");

        // Queued: nothing is in the book or in storage yet.
        let (status, queued) = send(&app, Method::POST, "/capture/review", token, None, Some(url_body(port, "/recipe"))).await;
        assert_eq!((status, queued), (StatusCode::CREATED, json!({"status": "queued", "title": "Site Pie", "reason": null})));
        assert_eq!((recipe_count(&database).await, bucket.keys().await.len()), (0, 0));
        let (_, waiting) = get(&app, "/email/candidates", token).await;
        assert_eq!(waiting.as_array().unwrap().len(), 1, "{waiting}");
        assert_eq!(
            (waiting[0]["title"].as_str(), waiting[0]["source_url"].as_str(), waiting[0]["source_sender"].as_str()),
            (Some("Site Pie"), Some(source_url.as_str()), None)
        );

        // The same page, or another page with the same ingredients, is left out.
        let (status, again) = send(&app, Method::POST, "/capture/review", token, None, Some(url_body(port, "/recipe"))).await;
        assert_eq!((status, again["status"].as_str()), (StatusCode::OK, Some("duplicate")));
        assert!(again["reason"].as_str().unwrap().contains("waiting in the review queue"), "{again}");
        let (status, same) = send(&app, Method::POST, "/capture/review", token, None, Some(url_body(port, "/renamed"))).await;
        assert_eq!((status, same["status"].as_str()), (StatusCode::OK, Some("duplicate")));
        assert!(same["reason"].as_str().unwrap().contains("same ingredients"), "{same}");
        assert_eq!(get(&app, "/email/candidates", token).await.1.as_array().unwrap().len(), 1);

        // Keeping it makes the recipe, with the page's source, its site's tag and its picture stored.
        let path = format!("/email/candidates/{}/import", waiting[0]["id"]);
        let (status, recipe) = send(&app, Method::POST, &path, token, None, None).await;
        assert_eq!(status, StatusCode::CREATED, "{recipe}");
        assert_eq!((recipe["source_type"].as_str(), recipe["source_url"].as_str()), (Some("web"), Some(source_url.as_str())));
        assert_eq!(recipe["source_originator"], "The Blog Co");
        assert_eq!(tag_names(&recipe), ["The Blog Co"]);
        assert_eq!(recipe["ingredients"], "2 cups flour");
        assert!(recipe["image_url"].as_str().unwrap().starts_with(&format!("/api/images/tenants/{}/originals/", me.tenant_id)));
        assert_eq!(bucket.keys().await.len(), 2);
        assert_eq!(get(&app, "/email/candidates", token).await.1, json!([]));
        let (status, conflict) = send(&app, Method::POST, &path, token, None, None).await;
        assert_eq!((status, conflict), (StatusCode::CONFLICT, json!({"detail": "Candidate already imported."})));
        assert_eq!(recipe_count(&database).await, 1);

        // Now the book has the page, so it is not queued again.
        let (status, known) = send(&app, Method::POST, "/capture/review", token, None, Some(url_body(port, "/recipe"))).await;
        assert_eq!((status, known["status"].as_str()), (StatusCode::OK, Some("duplicate")));
        assert!(known["reason"].as_str().unwrap().contains("already in your recipe book"), "{known}");
        bucket.cleanup().await;
    }

    // ai: claude-sonnet-5-5 | 2026-12-23
    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL, TEST_MINIO_* (the local dev MinIO) and uv"]
    async fn a_page_in_the_review_queue_can_be_discarded_and_other_households_never_see_it() {
        let database = TestDatabase::fresh().await;
        let bucket = TestStorage::fresh().await;
        let me = database.signed_in("ours", false).await;
        let other = database.signed_in("theirs", false).await;
        let (port, _) =
            serve_pages(vec![StaticPage::ok("/recipe", "text/html; charset=utf-8", page(Some(FULL_JSONLD), None, "<h1>Pie</h1>"))]).await;
        let app = app_for(&database, &bucket, None, port);

        let (status, _) = send(&app, Method::POST, "/capture/review", Some(me.token.as_str()), None, Some(url_body(port, "/recipe"))).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(get(&app, "/email/candidates", Some(other.token.as_str())).await.1, json!([]));
        let (_, waiting) = get(&app, "/email/candidates", Some(me.token.as_str())).await;
        let path = format!("/email/candidates/{}", waiting[0]["id"]);

        let (status, _) = send(&app, Method::DELETE, &path, Some(other.token.as_str()), None, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "another household cannot discard it");
        let (status, _) = send(&app, Method::DELETE, &path, Some(me.token.as_str()), None, None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(get(&app, "/email/candidates", Some(me.token.as_str())).await.1, json!([]));
        assert_eq!(recipe_count(&database).await, 0);
        bucket.cleanup().await;
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL, TEST_MINIO_* (the local dev MinIO) and uv"]
    async fn a_page_without_a_complete_recipe_goes_to_claude_and_a_bad_image_is_linked_not_stored() {
        let database = TestDatabase::fresh().await;
        let bucket = TestStorage::fresh().await;
        let me = database.signed_in("ours", false).await;
        let incomplete = r#"{"@type": "Recipe", "name": "Half", "recipeIngredient": ["flour"]}"#;
        let (port, _) = serve_pages(vec![
            StaticPage::ok("/plain", "text/html", page(None, None, "<h1>Plain Soup</h1><p>Boil water.</p>")),
            StaticPage::ok("/half", "text/html", page(Some(incomplete), Some("/missing.jpg"), "<p>Half a recipe</p>")),
            StaticPage::ok("/wrongtype", "text/html", page(None, Some("/not-image"), "<p>Text recipe</p>")),
            StaticPage::ok("/not-image", "text/html", "<html></html>"),
            StaticPage::ok(
                "/jsonld-image",
                "text/html",
                page(Some(r#"{"@type":"Recipe","name":"J","image":["/relative.png"]}"#), None, "<p>x</p>"),
            ),
            StaticPage::ok("/relative.png", "image/png", encoded_image(50, 50, ImageFormat::Png)),
        ])
        .await;
        let (claude_url, seen) =
            fake_api(vec![claude_says(r#"{"title": "Claude Soup", "ingredients": "water", "instructions": "boil", "servings": null}"#)])
                .await;
        let app = app_for(&database, &bucket, Some(&claude_url), port);
        let token = Some(me.token.as_str());

        let (status, plain) = send(&app, Method::POST, "/capture/url", token, None, Some(url_body(port, "/plain"))).await;
        assert_eq!(status, StatusCode::OK, "{plain}");
        assert_eq!((plain["title"].as_str(), plain["ingredients"].as_str()), (Some("Claude Soup"), Some("water")));
        assert!(plain["image_url"].is_null(), "no image on the page: none stored or linked");
        let prompt = seen.lock().unwrap()[0].1["messages"][0]["content"].as_str().unwrap().to_owned();
        assert!(prompt.contains("Plain Soup\nBoil water.") && !prompt.contains("Menu"), "{prompt}");
        assert_eq!(tag_names(&plain), ["0"], "no publisher: the domain is named (127.0.0.1 is read as the label 0, as Python does)");

        // Incomplete JSON-LD falls back to Claude; its image 404s, so the external link is kept.
        let (status, half) = send(&app, Method::POST, "/capture/url", token, None, Some(url_body(port, "/half"))).await;
        assert_eq!(status, StatusCode::OK, "{half}");
        assert_eq!(half["title"], "Claude Soup");
        assert_eq!(half["image_url"], format!("http://127.0.0.1:{port}/missing.jpg"));
        assert!(half["thumbnail_url"].is_null());

        // An image of the wrong type is linked too.
        let (_, wrong) = send(&app, Method::POST, "/capture/url", token, None, Some(url_body(port, "/wrongtype"))).await;
        assert_eq!(wrong["image_url"], format!("http://127.0.0.1:{port}/not-image"));
        assert!(bucket.keys().await.is_empty(), "nothing was stored for any of these");

        // A JSON-LD image is resolved against the page and stored. (Claude isn't asked: the
        // recipe is incomplete, so it is, and answers as before; the image is what's checked.)
        let (_, relative) = send(&app, Method::POST, "/capture/url", token, None, Some(url_body(port, "/jsonld-image"))).await;
        assert!(relative["image_url"].as_str().unwrap().contains("/originals/"), "{relative}");
        assert_eq!(bucket.keys().await.len(), 2);
        bucket.cleanup().await;
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL and uv"]
    async fn capture_failures_are_reported_the_way_the_python_routes_report_them_and_save_nothing() {
        let database = TestDatabase::fresh().await;
        let me = database.signed_in("ours", false).await;
        let (port, _) = serve_pages(vec![
            StaticPage::status("/forbidden", 403),
            StaticPage::status("/rate", 429),
            StaticPage::status("/gone", 404),
            StaticPage::status("/broken", 500),
            StaticPage::ok("/text", "text/html", page(None, None, "<p>some page</p>")),
        ])
        .await;
        let (bad_claude, _) = fake_api(vec![(401, json!({"error": {"message": "bad key"}}))]).await;
        let (garbage_claude, _) = fake_api(vec![claude_says("I could not find a recipe.")]).await;
        let app = database.app_with_all(
            crate::test_support::unreachable_storage(),
            claude_at(&bad_claude),
            PageFetcher::for_tests(&[port], 1 << 20),
        );
        let garbage_app = database.app_with_all(
            crate::test_support::unreachable_storage(),
            claude_at(&garbage_claude),
            PageFetcher::for_tests(&[port], 1 << 20),
        );
        let strict = database.app();
        let token = Some(me.token.as_str());
        let host = "127.0.0.1";

        let cases = [
            (
                "/forbidden",
                StatusCode::UNPROCESSABLE_ENTITY,
                format!(
                    "{host} blocks automated downloads (HTTP 403), so the app can't fetch this page itself. Open the recipe in your browser and capture it with the Recipe Box Capture browser extension, or upload a screenshot of the recipe instead."
                ),
            ),
            (
                "/rate",
                StatusCode::UNPROCESSABLE_ENTITY,
                format!(
                    "{host} blocks automated downloads (HTTP 429), so the app can't fetch this page itself. Open the recipe in your browser and capture it with the Recipe Box Capture browser extension, or upload a screenshot of the recipe instead."
                ),
            ),
            (
                "/gone",
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("Failed to fetch URL: {host} says the page doesn't exist (HTTP 404). Check the link."),
            ),
            (
                "/broken",
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("Failed to fetch URL: {host} returned an error (HTTP 500). Try again later."),
            ),
            ("/text", StatusCode::UNPROCESSABLE_ENTITY, "Claude extraction failed.".to_owned()),
        ];
        for (path, expected_status, expected_detail) in cases {
            let (status, body) = send(&app, Method::POST, "/capture/url", token, None, Some(url_body(port, path))).await;
            assert_eq!((status, body), (expected_status, json!({"detail": expected_detail})), "{path}");
        }
        let (status, body) = send(&garbage_app, Method::POST, "/capture/url", token, None, Some(url_body(port, "/text"))).await;
        assert_eq!(
            (status, body),
            (StatusCode::UNPROCESSABLE_ENTITY, json!({"detail": "Claude extraction failed."})),
            "an answer that is not a recipe"
        );

        // Nothing listening on the port: the site can't be reached.
        let closed = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            listener.local_addr().unwrap().port()
        };
        let reachable = database.app_with_all(
            crate::test_support::unreachable_storage(),
            claude_at(&bad_claude),
            PageFetcher::for_tests(&[closed], 1 << 20),
        );
        let (status, body) = send(&reachable, Method::POST, "/capture/url", token, None, Some(url_body(closed, "/x"))).await;
        assert_eq!(
            (status, body),
            (StatusCode::UNPROCESSABLE_ENTITY, json!({"detail": format!("Failed to fetch URL: could not reach {host}.")}))
        );

        // The default fetcher won't touch a private address at all.
        for url in [
            format!("http://127.0.0.1:{port}/text"),
            "http://169.254.169.254/".to_owned(),
            "file:///etc/passwd".to_owned(),
            "nonsense".to_owned(),
        ] {
            let (status, body) = send(&strict, Method::POST, "/capture/url", token, None, Some(json!({"url": url}))).await;
            assert_eq!(
                (status, body),
                (StatusCode::BAD_REQUEST, json!({"detail": "URL not allowed: it points to a private or local address."})),
                "{url}"
            );
        }
        assert_eq!(recipe_count(&database).await, 0);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL, TEST_MINIO_* (the local dev MinIO) and uv"]
    async fn a_failed_save_leaves_no_recipe_no_source_tag_and_no_stored_image() {
        let database = TestDatabase::fresh().await;
        let bucket = TestStorage::fresh().await;
        let me = database.signed_in("ours", false).await;
        let (port, _) = serve_pages(vec![
            StaticPage::ok("/recipe", "text/html", page(Some(FULL_JSONLD), Some("/pie.png"), "x")),
            StaticPage::ok("/pie.png", "image/png", encoded_image(50, 50, ImageFormat::Png)),
        ])
        .await;
        let app = app_for(&database, &bucket, None, port);
        // The source tag is linked through recipe_tags; take that table away to make the save fail.
        sqlx::query("ALTER TABLE recipe_tags RENAME TO recipe_tags_gone").execute(&database.pool).await.unwrap();

        let (status, body) = send(&app, Method::POST, "/capture/url", Some(&me.token), None, Some(url_body(port, "/recipe"))).await;

        assert_eq!((status, body), (StatusCode::INTERNAL_SERVER_ERROR, json!({"detail": "Database error saving recipe"})));
        sqlx::query("ALTER TABLE recipe_tags_gone RENAME TO recipe_tags").execute(&database.pool).await.unwrap();
        assert_eq!(recipe_count(&database).await, 0);
        let tags: i64 = sqlx::query_scalar("SELECT count(*) FROM tags").fetch_one(&database.pool).await.unwrap();
        assert_eq!(tags, 0, "the source tag was part of the failed transaction");
        assert!(bucket.keys().await.is_empty(), "the uploaded image was removed again");
        bucket.cleanup().await;
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL, TEST_MINIO_* (the local dev MinIO) and uv"]
    async fn captures_html_the_browser_sent_without_fetching_the_page() {
        let database = TestDatabase::fresh().await;
        let bucket = TestStorage::fresh().await;
        let me = database.signed_in("ours", false).await;
        let (port, requested) =
            serve_pages(vec![StaticPage::ok("/img/pie.png", "image/png", encoded_image(60, 60, ImageFormat::Png))]).await;
        let app = app_for(&database, &bucket, None, port);
        let url = format!("  http://127.0.0.1:{port}/posts/pie  ");
        let html = page(Some(FULL_JSONLD), Some("/img/pie.png"), "x");

        let (status, recipe) =
            send(&app, Method::POST, "/capture/html", Some(&me.token), None, Some(json!({"url": url, "html": html}))).await;

        assert_eq!(status, StatusCode::OK, "{recipe}");
        assert_eq!(recipe["title"], "Site Pie");
        assert_eq!(recipe["source_url"], format!("http://127.0.0.1:{port}/posts/pie"), "the URL is trimmed");
        assert_eq!(*requested.lock().unwrap(), ["/img/pie.png"], "only the image was fetched, resolved against the page URL");
        assert_eq!(bucket.keys().await.len(), 2);
        bucket.cleanup().await;
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL and uv"]
    async fn html_capture_validates_its_request_like_the_python_schema() {
        let database = TestDatabase::fresh().await;
        let me = database.signed_in("ours", false).await;
        let app = database.app();
        let post = |body: Value| {
            let (app, token) = (app.clone(), me.token.clone());
            async move { send(&app, Method::POST, "/capture/html", Some(&token), None, Some(body)).await }
        };
        let location = |body: &Value| body["detail"][0]["loc"].clone();

        let (status, body) = post(json!({"url": "ftp://x/y", "html": "<p>x</p>"})).await;
        assert_eq!((status, location(&body)), (StatusCode::UNPROCESSABLE_ENTITY, json!(["body", "url"])));
        let (status, body) = post(json!({"url": "https://x/y", "html": ""})).await;
        assert_eq!((status, location(&body)), (StatusCode::UNPROCESSABLE_ENTITY, json!(["body", "html"])));
        let long_url = format!("https://x/{}", "a".repeat(2050));
        let (status, body) = post(json!({"url": long_url, "html": "x"})).await;
        assert_eq!((status, location(&body)), (StatusCode::UNPROCESSABLE_ENTITY, json!(["body", "url"])));
        let (status, _) = post(json!({"html": "x"})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "a missing field");
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL and uv"]
    async fn scans_links_from_given_html_or_a_fetched_page() {
        let database = TestDatabase::fresh().await;
        let me = database.signed_in("ours", false).await;
        let links = r#"<nav><a href="/menu">Menu</a></nav><a href="/a">First</a><a href="https://elsewhere.example/b">Out</a><a href="/a">Dup</a><a href="/c">Cooked</a>"#;
        let (port, _) = serve_pages(vec![StaticPage::ok("/index", "text/html", links), StaticPage::status("/down", 500)]).await;
        let app = database.app_with_all(
            crate::test_support::unreachable_storage(),
            claude_at("http://127.0.0.1:1"),
            PageFetcher::for_tests(&[port], 1 << 20),
        );
        let strict = database.app();
        let token = Some(me.token.as_str());
        let base = format!("http://127.0.0.1:{port}");
        // /c is already a recipe's source here, and another household's source never counts.
        let other = database.signed_in("theirs", false).await;
        database.recipe(me.tenant_id, "Cooked", None, &[]).await;
        database.recipe(other.tenant_id, "Theirs", None, &[]).await;
        sqlx::query("UPDATE recipes SET source_url = CASE tenant_id WHEN $1 THEN $2 ELSE $3 END")
            .bind(me.tenant_id)
            .bind(format!("{base}/c"))
            .bind(format!("{base}/a"))
            .execute(&database.pool)
            .await
            .unwrap();
        let expected = |base: &str| {
            json!({"links": [
                {"url": format!("{base}/menu"), "title": "Menu", "same_origin": true, "likely_recipe": false, "already_have": false, "excluded_word": null},
                {"url": format!("{base}/a"), "title": "First", "same_origin": true, "likely_recipe": true, "already_have": false, "excluded_word": null},
                {"url": format!("{base}/c"), "title": "Cooked", "same_origin": true, "likely_recipe": true, "already_have": true, "excluded_word": null},
                {"url": "https://elsewhere.example/b", "title": "Out", "same_origin": false, "likely_recipe": false, "already_have": false, "excluded_word": null},
            ], "total": 4, "source_url": format!("{base}/index")})
        };

        let (status, body) =
            send(&app, Method::POST, "/capture/scan", token, None, Some(json!({"html": links, "base_url": format!("{base}/index")}))).await;
        assert_eq!((status, body), (StatusCode::OK, expected(&base)));
        let (status, body) = send(&app, Method::POST, "/capture/scan", token, None, Some(json!({"url": format!("{base}/index")}))).await;
        assert_eq!((status, body), (StatusCode::OK, expected(&base)));

        for (body, expected_status, expected_detail) in [
            (json!({}), StatusCode::UNPROCESSABLE_ENTITY, "Provide either 'url' or 'html'."),
            (json!({"html": links}), StatusCode::UNPROCESSABLE_ENTITY, "'base_url' is required when providing 'html'."),
            (json!({"url": format!("{base}/down")}), StatusCode::UNPROCESSABLE_ENTITY, "Failed to fetch URL."),
        ] {
            let (status, answer) = send(&app, Method::POST, "/capture/scan", token, None, Some(body.clone())).await;
            assert_eq!((status, answer), (expected_status, json!({"detail": expected_detail})), "{body}");
        }
        let (status, answer) =
            send(&strict, Method::POST, "/capture/scan", token, None, Some(json!({"url": format!("{base}/index")}))).await;
        assert_eq!(
            (status, answer),
            (StatusCode::BAD_REQUEST, json!({"detail": "URL not allowed: it points to a private or local address."}))
        );
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL, TEST_MINIO_* (the local dev MinIO) and uv"]
    async fn captures_an_uploaded_photo_through_claude_vision() {
        let database = TestDatabase::fresh().await;
        let bucket = TestStorage::fresh().await;
        let me = database.signed_in("ours", false).await;
        let other = database.signed_in("theirs", false).await;
        let mine = database.tag(me.tenant_id, None, "Dinner", "dinner").await;
        let mine_too = database.tag(me.tenant_id, None, "Quick", "quick").await;
        let foreign = database.tag(other.tenant_id, None, "Foreign", "foreign").await;
        let (claude_url, seen) =
            fake_api(vec![claude_says(r#"{"title": "Photo Pie", "ingredients": "apples", "instructions": "bake"}"#)]).await;
        let app = app_for(&database, &bucket, Some(&claude_url), 0);
        let photo = encoded_image(640, 480, ImageFormat::Png);
        let tag_field = format!("{mine}, abc ,{mine_too},{foreign},-5,");

        let (status, recipe) = send_form(
            &app,
            "/capture/image",
            Some(&me.token),
            &[("file", Some(("pie.png", "image/png")), &photo), ("tag_ids", None, tag_field.as_bytes())],
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{recipe}");
        assert_eq!((recipe["title"].as_str(), recipe["source_type"].as_str()), (Some("Photo Pie"), Some("image")));
        assert!(recipe["source_url"].is_null());
        assert!(recipe["source_originator"].is_null(), "a photo has no originator");
        assert_eq!(tag_names(&recipe), ["Dinner", "Quick"]);
        assert!(recipe["image_url"].as_str().unwrap().contains("/originals/"));
        assert_eq!(bucket.keys().await.len(), 2);
        let sent = seen.lock().unwrap()[0].1["messages"][0]["content"].clone();
        assert_eq!((sent[0]["type"].as_str(), sent[0]["source"]["media_type"].as_str()), (Some("image"), Some("image/png")));
        let head = bucket
            .storage
            .client()
            .head_object()
            .bucket(bucket.storage.bucket())
            .key(recipe["image_url"].as_str().unwrap().trim_start_matches("/api/images/"))
            .send()
            .await
            .unwrap();
        assert_eq!(head.metadata().unwrap()["source-type"], "image");
        bucket.cleanup().await;
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL, TEST_MINIO_* (the local dev MinIO) and uv"]
    async fn a_refused_photo_upload_stores_and_saves_nothing() {
        let database = TestDatabase::fresh().await;
        let bucket = TestStorage::fresh().await;
        let me = database.signed_in("ours", false).await;
        let (failing, _) = fake_api(vec![(500, json!({"error": {"message": "overloaded"}}))]).await;
        let (not_image, _) = fake_api(vec![claude_says(r#"{"title": "X"}"#)]).await;
        let working = app_for(&database, &bucket, Some(&not_image), 0);
        let broken = database.app_with_all(bucket.storage.clone(), claude_at(&failing), PageFetcher::new());
        let photo = encoded_image(40, 40, ImageFormat::Png);
        let token = Some(me.token.as_str());

        let (status, body) = send_form(&working, "/capture/image", token, &[("file", Some(("a.gif.txt", "text/plain")), b"words")]).await;
        assert_eq!((status, body), (StatusCode::UNSUPPORTED_MEDIA_TYPE, json!({"detail": "Unsupported media type: text/plain"})));
        let (status, body) = send_form(&working, "/capture/image", token, &[("tag_ids", None, b"1")]).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        let (status, body) = send_form(&broken, "/capture/image", token, &[("file", Some(("a.png", "image/png")), &photo)]).await;
        assert_eq!((status, body), (StatusCode::UNPROCESSABLE_ENTITY, json!({"detail": "Claude extraction failed."})));
        // Claude answered, but the bytes are not a decodable image: refused before anything is stored.
        let (status, body) =
            send_form(&working, "/capture/image", token, &[("file", Some(("a.png", "image/png")), b"not really a png")]).await;
        assert_eq!((status, body), (StatusCode::UNPROCESSABLE_ENTITY, json!({"detail": "The image could not be read."})));

        assert_eq!(recipe_count(&database).await, 0);
        assert!(bucket.keys().await.is_empty());
        bucket.cleanup().await;
    }

    // ai: claude-sonnet-5-5 | 2026-12-19
    #[test]
    fn a_file_is_a_pdf_or_text_by_its_type_or_failing_that_its_extension() {
        use super::{
            FileKind::{Pdf, Text},
            file_kind,
        };
        for (media_type, name, kind) in [
            (Some("application/pdf"), Some("a.bin"), Some(Pdf)),
            (Some("Application/PDF; x=y"), None, Some(Pdf)),
            (Some("text/plain"), Some("a.pdf"), Some(Text)),
            (Some("text/plain; charset=utf-8"), Some("notes.txt"), Some(Text)),
            (Some("text/markdown"), None, Some(Text)),
            (Some("application/octet-stream"), Some("Soup.MD"), Some(Text)),
            (None, Some("soup.markdown"), Some(Text)),
            (Some(""), Some("scan.PDF"), Some(Pdf)),
            (None, Some("soup"), None),
            (None, None, None),
            (Some("application/zip"), Some("a.pdf"), None),
            (Some("image/png"), Some("a.png"), None),
            (Some("text/html"), Some("a.txt"), None),
            (Some("application/octet-stream"), Some("a.docx"), None),
        ] {
            assert_eq!(file_kind(media_type, name), kind, "{media_type:?} {name:?}");
        }
    }

    // ai: claude-sonnet-5-5 | 2026-12-19
    #[test]
    fn a_file_name_is_shown_without_its_folders_or_extension() {
        use super::file_originator;
        assert_eq!(file_originator("Grandma's soup.pdf").as_deref(), Some("Grandma's soup"));
        assert_eq!(file_originator("C:\\recipes\\Pie.v2.txt").as_deref(), Some("Pie.v2"));
        assert_eq!(file_originator("/home/me/stew.md").as_deref(), Some("stew"));
        assert_eq!(file_originator("noextension").as_deref(), Some("noextension"));
        assert_eq!(file_originator(".pdf"), None);
        assert_eq!(file_originator("   .txt"), None);
        assert_eq!(file_originator("").as_deref(), None);
        assert_eq!(file_originator(&format!("{}.pdf", "x".repeat(300))).unwrap().chars().count(), 100);
    }

    // ai: claude-sonnet-5-5 | 2026-12-19
    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL, TEST_MINIO_* (the local dev MinIO) and uv"]
    async fn captures_a_pdf_through_claude_and_a_text_file_as_text_each_named_by_its_file() {
        let database = TestDatabase::fresh().await;
        let bucket = TestStorage::fresh().await;
        let me = database.signed_in("ours", false).await;
        let other = database.signed_in("theirs", false).await;
        let mine = database.tag(me.tenant_id, None, "Dinner", "dinner").await;
        let foreign = database.tag(other.tenant_id, None, "Foreign", "foreign").await;
        let (claude_url, seen) = fake_api(vec![
            claude_says(r#"{"title": "Grandma Soup", "ingredients": "water", "instructions": "simmer"}"#),
            claude_says(r#"{"title": "Plain Stew", "ingredients": "beef", "instructions": "braise"}"#),
        ])
        .await;
        let app = app_for(&database, &bucket, Some(&claude_url), 0);
        let token = Some(me.token.as_str());
        let tags = format!("{mine},{foreign}");

        let (status, soup) = send_form(
            &app,
            "/capture/file",
            token,
            &[("file", Some(("C:\\recipes\\Grandma's soup.pdf", "application/pdf")), b"%PDF-1.4 fake"), ("tag_ids", None, tags.as_bytes())],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{soup}");
        assert_eq!((soup["title"].as_str(), soup["source_type"].as_str()), (Some("Grandma Soup"), Some("file")));
        assert_eq!(soup["source_originator"], "Grandma's soup", "named by the file, without folders or extension");
        assert!(soup["source_url"].is_null() && soup["image_url"].is_null() && soup["notes"].is_null());
        assert_eq!(tag_names(&soup), ["Dinner"], "the household's tag, not another household's");

        let (status, stew) = send_form(
            &app,
            "/capture/file",
            token,
            &[("file", Some(("stew.md", "application/octet-stream")), "# Stew\nBeef, braised.".as_bytes())],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{stew}");
        assert_eq!((stew["title"].as_str(), stew["source_originator"].as_str()), (Some("Plain Stew"), Some("stew")));

        assert!(bucket.keys().await.is_empty(), "the files themselves are not stored");
        {
            let sent = seen.lock().unwrap();
            let pdf_part = &sent[0].1["messages"][0]["content"][0];
            assert_eq!(pdf_part["type"], "document");
            assert_eq!(pdf_part["source"]["media_type"], "application/pdf");
            assert_eq!(pdf_part["source"]["data"], "JVBERi0xLjQgZmFrZQ==", "the PDF's own bytes, base64");
            assert!(
                sent[1].1["messages"][0]["content"].as_str().unwrap().contains("# Stew\nBeef, braised."),
                "the text file is sent as text"
            );
        }
        bucket.cleanup().await;
    }

    // ai: claude-sonnet-5-5 | 2026-12-19
    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL, TEST_MINIO_* (the local dev MinIO) and uv"]
    async fn a_refused_file_upload_saves_nothing_and_says_why() {
        let database = TestDatabase::fresh().await;
        let bucket = TestStorage::fresh().await;
        let me = database.signed_in("ours", false).await;
        let (failing, _) = fake_api(vec![(500, json!({"error": {"message": "overloaded"}}))]).await;
        let (working_url, seen) = fake_api(vec![claude_says(r#"{"title": "X"}"#)]).await;
        let working = app_for(&database, &bucket, Some(&working_url), 0);
        let broken = database.app_with_all(bucket.storage.clone(), claude_at(&failing), PageFetcher::new());
        let token = Some(me.token.as_str());
        let too_big = vec![b'x'; 20 * 1024 * 1024 + 1];

        let unsupported = json!({"detail": "Unsupported file type. Use a PDF or a text file."});
        for (name, kind) in [("photo.png", "image/png"), ("a.zip", "application/zip"), ("a.docx", "application/octet-stream")] {
            let (status, body) = send_form(&working, "/capture/file", token, &[("file", Some((name, kind)), b"data")]).await;
            assert_eq!((status, &body), (StatusCode::UNSUPPORTED_MEDIA_TYPE, &unsupported), "{name}");
        }
        let (status, body) = send_form(&working, "/capture/file", token, &[("file", Some(("a.pdf", "application/pdf")), b"")]).await;
        assert_eq!((status, body), (StatusCode::UNPROCESSABLE_ENTITY, json!({"detail": "The file is empty."})));
        let (status, body) = send_form(&working, "/capture/file", token, &[("file", Some(("a.txt", "text/plain")), b"  \n ")]).await;
        assert_eq!((status, body), (StatusCode::UNPROCESSABLE_ENTITY, json!({"detail": "The file is empty."})));
        let (status, body) =
            send_form(&working, "/capture/file", token, &[("file", Some(("a.txt", "text/plain")), &[0xff, 0xfe, 0x41])]).await;
        assert_eq!((status, body), (StatusCode::UNPROCESSABLE_ENTITY, json!({"detail": "The file is not UTF-8 text."})));
        let (status, body) = send_form(&working, "/capture/file", token, &[("file", Some(("big.pdf", "application/pdf")), &too_big)]).await;
        assert_eq!((status, body), (StatusCode::PAYLOAD_TOO_LARGE, json!({"detail": "That PDF is over 20 MB."})));
        let (status, _) = send_form(&working, "/capture/file", token, &[("tag_ids", None, b"1")]).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "no file part");
        assert!(seen.lock().unwrap().is_empty(), "none of those reached Claude");

        let (status, body) = send_form(&broken, "/capture/file", token, &[("file", Some(("a.pdf", "application/pdf")), b"%PDF")]).await;
        assert_eq!((status, body), (StatusCode::UNPROCESSABLE_ENTITY, json!({"detail": "Claude extraction failed."})));
        assert_eq!(recipe_count(&database).await, 0);
        bucket.cleanup().await;
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL and uv"]
    async fn every_capture_route_needs_a_session() {
        let database = TestDatabase::fresh().await;
        let app = database.app();

        for path in ["/capture/url", "/capture/review", "/capture/html", "/capture/scan"] {
            let (status, _) = send(&app, Method::POST, path, None, None, Some(json!({"url": "https://example.com", "html": "x"}))).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
        }
        let (status, _) = send_form(&app, "/capture/image", None, &[("file", Some(("a.png", "image/png")), b"x")]).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = send_form(&app, "/capture/file", None, &[("file", Some(("a.pdf", "application/pdf")), b"x")]).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = get(&app, "/capture/url", None).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    }
}
