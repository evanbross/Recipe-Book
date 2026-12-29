use std::sync::Arc;

use axum::routing::{delete, get, patch, post};
use axum::{Json, Router, middleware};
use serde::Serialize;
use sqlx::PgPool;

use crate::admin;
use crate::auth_routes;
use crate::capture;
use crate::claude::ClaudeClient;
use crate::config::RuntimeConfig;
use crate::crawl::{self, CrawlState};
use crate::email_scan::{self, EmailScanState};
use crate::exclusions;
use crate::google_oauth::{GoogleOAuth, PendingStore};
use crate::households;
use crate::images;
use crate::origin::refuse_foreign_writes;
use crate::page_fetcher::PageFetcher;
use crate::passkey_routes;
use crate::passkey_routes::PasskeyFlow;
use crate::password_routes;
use crate::recipe_photos;
use crate::recipes;
use crate::search;
use crate::source_aliases;
use crate::storage::Storage;
use crate::tags;
use crate::watchlist;

// ai: claude-sonnet-5-5 | 2026-12-17
/// Shared by every handler. Cloning is cheap: `PgPool` is a handle to one shared pool.
#[derive(Clone)]
pub struct AppState {
    pub pool: PgPool,
    pub config: Arc<RuntimeConfig>,
    pub storage: Storage,
    pub claude: ClaudeClient,
    pub fetcher: PageFetcher,
    pub google: GoogleOAuth,
    /// The port this process really bound: a Desktop OAuth client redirects to `http://localhost:<it>/...`.
    pub api_port: u16,
    /// Passkey ceremonies in progress, by flow id.
    pub passkey_flows: Arc<PendingStore<PasskeyFlow>>,
    /// The email scan's progress (one scan at a time) and the Gmail consent flows in progress.
    pub email_scan: Arc<EmailScanState>,
    /// The site imports running (one per household).
    pub crawl: Arc<CrawlState>,
}

#[cfg(test)]
impl AppState {
    /// The config the dev app has by default, for tests.
    pub fn for_tests(pool: PgPool, storage: Storage, claude: ClaudeClient, fetcher: PageFetcher) -> Self {
        let config = RuntimeConfig {
            trusted_origins: vec!["http://recipe-box.localhost".to_owned()],
            api_public_prefix: "/api".to_owned(),
            auth: crate::config::test_auth(),
            mail: crate::config::test_mail(),
            email_scan: crate::config::test_email_scan(),
        };
        Self {
            pool,
            config: Arc::new(config),
            storage,
            claude,
            fetcher,
            google: GoogleOAuth::new().expect("build the Google client"),
            api_port: 8001,
            passkey_flows: Arc::new(PendingStore::new(crate::passkey_routes::FLOW_TTL)),
            email_scan: Arc::new(EmailScanState::new()),
            crawl: Arc::new(CrawlState::for_tests()),
        }
    }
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
/// Every route. Paths are the API's own: Caddy strips `/api` before forwarding.
/// A route is public unless its handler takes an `AuthContext`; make a new one public
/// only on purpose.
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/tags", get(tags::list_tags).post(tags::create_tag))
        .route("/tags/suggest", post(tags::suggest_tags))
        .route("/tags/{tag_id}", patch(tags::update_tag).delete(tags::delete_tag))
        .route("/tags/categories", get(tags::list_categories).post(tags::create_category))
        .route("/tags/categories/{category_id}", patch(tags::update_category))
        .route("/watchlist", get(watchlist::list_sites).post(watchlist::create_site))
        .route("/watchlist/due", get(watchlist::list_due_sites))
        .route("/watchlist/{site_id}", patch(watchlist::update_site).delete(watchlist::delete_site))
        .route("/watchlist/{site_id}/visit", post(watchlist::mark_visited))
        .route("/recipes", get(recipes::list_recipes).post(recipes::create_recipe))
        .route("/recipes/{recipe_id}", get(recipes::get_recipe).patch(recipes::update_recipe).delete(recipes::delete_recipe))
        .route("/recipes/{recipe_id}/image-candidates", get(images::list_image_candidates))
        .route("/recipes/{recipe_id}/select-image", post(images::select_image))
        .route("/recipes/{recipe_id}/image-pending", delete(images::skip_image_selection))
        .route("/recipes/{recipe_id}/photos", get(recipe_photos::list_photos).post(recipe_photos::add_photo))
        .route("/recipes/{recipe_id}/photos/upload", recipe_photos::upload_route())
        .route("/recipes/{recipe_id}/photos/{photo_id}", recipe_photos::photo_route())
        .route("/images/{*key}", get(images::get_image))
        .route("/search", get(search::search_recipes))
        .route("/search/sources", get(search::list_sources))
        .route("/sources/aliases", get(source_aliases::list_aliases).post(source_aliases::create_alias))
        .route("/sources/aliases/{alias_id}", delete(source_aliases::delete_alias))
        .route("/household", get(households::get_household))
        .route("/household/invites", post(households::create_invite))
        .route("/household/invites/{invite_id}", delete(households::revoke_invite))
        .route("/household/members/{user_id}", delete(households::remove_member))
        .merge(capture::routes())
        .merge(auth_routes::routes())
        .merge(password_routes::routes())
        .merge(passkey_routes::routes())
        .merge(admin::routes())
        .merge(email_scan::routes())
        .merge(crawl::routes())
        .merge(exclusions::routes())
        .layer(middleware::from_fn_with_state(state.clone(), refuse_foreign_writes))
        .with_state(state)
}
