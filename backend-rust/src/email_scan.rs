//! The email scan: connect a Gmail account, read the messages under chosen labels, find the
//! recipes in them, and either save them or queue them as candidates to review. Port of
//! `backend/app/routes/email_scan.py`.
//!
//! One Gmail account is connected for the whole server, and it belongs to the default
//! household (`DEFAULT_TENANT_SLUG`): only its members may connect it or read mail through
//! it. One scan runs at a time, and its progress and per-email log (subjects, senders) are
//! shown only to the household that ran it.
//!
//! Nothing here holds a database connection while it waits for Gmail, Claude or a website:
//! each message is read and understood first, then written in one short transaction.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::Duration;

use axum::Json;
use axum::extract::{FromRequestParts, State};
use axum::http::header::SET_COOKIE;
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{delete, get, post};
use chrono::{NaiveDateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, PgPool};

use crate::app::AppState;
use crate::auth::{AuthContext, TenantId, oauth_cookie, started_oauth_flow};
use crate::auto_tag;
use crate::capture::{self, new_recipe};
use crate::claude::ClaudeError;
use crate::email_links::extract_recipe_links;
use crate::email_parser::{parse_recipe_from_email, parse_recipe_from_page};
use crate::email_rules::{self, FolderState, RuleMode, SenderRule};
use crate::error::ApiError;
use crate::extract::{ValidJson, ValidPath, ValidQuery};
use crate::extraction::PhotoRef;
use crate::extraction::{CaptureResult, extract_from_jsonld};
use crate::gmail::{self, GmailClient, GmailError};
use crate::google_oauth::{ClientSecrets, GoogleError, PendingStore};
use crate::image_candidates::{email_photo_urls, gather_candidates, maybe_auto_apply, store_candidates};
use crate::images::{METADATA_TITLE_CHARS, SUPPORTED_IMAGE_MEDIA_TYPES, clipped, store_image};
use crate::page_parser::parse_page_html;
use crate::recipe_photos;
use crate::recipes::{NewRecipe, RecipeOut, RecipeRepository, recipe_out};
use crate::sources;
use crate::storage::StoredImages;
use crate::wire::naive_timestamp;
use sqlx::types::Json as DbJson;

/// What Gmail is asked for: read-only access, nothing that could change or send mail.
pub const GMAIL_SCOPES: [&str; 1] = ["https://www.googleapis.com/auth/gmail.readonly"];
/// Where Google sends the browser back to, on the port this process bound. It is outside
/// the sign-in check (the browser has no session cookie on `localhost:<port>`); the OAuth
/// state, issued to a signed-in user, authorizes it.
const CALLBACK_PATH: &str = "/email/auth/callback";
/// How long the user has on Google's consent page.
const OAUTH_STATE_TTL: Duration = Duration::from_secs(600);

const KEY_AUTO_IMPORT: &str = "email_auto_import";
const KEY_LABELS: &str = "email_scan_labels";
const KEY_SCAN_INBOX: &str = "email_scan_inbox";
const KEY_LOOKBACK_DAYS: &str = "email_inbox_lookback_days";
const KEY_INBOX_UNREAD_ONLY: &str = "email_inbox_unread_only";
const KEY_MAX_PER_FOLDER: &str = "email_scan_max_per_folder";
/// The two lists are saved as JSON: a label name may hold a comma, and a rule is two fields.
const KEY_IGNORED_LABELS: &str = "email_scan_ignored_labels";
const KEY_SENDER_RULES: &str = "email_scan_sender_rules";
const DEFAULT_LABEL: &str = "Cooking";

/// Column widths in `scanned_emails` / `email_recipe_candidates`. A longer subject or sender
/// is cut: Postgres would refuse the row, and the message would fail on every scan.
const SUBJECT_CHARS: usize = 500;
const SENDER_CHARS: usize = 255;
/// `str(error)[:300]` in the scan log.
const LOG_REASON_CHARS: usize = 300;
const METADATA_URL_CHARS: usize = 1024;

// ── Scan state ────────────────────────────────────────────────────────────────────────────

// ai: claude-sonnet-5-5 | 2026-12-19
/// `EmailScanStatus`: where the running (or last) scan is.
#[derive(Clone, Debug, Default, Serialize)]
pub struct ScanStatus {
    pub running: bool,
    pub processed: usize,
    /// How many emails this scan will read (what is left after the per-folder limit).
    pub total: usize,
    /// Emails found in the chosen folders, new or not.
    pub found: usize,
    /// New emails found but left for a later scan, because of the per-folder limit.
    pub waiting: usize,
    /// The per-folder limit this scan used; 0 means none.
    pub per_folder_limit: usize,
    pub imported: usize,
    pub already_scanned: usize,
    pub no_recipe: usize,
    /// Emails whose recipe is already in the book (same link or same ingredients).
    pub duplicates: usize,
    pub errors: Vec<String>,
    pub current_folder: Option<String>,
    pub started_at: Option<String>,
    pub last_completed: Option<String>,
}

/// One email's line in the scan report.
#[derive(Clone, Debug, Serialize)]
pub struct ScanLogEntry {
    pub sender: String,
    pub subject: String,
    /// The Gmail label, or "Inbox" ("Label + Inbox" if in both).
    pub folder: String,
    /// `imported`, `candidate`, `no_recipe`, `duplicate` or `error`.
    pub result: String,
    pub title: Option<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Default, Serialize)]
struct ScanReport {
    started_at: Option<String>,
    completed_at: Option<String>,
    total_processed: usize,
    found: usize,
    waiting: usize,
    per_folder_limit: usize,
    already_scanned: usize,
    imported: usize,
    no_recipe: usize,
    duplicates: usize,
    error_count: usize,
    entries: Vec<ScanLogEntry>,
}

#[derive(Default)]
struct ScanInner {
    status: ScanStatus,
    log: Vec<ScanLogEntry>,
    /// The household that started the scan; only it may see the status and log.
    owner: Option<i32>,
}

// ai: claude-sonnet-5-5 | 2026-12-19
/// The one scan's progress, and the Gmail consent flows in progress. Never held across an
/// `.await`: every access is one short critical section.
pub struct EmailScanState {
    inner: Mutex<ScanInner>,
    /// OAuth state → PKCE verifier, while the user is on Google's consent page.
    pending_auths: PendingStore<String>,
}

fn now_text() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Micros, false)
}

impl EmailScanState {
    pub fn new() -> Self {
        Self { inner: Mutex::new(ScanInner::default()), pending_auths: PendingStore::new(OAUTH_STATE_TTL) }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ScanInner> {
        self.inner.lock().expect("scan state lock")
    }

    fn update(&self, change: impl FnOnce(&mut ScanStatus)) {
        change(&mut self.lock().status);
    }

    /// Claims the single scan slot for `tenant` and resets the progress; false if a scan is
    /// already running. The previous scan's completion time is kept until this one ends.
    fn try_start(&self, tenant: TenantId) -> bool {
        let mut inner = self.lock();
        if inner.status.running {
            return false;
        }
        inner.owner = Some(tenant.0);
        let last_completed = inner.status.last_completed.take();
        inner.status = ScanStatus { running: true, started_at: Some(now_text()), last_completed, ..ScanStatus::default() };
        inner.log.clear();
        true
    }

    fn is_running(&self) -> bool {
        self.lock().status.running
    }

    fn add_log(&self, entry: ScanLogEntry) {
        self.lock().log.push(entry);
    }

    /// The status, if `tenant` ran the scan; otherwise an idle one.
    fn status_for(&self, tenant: TenantId) -> ScanStatus {
        let inner = self.lock();
        if inner.owner == Some(tenant.0) { inner.status.clone() } else { ScanStatus::default() }
    }

    fn report_for(&self, tenant: TenantId) -> ScanReport {
        let inner = self.lock();
        if inner.owner != Some(tenant.0) {
            return ScanReport::default();
        }
        let status = &inner.status;
        ScanReport {
            started_at: status.started_at.clone(),
            completed_at: status.last_completed.clone(),
            total_processed: status.processed,
            found: status.found,
            waiting: status.waiting,
            per_folder_limit: status.per_folder_limit,
            already_scanned: status.already_scanned,
            imported: status.imported,
            no_recipe: status.no_recipe,
            duplicates: status.duplicates,
            error_count: status.errors.len(),
            entries: inner.log.clone(),
        }
    }
}

/// Ends the scan when dropped, however the task ends: a panic must not leave the slot
/// claimed, which would answer 409 to every later scan until the server restarts.
struct ScanFinished<'a>(&'a EmailScanState);

impl Drop for ScanFinished<'_> {
    fn drop(&mut self) {
        self.0.update(|status| {
            status.running = false;
            status.current_folder = None;
            status.last_completed = Some(now_text());
            tracing::info!(
                "Email scan complete. imported={} no_recipe={} errors={}",
                status.imported,
                status.no_recipe,
                status.errors.len()
            );
        });
    }
}

// ── Gmail connection ──────────────────────────────────────────────────────────────────────

// ai: claude-sonnet-5-6 | 2026-12-29
/// Whether the server's Gmail connection is `tenant`'s to use.
pub(crate) async fn owns_gmail(state: &AppState, tenant: TenantId) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM tenants WHERE id = $1 AND slug = $2)")
        .bind(tenant.0)
        .bind(&state.config.auth.default_tenant_slug)
        .fetch_one(&state.pool)
        .await
}

// ai: claude-sonnet-5-6 | 2026-12-29
/// A signed-in member of the household the Gmail connection belongs to. Taking it instead
/// of `AuthContext` is what keeps every other household out of the mailbox.
pub struct GmailContext(pub AuthContext);

impl FromRequestParts<AppState> for GmailContext {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        let auth = AuthContext::from_request_parts(parts, state).await?;
        if owns_gmail(state, auth.tenant_id).await? {
            Ok(Self(auth))
        } else {
            Err(ApiError::forbidden("Gmail on this server belongs to another household."))
        }
    }
}

#[derive(Serialize)]
pub struct AuthStatus {
    authenticated: bool,
    /// False for a household the server's Gmail doesn't belong to.
    available: bool,
}

// ai: claude-sonnet-5-6 | 2026-12-29
/// `GET /email/auth/status`: whether this household has Gmail, and a token is saved.
pub async fn auth_status(State(state): State<AppState>, auth: AuthContext) -> Result<Json<AuthStatus>, ApiError> {
    let available = owns_gmail(&state, auth.tenant_id).await?;
    Ok(Json(AuthStatus { authenticated: available && state.config.email_scan.token_file.exists(), available }))
}

// ai: claude-sonnet-5-6 | 2026-12-27
fn callback_uri(state: &AppState, client: &ClientSecrets) -> String {
    client.redirect_uri(&state.config.auth.public_url, &state.config.api_public_prefix, state.api_port, CALLBACK_PATH)
}

#[derive(Serialize)]
pub struct ConnectResponse {
    auth_url: String,
}

// ai: claude-sonnet-5-5 | 2026-12-19
/// `GET /email/auth/connect`: the Google consent page to send the browser to. Asks for
/// offline access and shows the consent screen every time, so Google always returns a
/// refresh token.
pub async fn auth_connect(State(state): State<AppState>, _auth: GmailContext) -> Result<Response, ApiError> {
    let client = ClientSecrets::load(&state.config.auth.google_credentials_file).map_err(not_configured)?;
    let (auth_url, oauth_state, code_verifier) = state
        .google
        .authorization_url(
            &client,
            &callback_uri(&state, &client),
            &GMAIL_SCOPES,
            &[("include_granted_scopes", "true"), ("prompt", "consent")],
        )
        .map_err(not_configured)?;
    let cookie = client.is_web().then(|| oauth_cookie(&oauth_state, &state.config.auth));
    state.email_scan.pending_auths.add(oauth_state, code_verifier);
    let body = Json(ConnectResponse { auth_url });
    Ok(match cookie {
        Some(cookie) => ([(SET_COOKIE, cookie)], body).into_response(),
        None => body.into_response(),
    })
}

fn not_configured(error: GoogleError) -> ApiError {
    ApiError::bad_request(&error.to_string())
}

#[derive(Deserialize)]
pub struct CallbackQuery {
    code: Option<String>,
    #[serde(default)]
    state: String,
    error: Option<String>,
}

// ai: claude-sonnet-5-5 | 2026-12-19
/// `GET /email/auth/callback`: Google sends the browser here after consent. Public: the
/// pending OAuth state (single-use, ten minutes) is the authorization, and for a Web client
/// the browser must also hold the cookie `auth_connect` gave it. Saves the token and
/// sends the user back to the app with `?email_auth=success` or `error`.
pub async fn auth_callback(State(state): State<AppState>, headers: HeaderMap, ValidQuery(query): ValidQuery<CallbackQuery>) -> Redirect {
    let result_page = format!("{}/add?email_auth=", state.config.auth.public_url);
    let failure = || Redirect::temporary(&format!("{result_page}error"));

    let Some(code) = query.code.filter(|_| query.error.is_none()) else {
        tracing::warn!("Gmail OAuth error: {}", query.error.as_deref().unwrap_or("no code"));
        return failure();
    };
    // ai: claude-sonnet-5-6 | 2026-12-27
    let client = match ClientSecrets::load(&state.config.auth.google_credentials_file) {
        Ok(client) => client,
        Err(error) => {
            tracing::warn!("Gmail OAuth token exchange failed: {error}");
            return failure();
        }
    };
    if client.is_web() && !started_oauth_flow(&headers, &query.state) {
        tracing::warn!("Gmail OAuth callback from a browser that didn't start the flow; refused.");
        return failure();
    }
    let Some(code_verifier) = state.email_scan.pending_auths.pop(&query.state) else {
        tracing::warn!("Gmail OAuth callback with an unknown or expired state.");
        return failure();
    };
    let grant = match state.google.exchange_code(&client, &callback_uri(&state, &client), &code, &code_verifier).await {
        Ok(grant) => grant,
        Err(error) => {
            tracing::warn!("Gmail OAuth token exchange failed: {error}");
            return failure();
        }
    };

    // google-auth's authorized-user format, the one existing token files are in.
    let scopes: Vec<&str> = match grant.scope.as_deref() {
        Some(granted) if !granted.trim().is_empty() => granted.split_whitespace().collect(),
        _ => GMAIL_SCOPES.to_vec(),
    };
    let mut file = Map::new();
    file.insert("token".to_owned(), json!(grant.access_token));
    if let Some(refresh_token) = &grant.refresh_token {
        file.insert("refresh_token".to_owned(), json!(refresh_token));
    }
    file.insert("token_uri".to_owned(), json!(client.token_uri));
    file.insert("client_id".to_owned(), json!(client.client_id));
    file.insert("client_secret".to_owned(), json!(client.client_secret()));
    file.insert("scopes".to_owned(), json!(scopes));
    file.insert("universe_domain".to_owned(), json!("googleapis.com"));
    file.insert("account".to_owned(), json!(""));
    if let Some(seconds) = grant.expires_in {
        let expiry = Utc::now() + chrono::Duration::seconds(seconds);
        file.insert("expiry".to_owned(), json!(expiry.format("%Y-%m-%dT%H:%M:%SZ").to_string()));
    }
    if let Err(error) = gmail::write_token_file(&state.config.email_scan.token_file, &file) {
        tracing::error!("Gmail OAuth token could not be saved: {error}");
        return failure();
    }
    tracing::info!("Gmail OAuth token saved.");
    Redirect::temporary(&format!("{result_page}success"))
}

/// `DELETE /email/auth`: forgets the saved Gmail token.
pub async fn auth_disconnect(State(state): State<AppState>, _auth: GmailContext) -> Json<Value> {
    if let Err(error) = std::fs::remove_file(&state.config.email_scan.token_file)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!("Could not remove the Gmail token: {error}");
    }
    Json(json!({"status": "disconnected"}))
}

// ── Settings ──────────────────────────────────────────────────────────────────────────────

/// A household's saved setting, or `default`.
pub(crate) async fn get_setting(pool: &sqlx::PgPool, tenant: TenantId, key: &str, default: &str) -> Result<String, sqlx::Error> {
    let value: Option<String> = sqlx::query_scalar("SELECT value FROM app_settings WHERE tenant_id = $1 AND key = $2")
        .bind(tenant.0)
        .bind(key)
        .fetch_optional(pool)
        .await?;
    Ok(value.unwrap_or_else(|| default.to_owned()))
}

/// One atomic upsert (no select-then-insert race on the primary key).
pub(crate) async fn set_setting(connection: &mut PgConnection, tenant: TenantId, key: &str, value: &str) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO app_settings (tenant_id, key, value) VALUES ($1, $2, $3) ON CONFLICT (tenant_id, key) DO UPDATE SET value = EXCLUDED.value")
        .bind(tenant.0)
        .bind(key)
        .bind(value)
        .execute(connection)
        .await?;
    Ok(())
}

/// The scan's settings as the household has them (or the server's defaults).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct EmailSettings {
    auto_import: bool,
    labels: Vec<String>,
    scan_inbox: bool,
    inbox_unread_only: bool,
    inbox_lookback_days: i64,
    max_per_folder: i64,
    /// Labels (and their sublabels) never scanned, even when `labels` or a rule would reach
    /// their mail.
    ignored_labels: Vec<String>,
    /// Senders to always or never scan.
    sender_rules: Vec<SenderRule>,
}

/// A saved list, or empty when what is stored isn't one.
fn saved_list<T: serde::de::DeserializeOwned>(text: &str, key: &str) -> Vec<T> {
    serde_json::from_str(text).unwrap_or_else(|error| {
        tracing::warn!("The saved setting {key} is not a list ({error}); using none.");
        Vec::new()
    })
}

/// A saved whole number, or the default when what is stored isn't one.
fn whole_number(text: &str, default: i64, key: &str) -> i64 {
    text.trim().parse().unwrap_or_else(|_| {
        tracing::warn!("The saved setting {key} is not a whole number ({text:?}); using the default.");
        default
    })
}

async fn load_settings(state: &AppState, tenant: TenantId) -> Result<EmailSettings, sqlx::Error> {
    let defaults = &state.config.email_scan;
    let labels_text = get_setting(&state.pool, tenant, KEY_LABELS, &defaults.labels).await?;
    let labels: Vec<String> = labels_text.split(',').map(str::trim).filter(|label| !label.is_empty()).map(str::to_owned).collect();
    Ok(EmailSettings {
        auto_import: get_setting(&state.pool, tenant, KEY_AUTO_IMPORT, "true").await? == "true",
        labels: if labels.is_empty() { vec![DEFAULT_LABEL.to_owned()] } else { labels },
        scan_inbox: get_setting(&state.pool, tenant, KEY_SCAN_INBOX, "false").await? == "true",
        inbox_unread_only: get_setting(&state.pool, tenant, KEY_INBOX_UNREAD_ONLY, "true").await? == "true",
        inbox_lookback_days: whole_number(
            &get_setting(&state.pool, tenant, KEY_LOOKBACK_DAYS, &defaults.inbox_lookback_days.to_string()).await?,
            defaults.inbox_lookback_days,
            KEY_LOOKBACK_DAYS,
        ),
        max_per_folder: whole_number(
            &get_setting(&state.pool, tenant, KEY_MAX_PER_FOLDER, &defaults.max_per_folder.to_string()).await?,
            defaults.max_per_folder,
            KEY_MAX_PER_FOLDER,
        ),
        ignored_labels: saved_list(&get_setting(&state.pool, tenant, KEY_IGNORED_LABELS, "[]").await?, KEY_IGNORED_LABELS),
        sender_rules: saved_list(&get_setting(&state.pool, tenant, KEY_SENDER_RULES, "[]").await?, KEY_SENDER_RULES),
    })
}

/// `GET /email/settings`
pub async fn get_settings(State(state): State<AppState>, auth: AuthContext) -> Result<Json<EmailSettings>, ApiError> {
    Ok(Json(load_settings(&state, auth.tenant_id).await?))
}

#[derive(Deserialize)]
pub struct EmailSettingsUpdate {
    auto_import: Option<bool>,
    labels: Option<Vec<String>>,
    scan_inbox: Option<bool>,
    inbox_unread_only: Option<bool>,
    inbox_lookback_days: Option<i64>,
    max_per_folder: Option<i64>,
    ignored_labels: Option<Vec<String>>,
    sender_rules: Option<Vec<SenderRule>>,
}

/// `PATCH /email/settings`: only the fields sent change.
pub async fn update_settings(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidJson(payload): ValidJson<EmailSettingsUpdate>,
) -> Result<Json<EmailSettings>, ApiError> {
    if payload.inbox_lookback_days.is_some_and(|days| days < 1) {
        return Err(ApiError::invalid_field("inbox_lookback_days", "Input should be greater than or equal to 1"));
    }
    if payload.max_per_folder.is_some_and(|limit| limit < 0) {
        return Err(ApiError::invalid_field("max_per_folder", "Input should be greater than or equal to 0"));
    }
    let sender_rules = match payload.sender_rules.clone().map(email_rules::normalize_rules).transpose() {
        Ok(rules) => rules,
        Err(message) => return Err(ApiError::invalid_field("sender_rules", message)),
    };
    let flag = |value: bool| if value { "true" } else { "false" };
    let mut transaction = state.pool.begin().await?;
    if let Some(value) = payload.auto_import {
        set_setting(&mut transaction, auth.tenant_id, KEY_AUTO_IMPORT, flag(value)).await?;
    }
    if let Some(labels) = &payload.labels {
        set_setting(&mut transaction, auth.tenant_id, KEY_LABELS, &labels.join(",")).await?;
    }
    if let Some(value) = payload.scan_inbox {
        set_setting(&mut transaction, auth.tenant_id, KEY_SCAN_INBOX, flag(value)).await?;
    }
    if let Some(value) = payload.inbox_unread_only {
        set_setting(&mut transaction, auth.tenant_id, KEY_INBOX_UNREAD_ONLY, flag(value)).await?;
    }
    if let Some(days) = payload.inbox_lookback_days {
        set_setting(&mut transaction, auth.tenant_id, KEY_LOOKBACK_DAYS, &days.to_string()).await?;
    }
    if let Some(limit) = payload.max_per_folder {
        set_setting(&mut transaction, auth.tenant_id, KEY_MAX_PER_FOLDER, &limit.to_string()).await?;
    }
    if let Some(names) = &payload.ignored_labels {
        let names = serde_json::to_string(&email_rules::normalize_names(names)).expect("names are JSON");
        set_setting(&mut transaction, auth.tenant_id, KEY_IGNORED_LABELS, &names).await?;
    }
    if let Some(rules) = &sender_rules {
        set_setting(&mut transaction, auth.tenant_id, KEY_SENDER_RULES, &serde_json::to_string(rules).expect("rules are JSON")).await?;
    }
    transaction.commit().await?;
    Ok(Json(load_settings(&state, auth.tenant_id).await?))
}

// ── Scan control ──────────────────────────────────────────────────────────────────────────

#[derive(Serialize)]
pub struct FolderOut {
    id: String,
    name: String,
    /// Messages carrying this label (not its sublabels); `None` when Gmail wouldn't say.
    messages: Option<u64>,
}

/// What a person is told when Gmail can't be read for them; the detail goes to the log.
pub(crate) fn gmail_unavailable(error: GmailError) -> ApiError {
    match error {
        GmailError::NotAuthenticated(message) => ApiError::Detail(StatusCode::UNAUTHORIZED, message),
        disabled @ GmailError::ApiDisabled { .. } => ApiError::Detail(StatusCode::BAD_GATEWAY, disabled.to_string()),
        other => {
            tracing::warn!("Could not read Gmail: {other}");
            ApiError::Detail(StatusCode::BAD_GATEWAY, "Gmail could not be reached. Try again in a moment.".to_owned())
        }
    }
}

/// `GET /email/folders`: the Gmail folders (labels) the account made, for choosing which to
/// scan and which to ignore. Names are slash-separated, so `Cooking/Italian` is under `Cooking`.
pub async fn folder_list(State(state): State<AppState>, _auth: GmailContext) -> Result<Json<Vec<FolderOut>>, ApiError> {
    if !state.config.email_scan.token_file.exists() {
        return Err(ApiError::Detail(StatusCode::UNAUTHORIZED, "Not authenticated with Gmail.".to_owned()));
    }
    let gmail = GmailClient::open(&state.config.email_scan).await.map_err(gmail_unavailable)?;
    let labels = gmail.list_user_labels().await.map_err(gmail_unavailable)?;
    let ids: Vec<String> = labels.iter().map(|(id, _)| id.clone()).collect();
    let totals = gmail.label_message_totals(&ids).await;
    Ok(Json(labels.into_iter().map(|(id, name)| FolderOut { messages: totals.get(&id).copied(), id, name }).collect()))
}

/// `POST /email/scan`: starts a scan in the background (202); progress is polled.
pub async fn start_scan(State(state): State<AppState>, GmailContext(auth): GmailContext) -> Result<(StatusCode, Json<Value>), ApiError> {
    if !state.config.email_scan.token_file.exists() {
        return Err(ApiError::Detail(StatusCode::UNAUTHORIZED, "Not authenticated with Gmail.".to_owned()));
    }
    // Settings are read before the slot is claimed: a failure here must not leave the scan
    // marked as running with nothing running.
    let settings = load_settings(&state, auth.tenant_id).await?;
    if !state.email_scan.try_start(auth.tenant_id) {
        return Err(ApiError::conflict("A scan is already running."));
    }
    tokio::spawn(run_scan(state.clone(), auth.tenant_id, settings));
    Ok((StatusCode::ACCEPTED, Json(json!({"status": "started"}))))
}

/// `GET /email/scan/status`
pub async fn scan_status(State(state): State<AppState>, auth: AuthContext) -> Json<ScanStatus> {
    Json(state.email_scan.status_for(auth.tenant_id))
}

/// `GET /email/scan/report`: the most recent scan's line per email.
pub async fn scan_report(State(state): State<AppState>, auth: AuthContext) -> Json<Value> {
    Json(serde_json::to_value(state.email_scan.report_for(auth.tenant_id)).expect("a report is JSON"))
}

/// `DELETE /email/admin/reset-scan-history`: forgets which emails were scanned (and the
/// candidates made from them; a page waiting in the review queue stays) for this household, so the next scan reads everything again.
pub async fn reset_scan_history(State(state): State<AppState>, auth: AuthContext) -> Result<Json<Value>, ApiError> {
    if state.email_scan.is_running() {
        return Err(ApiError::conflict("Cannot reset while a scan is running."));
    }
    let mut transaction = state.pool.begin().await?;
    sqlx::query("DELETE FROM email_recipe_candidates WHERE tenant_id = $1 AND scanned_email_id IS NOT NULL")
        .bind(auth.tenant_id.0)
        .execute(&mut *transaction)
        .await?;
    let deleted = sqlx::query("DELETE FROM scanned_emails WHERE tenant_id = $1")
        .bind(auth.tenant_id.0)
        .execute(&mut *transaction)
        .await?
        .rows_affected();
    transaction.commit().await?;
    tracing::info!("Admin: scan history reset, {deleted} scanned_emails rows deleted.");
    Ok(Json(json!({"deleted": deleted})))
}

// ── Candidates ────────────────────────────────────────────────────────────────────────────

// ai: claude-sonnet-5-5 | 2026-12-19
/// `EmailCandidateOut`: a recipe found in an email, waiting to be kept or discarded.
#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct CandidateOut {
    id: i32,
    title: String,
    description: Option<String>,
    ingredients: Option<String>,
    instructions: Option<String>,
    servings: Option<String>,
    prep_time: Option<String>,
    cook_time: Option<String>,
    source_sender: Option<String>,
    source_subject: Option<String>,
    /// The page a bulk capture read; `None` for a candidate made from an email.
    source_url: Option<String>,
    #[serde(serialize_with = "naive_timestamp")]
    created_at: NaiveDateTime,
}

/// `GET /email/candidates`: the pending ones, newest first.
pub async fn list_candidates(State(state): State<AppState>, auth: AuthContext) -> Result<Json<Vec<CandidateOut>>, ApiError> {
    let candidates = sqlx::query_as(
        "SELECT id, title, description, ingredients, instructions, servings, prep_time, cook_time, source_sender, \
         source_subject, web_source_url AS source_url, created_at FROM email_recipe_candidates WHERE tenant_id = $1 AND status = 'pending' \
         ORDER BY created_at DESC, id DESC",
    )
    .bind(auth.tenant_id.0)
    .fetch_all(&state.pool)
    .await?;
    Ok(Json(candidates))
}

#[derive(sqlx::FromRow)]
struct CandidateRow {
    /// `None` for a candidate made from a web page, which has `web_source_url` instead.
    scanned_email_id: Option<i32>,
    title: String,
    description: Option<String>,
    ingredients: Option<String>,
    instructions: Option<String>,
    servings: Option<String>,
    prep_time: Option<String>,
    cook_time: Option<String>,
    source_sender: Option<String>,
    web_source_url: Option<String>,
    web_image_url: Option<String>,
    web_site_name: Option<String>,
    erc_notes: Option<String>,
    erc_photos: DbJson<Vec<PhotoRef>>,
    status: String,
}

// A macro so the SQL stays a literal, as sqlx requires (see tags.rs).
macro_rules! candidate_select {
    () => {
        "SELECT scanned_email_id, title, description, ingredients, instructions, servings, prep_time, cook_time, \
         source_sender, web_source_url, web_image_url, web_site_name, erc_notes, erc_photos, status FROM email_recipe_candidates WHERE id = $1 AND tenant_id = $2"
    };
}

fn candidate_not_found() -> ApiError {
    ApiError::not_found("Candidate not found.")
}

// ai: claude-sonnet-5-5 | 2026-12-19
/// `POST /email/candidates/{id}/import`: keeps a candidate as a recipe. The email is read
/// again for pictures (the candidate holds only the text), all before the transaction that
/// creates the recipe, which locks the candidate so two clicks make one recipe.
pub async fn import_candidate(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidPath(candidate_id): ValidPath<i32>,
) -> Result<(StatusCode, Json<RecipeOut>), ApiError> {
    let tenant = auth.tenant_id;
    let candidate: CandidateRow = sqlx::query_as(candidate_select!())
        .bind(candidate_id)
        .bind(tenant.0)
        .fetch_optional(&state.pool)
        .await?
        .ok_or_else(candidate_not_found)?;
    if candidate.status != "pending" {
        return Err(already(&candidate.status));
    }

    // A candidate from an email: its pictures, for the user to choose from (failing to read the
    // email only means there are none). One from a page: its one picture, downloaded now.
    let sender = candidate.source_sender.clone().unwrap_or_default();
    let scored = match candidate.scanned_email_id {
        Some(scanned_email_id) => match email_html(&state, tenant, scanned_email_id).await {
            Some(html) => gather_candidates(&state, &html).await,
            None => Vec::new(),
        },
        None => Vec::new(),
    };
    let stored = match (&candidate.web_source_url, &candidate.web_image_url) {
        (Some(source_url), Some(image_url)) => capture::store_page_image(&state, tenant, image_url, &candidate.title, source_url).await,
        _ => None,
    };

    let saved = async {
        let mut transaction = state.pool.begin().await?;
        let locked: CandidateRow = sqlx::query_as(concat!(candidate_select!(), " FOR UPDATE"))
            .bind(candidate_id)
            .bind(tenant.0)
            .fetch_optional(&mut *transaction)
            .await?
            .ok_or_else(candidate_not_found)?;
        if locked.status != "pending" {
            return Err(already(&locked.status));
        }
        let mut tag_ids = Vec::new();
        let recipe = match &locked.web_source_url {
            Some(source_url) => {
                let site = locked.web_site_name.clone().filter(|name| !name.is_empty());
                if let Some(name) = &site
                    && let Some(source_tag) = sources::get_or_create_source_tag(&mut transaction, tenant, name).await?
                {
                    tag_ids.push(source_tag);
                }
                NewRecipe {
                    source_url: Some(source_url.clone()),
                    source_type: "web".to_owned(),
                    source_originator: site,
                    image_key: stored.as_ref().map(|stored| stored.image_key.clone()),
                    thumbnail_key: stored.as_ref().map(|stored| stored.thumbnail_key.clone()),
                    // The picture's own address stands in when it could not be downloaded.
                    image_url: if stored.is_some() { None } else { locked.web_image_url.clone() },
                    ..candidate_recipe(&locked)
                }
            }
            None => NewRecipe {
                source_type: "email".to_owned(),
                source_originator: sources::originator_from_sender(&sender),
                ..candidate_recipe(&locked)
            },
        };
        let recipe_id = RecipeRepository::create_in(&mut transaction, tenant, &recipe, &tag_ids).await?;
        let has_candidates = store_candidates(&mut transaction, tenant, recipe_id, &sender, scored.clone()).await?;
        if has_candidates {
            RecipeRepository::mark_image_pending(&mut transaction, tenant, recipe_id).await?;
        }
        sqlx::query("UPDATE email_recipe_candidates SET status = 'imported', recipe_id = $3 WHERE id = $1 AND tenant_id = $2")
            .bind(candidate_id)
            .bind(tenant.0)
            .bind(recipe_id)
            .execute(&mut *transaction)
            .await?;
        if let Some(scanned_email_id) = locked.scanned_email_id {
            sqlx::query("UPDATE scanned_emails SET disposition = 'imported' WHERE id = $1 AND tenant_id = $2")
                .bind(scanned_email_id)
                .bind(tenant.0)
                .execute(&mut *transaction)
                .await?;
        }
        transaction.commit().await?;
        Ok::<(i32, bool), ApiError>((recipe_id, has_candidates))
    }
    .await;
    let (recipe_id, has_candidates) = match saved {
        Ok(saved) => saved,
        Err(error) => {
            // Nothing will ever refer to the downloaded picture, so it must not be left in storage.
            if let Some(stored) = &stored {
                capture::discard_image(&state, stored).await;
            }
            return Err(error);
        }
    };
    auto_tag::spawn(&state, tenant, vec![recipe_id]);
    if let Some(stored) = &stored {
        state.storage.tag_with_recipe_id(&[&stored.image_key, &stored.thumbnail_key], recipe_id).await;
    }

    let added = recipe_photos::save_from_source(&state, tenant, recipe_id, &candidate.erc_photos.0).await;
    if has_candidates && added == 0 {
        maybe_auto_apply(&state, tenant, recipe_id).await;
    }
    Ok((StatusCode::CREATED, Json(recipe_out(&state, tenant, recipe_id).await?)))
}

/// The recipe a candidate's text makes, before the source fields (which differ for an email and a
/// page) and the picture are filled in.
fn candidate_recipe(candidate: &CandidateRow) -> NewRecipe {
    NewRecipe {
        title: candidate.title.clone(),
        description: candidate.description.clone(),
        ingredients: candidate.ingredients.clone(),
        instructions: candidate.instructions.clone(),
        servings: candidate.servings.clone(),
        prep_time: candidate.prep_time.clone(),
        cook_time: candidate.cook_time.clone(),
        source_url: None,
        source_type: String::new(),
        source_originator: None,
        notes: candidate.erc_notes.clone(),
        image_key: None,
        thumbnail_key: None,
        image_url: None,
    }
}

fn already(status: &str) -> ApiError {
    ApiError::conflict(&format!("Candidate already {status}."))
}

/// The raw HTML of a scanned email, fetched from Gmail again; `None` if it can't be.
async fn email_html(state: &AppState, tenant: TenantId, scanned_email_id: i32) -> Option<String> {
    let message_id: Option<String> = sqlx::query_scalar("SELECT gmail_message_id FROM scanned_emails WHERE id = $1 AND tenant_id = $2")
        .bind(scanned_email_id)
        .bind(tenant.0)
        .fetch_optional(&state.pool)
        .await
        .ok()
        .flatten();
    let message_id = message_id?;
    // ai: claude-sonnet-5-6 | 2026-12-29
    if !owns_gmail(state, tenant).await.unwrap_or(false) {
        return None;
    }
    let outcome = async {
        let gmail = GmailClient::open(&state.config.email_scan).await?;
        gmail.get_message(&message_id).await
    }
    .await;
    match outcome {
        Ok(message) => Some(gmail::extract_html(&message)).filter(|html| !html.is_empty()),
        Err(error) => {
            tracing::warn!("Could not re-fetch email HTML for scanned email {scanned_email_id}: {error}");
            None
        }
    }
}

/// `DELETE /email/candidates/{id}`: rejects a candidate (and marks its email discarded).
pub async fn discard_candidate(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidPath(candidate_id): ValidPath<i32>,
) -> Result<StatusCode, ApiError> {
    let mut transaction = state.pool.begin().await?;
    let discarded: Option<Option<i32>> = sqlx::query_scalar(
        "UPDATE email_recipe_candidates SET status = 'discarded' WHERE id = $1 AND tenant_id = $2 RETURNING scanned_email_id",
    )
    .bind(candidate_id)
    .bind(auth.tenant_id.0)
    .fetch_optional(&mut *transaction)
    .await?;
    // A candidate made from a page has no email to mark.
    let scanned_email_id = discarded.ok_or_else(candidate_not_found)?;
    if let Some(scanned_email_id) = scanned_email_id {
        sqlx::query("UPDATE scanned_emails SET disposition = 'discarded' WHERE id = $1 AND tenant_id = $2")
            .bind(scanned_email_id)
            .bind(auth.tenant_id.0)
            .execute(&mut *transaction)
            .await?;
    }
    transaction.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

// ── The scan itself ───────────────────────────────────────────────────────────────────────

/// Why one message couldn't be processed. It goes in the scan's error list and log.
#[derive(Debug)]
enum MessageError {
    Gmail(GmailError),
    Claude(ClaudeError),
    Database(sqlx::Error),
}

impl std::fmt::Display for MessageError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Gmail(error) => std::fmt::Display::fmt(error, formatter),
            Self::Claude(error) => std::fmt::Display::fmt(error, formatter),
            Self::Database(error) => write!(formatter, "database error: {error}"),
        }
    }
}

impl From<GmailError> for MessageError {
    fn from(error: GmailError) -> Self {
        Self::Gmail(error)
    }
}
impl From<ClaudeError> for MessageError {
    fn from(error: ClaudeError) -> Self {
        Self::Claude(error)
    }
}
impl From<sqlx::Error> for MessageError {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

// ai: claude-sonnet-5-5 | 2026-12-19
/// Scans Gmail for `tenant`. Runs as a background task; `try_start` already claimed the slot.
async fn run_scan(state: AppState, tenant: TenantId, settings: EmailSettings) {
    let gmail = match GmailClient::open(&state.config.email_scan).await {
        Ok(gmail) => gmail,
        Err(error) => {
            tracing::error!("Email scan: not authenticated: {error}");
            state.email_scan.update(|status| {
                status.running = false;
                status.errors.push(error.to_string());
            });
            return;
        }
    };
    let _finished = ScanFinished(&state.email_scan);
    scan_folders(&state, &gmail, tenant, &settings).await;
}

/// The messages to read, per folder, with the folder names to show.
struct Folders {
    /// `(name, message ids newest first)`, in the order they are capped.
    listed: Vec<(String, Vec<String>)>,
    /// Message id → the folders it is in, for the log.
    names: HashMap<String, String>,
}

/// The longest "never" exclusion put into a listing's search.
const MAX_EXCLUSION_CHARS: usize = 1500;

/// Adds a folder's messages to what is listed, and to each message's folder names.
fn add_folder(folders: &mut Folders, name: String, ids: Vec<String>, joiner: &str) {
    for id in &ids {
        let named = match folders.names.get(id) {
            Some(known) => format!("{known}{joiner}{name}"),
            None => name.clone(),
        };
        folders.names.insert(id.clone(), named);
    }
    folders.listed.push((name, ids));
}

// ai: claude-sonnet-5-5 | 2026-12-19
/// Every message carrying a label whose state is ignore (see `email_rules::folder_state`). Left
/// out of every folder, so a message that is in a scanned folder and an ignored one is not scanned.
async fn ignored_messages(
    gmail: &GmailClient,
    labels: &[(String, String)],
    settings: &EmailSettings,
) -> Result<HashSet<String>, GmailError> {
    let mut blocked = HashSet::new();
    for (label_name, label_id) in labels {
        if email_rules::folder_state(label_name, &settings.labels, &settings.ignored_labels) == Some(FolderState::Ignore) {
            blocked.extend(gmail.list_messages_by_label_id(label_id, label_name, "").await?);
        }
    }
    Ok(blocked)
}

// ai: claude-sonnet-5-5 | 2026-12-19
/// Lists each scanned label (a chosen folder and its sublabels, less any the choices take out),
/// each "always" sender's mail from the whole mailbox, and optionally the recent inbox. Ignored
/// labels and "never" senders are left out. Fails, listing nothing, if the labels can't be read:
/// scanning without knowing what to leave out would read mail the user said not to.
async fn list_folders(state: &AppState, gmail: &GmailClient, settings: &EmailSettings) -> Result<Folders, GmailError> {
    let in_folder = |name: String| state.email_scan.update(|status| status.current_folder = Some(name));
    let mut folders = Folders { listed: Vec::new(), names: HashMap::new() };
    let mut exclude = email_rules::never_exclusion(&settings.sender_rules);

    in_folder("Resolving labels…".to_owned());
    let mut labels = gmail.all_labels().await?;
    labels.sort_by(|left, right| left.0.to_lowercase().cmp(&right.0.to_lowercase()).then_with(|| left.0.cmp(&right.0)));
    let mut blocked = ignored_messages(gmail, &labels, settings).await?;
    // ai: claude-sonnet-5-6 | 2026-12-29
    // Too many "never" senders to leave out inside one search: list their mail instead and
    // take it away. A failure stops the scan, which must not read what was ruled out.
    if exclude.len() > MAX_EXCLUSION_CHARS {
        for (senders, keeping) in email_rules::never_groups(&settings.sender_rules) {
            blocked.extend(gmail.list_messages_from(&senders, &keeping).await?);
        }
        exclude.clear();
    }
    let without_blocked = |mut ids: Vec<String>| {
        ids.retain(|id| !blocked.contains(id));
        ids
    };
    let scanned: Vec<&(String, String)> = labels
        .iter()
        .filter(|(name, _)| email_rules::folder_state(name, &settings.labels, &settings.ignored_labels) == Some(FolderState::Scan))
        .collect();
    if scanned.is_empty() && !settings.labels.is_empty() {
        tracing::warn!("Email scan: no Gmail labels match the chosen folders {:?}", settings.labels);
    }
    for (label_name, label_id) in scanned {
        in_folder(format!("Listing: {label_name}"));
        let ids = gmail.list_messages_by_label_id(label_id, label_name, &exclude).await.unwrap_or_else(|error| {
            tracing::warn!("Email scan: failed to list label {label_name:?}: {error}");
            Vec::new()
        });
        add_folder(&mut folders, label_name.clone(), without_blocked(ids), ", ");
    }

    for rule in settings.sender_rules.iter().filter(|rule| rule.mode == RuleMode::Always) {
        in_folder(format!("Listing: from {}", rule.pattern));
        let ids = gmail.list_messages_from(&rule.pattern, &exclude).await.unwrap_or_else(|error| {
            tracing::warn!("Email scan: failed to list mail from {:?}: {error}", rule.pattern);
            Vec::new()
        });
        add_folder(&mut folders, format!("From {}", rule.pattern), without_blocked(ids), ", ");
    }

    if settings.scan_inbox {
        in_folder("Listing: Inbox".to_owned());
        let ids =
            gmail.list_inbox_messages(settings.inbox_lookback_days, settings.inbox_unread_only, &exclude).await.unwrap_or_else(|error| {
                tracing::warn!("Email scan: failed to list inbox: {error}");
                Vec::new()
            });
        add_folder(&mut folders, "Inbox".to_owned(), without_blocked(ids), " + ");
    }
    Ok(folders)
}

/// The unscanned messages to process: each folder's unscanned ones, at most `max_per_folder`
/// of them (0: all). A message in several folders counts against the first that lists it.
fn choose_messages(listed: &[(String, Vec<String>)], already_scanned: &HashSet<String>, max_per_folder: i64) -> Vec<String> {
    let mut queued: HashSet<&str> = HashSet::new();
    let mut chosen = Vec::new();
    for (folder, ids) in listed {
        let unscanned: Vec<&String> = ids.iter().filter(|id| !already_scanned.contains(*id) && !queued.contains(id.as_str())).collect();
        let take = if max_per_folder > 0 { unscanned.len().min(max_per_folder as usize) } else { unscanned.len() };
        if unscanned.len() > take {
            tracing::info!(
                "Folder {folder:?}: {} unscanned messages, capped at {max_per_folder}; {} deferred to future scans.",
                unscanned.len(),
                unscanned.len() - take
            );
        }
        for id in unscanned.into_iter().take(take) {
            queued.insert(id);
            chosen.push(id.clone());
        }
    }
    chosen
}

async fn scan_folders(state: &AppState, gmail: &GmailClient, tenant: TenantId, settings: &EmailSettings) {
    let folders = match list_folders(state, gmail, settings).await {
        Ok(folders) => folders,
        Err(error) => {
            tracing::error!("Email scan: could not read the Gmail labels: {error}");
            // ai: claude-sonnet-5-6 | 2026-12-27
            let cause = match error {
                GmailError::ApiDisabled { .. } => format!(" {error}"),
                _ => String::new(),
            };
            state
                .email_scan
                .update(|status| status.errors.push(format!("Could not read your Gmail folders, so nothing was scanned.{cause}")));
            return;
        }
    };
    let total_found = folders.names.len();

    let already_scanned: HashSet<String> = match sqlx::query_scalar("SELECT gmail_message_id FROM scanned_emails WHERE tenant_id = $1")
        .bind(tenant.0)
        .fetch_all(&state.pool)
        .await
    {
        Ok(ids) => ids.into_iter().collect(),
        Err(error) => {
            tracing::error!("Email scan: could not read the scanned-email history: {error}");
            state.email_scan.update(|status| status.errors.push("Could not read the scanned-email history.".to_owned()));
            return;
        }
    };
    let new_ids = choose_messages(&folders.listed, &already_scanned, settings.max_per_folder);
    tracing::info!("Email scan: {total_found} found, {} already scanned, {} to process.", already_scanned.len(), new_ids.len());
    // New emails in the chosen folders that this scan does not take: the limit held them back.
    let waiting = folders.names.keys().filter(|id| !already_scanned.contains(*id)).count() - new_ids.len();
    state.email_scan.update(|status| {
        status.total = new_ids.len();
        status.found = total_found;
        status.waiting = waiting;
        status.per_folder_limit = usize::try_from(settings.max_per_folder).unwrap_or(0);
        status.already_scanned = already_scanned.len();
    });

    for (index, message_id) in new_ids.iter().enumerate() {
        let folder = folders.names.get(message_id).cloned().unwrap_or_else(|| "Unknown".to_owned());
        let mut entry = ScanLogEntry {
            sender: "(unknown)".to_owned(),
            subject: format!("(message ID: {message_id})"),
            folder: folder.clone(),
            result: "error".to_owned(),
            title: None,
            reason: None,
        };
        state.email_scan.update(|status| status.current_folder = Some(folder));
        if let Err(error) = process_one_message(state, gmail, tenant, message_id, settings.auto_import, &mut entry).await {
            tracing::warn!("Email scan: error on message {message_id}: {error}");
            entry.result = "error".to_owned();
            entry.reason = Some(clipped(&error.to_string(), LOG_REASON_CHARS));
            state.email_scan.update(|status| status.errors.push(format!("{message_id}: {error}")));
        }
        state.email_scan.add_log(entry);
        state.email_scan.update(|status| status.processed = index + 1);
    }
}

async fn insert_scanned_email(
    connection: &mut PgConnection,
    tenant: TenantId,
    message_id: &str,
    subject: &str,
    sender: &str,
    disposition: &str,
) -> Result<i32, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO scanned_emails (tenant_id, gmail_message_id, subject, sender, disposition, scanned_at) \
         VALUES ($1, $2, $3, $4, $5, now() AT TIME ZONE 'UTC') RETURNING id",
    )
    .bind(tenant.0)
    .bind(message_id)
    .bind(clipped(subject, SUBJECT_CHARS))
    .bind(clipped(sender, SENDER_CHARS))
    .bind(disposition)
    .fetch_one(connection)
    .await
}

async fn insert_candidate(
    connection: &mut PgConnection,
    tenant: TenantId,
    scanned_email_id: i32,
    subject: &str,
    sender: &str,
    extracted: &CaptureResult,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO email_recipe_candidates (tenant_id, scanned_email_id, title, description, ingredients, instructions, \
         servings, prep_time, cook_time, source_sender, source_subject, erc_notes, erc_photos, status, created_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, 'pending', now() AT TIME ZONE 'UTC')",
    )
    .bind(tenant.0)
    .bind(scanned_email_id)
    .bind(&extracted.title)
    .bind(&extracted.description)
    .bind(&extracted.ingredients)
    .bind(&extracted.instructions)
    .bind(&extracted.servings)
    .bind(&extracted.prep_time)
    .bind(&extracted.cook_time)
    .bind(clipped(sender, SENDER_CHARS))
    .bind(clipped(subject, SUBJECT_CHARS))
    .bind(&extracted.notes)
    .bind(DbJson(&extracted.photos))
    .execute(connection)
    .await?;
    Ok(())
}

fn has_body(extracted: &CaptureResult) -> bool {
    extracted.ingredients.as_deref().is_some_and(|text| !text.is_empty())
        || extracted.instructions.as_deref().is_some_and(|text| !text.is_empty())
}

// ai: claude-sonnet-5-5 | 2026-12-20
/// The ingredients list reduced to its letters and digits, lower-cased and single-spaced, so
/// the same list typed with other punctuation, line breaks or capitals compares equal.
/// Empty if there is nothing to compare. The database side
/// (`btrim(regexp_replace(lower(ingredients), '[^a-z0-9]+', ' ', 'g'))`) must stay the same.
pub(crate) fn ingredients_key(ingredients: Option<&str>) -> String {
    let mut key = String::new();
    for character in ingredients.unwrap_or_default().chars().flat_map(char::to_lowercase) {
        if character.is_ascii_lowercase() || character.is_ascii_digit() {
            key.push(character);
        } else if !key.is_empty() && !key.ends_with(' ') {
            key.push(' ');
        }
    }
    key.truncate(key.trim_end().len());
    key
}

// ai: claude-sonnet-5-5 | 2026-12-20
/// The title of a recipe in the book (or a candidate waiting in the review queue) with exactly
/// these ingredients, if there is one. Title alone never counts: two sources can name
/// different recipes alike.
pub(crate) async fn known_recipe_with_ingredients(pool: &PgPool, tenant: TenantId, key: &str) -> Result<Option<String>, sqlx::Error> {
    if key.is_empty() {
        return Ok(None);
    }
    sqlx::query_scalar(
        "SELECT title FROM recipes WHERE tenant_id = $1 AND btrim(regexp_replace(lower(ingredients), '[^a-z0-9]+', ' ', 'g')) = $2 \
         UNION ALL \
         SELECT title FROM email_recipe_candidates WHERE tenant_id = $1 AND status = 'pending' \
           AND btrim(regexp_replace(lower(ingredients), '[^a-z0-9]+', ' ', 'g')) = $2 \
         LIMIT 1",
    )
    .bind(tenant.0)
    .bind(key)
    .fetch_optional(pool)
    .await
}

/// What became of a web page sent to the review queue.
pub(crate) enum QueuedPage {
    Queued,
    /// Not queued: the book or the queue already has it. The reason is for the user.
    Duplicate(String),
}

/// Where a recipe read from a web page came from.
pub(crate) struct PageToQueue<'a> {
    pub source_url: &'a str,
    pub image_url: Option<&'a str>,
    /// The site's name, which becomes the recipe's source tag.
    pub site_name: Option<&'a str>,
}

// ai: claude-sonnet-5-5 | 2026-12-23
/// Puts a recipe read from a web page in the review queue, unless the book or the queue already
/// has it: the same page address, or (whatever the title) the same ingredients.
pub(crate) async fn queue_page_candidate(
    pool: &PgPool,
    tenant: TenantId,
    page: PageToQueue<'_>,
    extracted: &CaptureResult,
) -> Result<QueuedPage, sqlx::Error> {
    let source_url = page.source_url;
    let in_book: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM recipes WHERE tenant_id = $1 AND source_url = $2)")
        .bind(tenant.0)
        .bind(source_url)
        .fetch_one(pool)
        .await?;
    if in_book {
        return Ok(QueuedPage::Duplicate("This page is already in your recipe book".to_owned()));
    }
    let in_queue: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM email_recipe_candidates WHERE tenant_id = $1 AND status = 'pending' AND web_source_url = $2)",
    )
    .bind(tenant.0)
    .bind(source_url)
    .fetch_one(pool)
    .await?;
    if in_queue {
        return Ok(QueuedPage::Duplicate("This page is already waiting in the review queue".to_owned()));
    }
    if let Some(existing) = known_recipe_with_ingredients(pool, tenant, &ingredients_key(extracted.ingredients.as_deref())).await? {
        return Ok(QueuedPage::Duplicate(format!("Already have it as \"{existing}\" (same ingredients)")));
    }
    sqlx::query(
        "INSERT INTO email_recipe_candidates (tenant_id, title, description, ingredients, instructions, servings, prep_time, cook_time, \
         web_source_url, web_image_url, web_site_name, erc_notes, erc_photos, status, created_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, 'pending', now() AT TIME ZONE 'UTC')",
    )
    .bind(tenant.0)
    .bind(&extracted.title)
    .bind(&extracted.description)
    .bind(&extracted.ingredients)
    .bind(&extracted.instructions)
    .bind(&extracted.servings)
    .bind(&extracted.prep_time)
    .bind(&extracted.cook_time)
    .bind(source_url)
    .bind(page.image_url)
    .bind(page.site_name)
    .bind(&extracted.notes)
    .bind(DbJson(&extracted.photos))
    .execute(pool)
    .await?;
    Ok(QueuedPage::Queued)
}

fn disposition(auto_import: bool) -> &'static str {
    if auto_import { "imported" } else { "candidate" }
}

// ai: claude-sonnet-5-6 | 2026-12-29
/// The text Claude reads for an email: from its HTML with `[photo N]` markers when it has
/// pictures, otherwise the plain body.
pub(crate) fn text_with_photos(html_body: &str, body: String) -> (String, Vec<String>) {
    let urls = email_photo_urls(html_body);
    if urls.is_empty() { (body, urls) } else { (gmail::html_to_marked_text(html_body, &urls), urls) }
}

// ai: claude-sonnet-5-5 | 2026-12-19
/// Reads one message and records what came of it. Three phases, as in Python: a recipe in the
/// email's own text; failing that, the recipe pages its "Get the recipe" links lead to;
/// failing that, nothing. Only a message that was fully handled is marked scanned, so one
/// that failed (Gmail, Claude, the database) is tried again next scan.
async fn process_one_message(
    state: &AppState,
    gmail: &GmailClient,
    tenant: TenantId,
    message_id: &str,
    auto_import: bool,
    entry: &mut ScanLogEntry,
) -> Result<(), MessageError> {
    let message = gmail.get_message(message_id).await?;
    let (subject, sender, body) = gmail::extract_text(&message);
    let html_body = gmail::extract_html(&message);
    entry.sender = sender.clone();
    entry.subject = subject.clone();

    // Phase 1: a recipe in the body.
    let (text, photo_urls) = text_with_photos(&html_body, body);
    let extracted = parse_recipe_from_email(&state.claude, &subject, &sender, &text, &photo_urls).await?.filter(|extracted| {
        if !has_body(extracted) {
            tracing::debug!("Email scan: {subject:?} has recipe signal but no ingredients or instructions — skipping");
        }
        has_body(extracted)
    });
    if let Some(extracted) = extracted {
        // The same recipe may already be in the book from another email or another site.
        if let Some(existing) =
            known_recipe_with_ingredients(&state.pool, tenant, &ingredients_key(extracted.ingredients.as_deref())).await?
        {
            entry.result = "duplicate".to_owned();
            entry.title = Some(extracted.title.clone());
            entry.reason = Some(format!("Already in your recipe book as \"{existing}\" (same ingredients)"));
            let mut connection = state.pool.acquire().await?;
            insert_scanned_email(&mut connection, tenant, message_id, &subject, &sender, "no_recipe").await?;
            state.email_scan.update(|status| status.duplicates += 1);
            return Ok(());
        }
        entry.result = disposition(auto_import).to_owned();
        entry.title = Some(extracted.title.clone());
        // Pictures are looked up before the transaction: that needs the network.
        let scored = if auto_import { gather_candidates(state, &html_body).await } else { Vec::new() };

        let photos = extracted.photos.clone();
        let mut transaction = state.pool.begin().await?;
        let scanned_id = insert_scanned_email(&mut transaction, tenant, message_id, &subject, &sender, disposition(auto_import)).await?;
        let mut saved_recipe = None;
        let mut created = Vec::new();
        if auto_import {
            let recipe_id = RecipeRepository::create_in(
                &mut transaction,
                tenant,
                &new_recipe(extracted, None, "email", sources::originator_from_sender(&sender)),
                &[],
            )
            .await?;
            created.push(recipe_id);
            if store_candidates(&mut transaction, tenant, recipe_id, &sender, scored).await? {
                RecipeRepository::mark_image_pending(&mut transaction, tenant, recipe_id).await?;
                saved_recipe = Some(recipe_id);
            }
        } else {
            insert_candidate(&mut transaction, tenant, scanned_id, &subject, &sender, &extracted).await?;
        }
        transaction.commit().await?;
        let mut added = 0;
        for recipe_id in &created {
            added += recipe_photos::save_from_source(state, tenant, *recipe_id, &photos).await;
        }
        auto_tag::spawn(state, tenant, created);

        // A learned pick only matters when the email's own pictures gave the recipe none.
        if let Some(recipe_id) = saved_recipe
            && added == 0
        {
            maybe_auto_apply(state, tenant, recipe_id).await;
        }
        state.email_scan.update(|status| status.imported += 1);
        return Ok(());
    }

    // Phase 2: no recipe in the body; follow "Get the recipe" links.
    let urls = extract_recipe_links(&html_body);
    if !urls.is_empty() {
        tracing::info!("Email scan: no inline recipe for {subject:?}; following {} link(s)", urls.len());
        let (linked, duplicates) = read_linked_recipes(state, tenant, &urls, auto_import).await;
        let count = linked.len();
        let titles: Vec<String> = linked.iter().map(|recipe| recipe.extracted.title.clone()).collect();
        save_linked_recipes(state, tenant, message_id, &subject, &sender, linked, auto_import).await?;
        if count > 0 {
            let plural = format!("{count} recipe{} via links", if count > 1 { "s" } else { "" });
            entry.result = disposition(auto_import).to_owned();
            entry.title = Some(format!("{plural}: {}", titles.join("; ")));
            state.email_scan.update(|status| status.imported += count);
        } else if duplicates > 0 {
            entry.result = "duplicate".to_owned();
            entry.reason =
                Some(format!("Already in your recipe book ({duplicates} linked recipe{})", if duplicates > 1 { "s" } else { "" }));
            state.email_scan.update(|status| status.duplicates += 1);
        } else {
            entry.result = "no_recipe".to_owned();
            entry.reason = Some(format!("Followed {} link(s) but found no recipe content", urls.len()));
            state.email_scan.update(|status| status.no_recipe += 1);
        }
        return Ok(());
    }

    // Phase 3: genuinely no recipe.
    entry.result = "no_recipe".to_owned();
    entry.reason = Some("No recipe content detected".to_owned());
    let mut connection = state.pool.acquire().await?;
    insert_scanned_email(&mut connection, tenant, message_id, &subject, &sender, "no_recipe").await?;
    state.email_scan.update(|status| status.no_recipe += 1);
    Ok(())
}

/// A recipe found on a page an email linked to, read but not yet saved.
struct LinkedRecipe {
    extracted: CaptureResult,
    /// Where the page really is after redirects: the address the recipe is saved under.
    final_url: String,
    /// The page's own picture, to link if it couldn't be stored.
    og_image_url: Option<String>,
    stored: Option<StoredImages>,
}

async fn recipe_with_source_exists(state: &AppState, tenant: TenantId, url: &str) -> bool {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM recipes WHERE tenant_id = $1 AND source_url = $2)")
        .bind(tenant.0)
        .bind(url)
        .fetch_one(&state.pool)
        .await
        .unwrap_or(false)
}

// ai: claude-sonnet-5-5 | 2026-12-19
/// Fetches each link and reads its recipe (JSON-LD when complete, else Claude). A link that
/// can't be fetched or read is skipped, as is one whose recipe is already in the book: the same
/// address, or the same ingredients. The second number counts those already-known ones. When
/// auto-importing, each page's picture is downloaded and stored here, outside any transaction.
async fn read_linked_recipes(state: &AppState, tenant: TenantId, urls: &[String], auto_import: bool) -> (Vec<LinkedRecipe>, usize) {
    let mut found: Vec<LinkedRecipe> = Vec::new();
    let mut duplicates = 0;
    // Addresses and ingredient lists taken by this email's own earlier links, not saved yet.
    let mut taken: HashSet<String> = HashSet::new();
    let mut taken_ingredients: HashSet<String> = HashSet::new();
    for url in urls {
        // Cheap dedup first: tracking links that were already resolved and stored.
        if taken.contains(url) || recipe_with_source_exists(state, tenant, url).await {
            tracing::debug!("Email scan: {url} already in recipe book — skipping");
            duplicates += 1;
            continue;
        }
        let fetched = match state.fetcher.fetch(url).await {
            Ok(fetched) => fetched,
            Err(error) => {
                tracing::warn!("Email scan: failed to fetch linked page {url}: {error}");
                continue;
            }
        };
        let (html, resolved) = (fetched.text(), fetched.final_url.to_string());
        let page = match tokio::task::spawn_blocking(move || parse_page_html(&html, &resolved)).await {
            Ok(page) => page,
            Err(error) => {
                tracing::warn!("Email scan: reading linked page {url} failed: {error}");
                continue;
            }
        };
        let final_url = page.final_url.clone();
        if final_url != *url && (taken.contains(&final_url) || recipe_with_source_exists(state, tenant, &final_url).await) {
            tracing::debug!("Email scan: {url} (→ {final_url}) already in recipe book — skipping");
            duplicates += 1;
            continue;
        }

        let complete = |extracted: &CaptureResult| {
            extracted.ingredients.as_deref().is_some_and(|text| !text.is_empty())
                && extracted.instructions.as_deref().is_some_and(|text| !text.is_empty())
        };
        let from_jsonld = page.jsonld_recipe.as_ref().map(extract_from_jsonld).filter(complete);
        let extracted = match from_jsonld {
            Some(extracted) => Some(capture::from_page(extracted, &page)),
            // JSON-LD absent or incomplete: Claude reads the page text.
            None => match parse_recipe_from_page(&state.claude, &final_url, &page.text).await {
                Ok(extracted) => extracted.map(|extracted| capture::from_page(extracted, &page)),
                Err(error) => {
                    tracing::warn!("Email scan: Claude error on linked page {url}: {error}");
                    continue;
                }
            },
        };
        let Some(extracted) = extracted else {
            tracing::debug!("Email scan: no recipe at linked page {url}");
            continue;
        };
        if !has_body(&extracted) {
            tracing::debug!("Email scan: {url} yielded no ingredients or instructions — skipping");
            continue;
        }

        // The same recipe under another address (or from another email) has the same ingredients.
        let key = ingredients_key(extracted.ingredients.as_deref());
        let known = match known_recipe_with_ingredients(&state.pool, tenant, &key).await {
            Ok(known) => known.is_some(),
            Err(error) => {
                tracing::warn!("Email scan: could not compare {url} with the recipe book: {error}");
                false
            }
        };
        if known || (!key.is_empty() && taken_ingredients.contains(&key)) {
            tracing::debug!("Email scan: {url} has the same ingredients as a recipe already known — skipping");
            duplicates += 1;
            continue;
        }

        let stored = match (&page.og_image_url, auto_import) {
            (Some(image_url), true) => store_linked_image(state, tenant, image_url, &extracted.title, url).await,
            _ => None,
        };
        taken.insert(url.clone());
        taken.insert(final_url.clone());
        taken_ingredients.insert(key);
        found.push(LinkedRecipe { extracted, final_url, og_image_url: page.og_image_url, stored });
    }
    (found, duplicates)
}

/// Downloads a linked page's picture into storage; `None` (logged) if that can't be done.
async fn store_linked_image(state: &AppState, tenant: TenantId, image_url: &str, title: &str, source_url: &str) -> Option<StoredImages> {
    let fetched = match state.fetcher.fetch(image_url).await {
        Ok(fetched) => fetched,
        Err(error) => {
            tracing::warn!("Email scan: image store failed for {image_url}: {error}");
            return None;
        }
    };
    if !SUPPORTED_IMAGE_MEDIA_TYPES.contains(&fetched.content_type.as_str()) {
        return None;
    }
    let (title, source) = (clipped(title, METADATA_TITLE_CHARS), clipped(source_url, METADATA_URL_CHARS));
    let metadata = [("recipe-title", title.as_str()), ("source-type", "email-link"), ("source-url", source.as_str())];
    match store_image(state, tenant, fetched.bytes, &fetched.content_type, &metadata).await {
        Ok(stored) => Some(stored),
        Err(error) => {
            tracing::warn!("Email scan: image store failed for {image_url}: {error:?}");
            None
        }
    }
}

// ai: claude-sonnet-5-5 | 2026-12-19
/// Writes the email as scanned together with whatever its links gave, in one transaction: a
/// recipe each when auto-importing, otherwise a candidate each. The email's disposition says
/// what happened. If the write fails, the pictures stored for it are removed.
async fn save_linked_recipes(
    state: &AppState,
    tenant: TenantId,
    message_id: &str,
    subject: &str,
    sender: &str,
    linked: Vec<LinkedRecipe>,
    auto_import: bool,
) -> Result<(), MessageError> {
    let outcome = async {
        let mut transaction = state.pool.begin().await?;
        let how = if linked.is_empty() { "no_recipe" } else { disposition(auto_import) };
        let scanned_id = insert_scanned_email(&mut transaction, tenant, message_id, subject, sender, how).await?;
        let mut recipe_ids = Vec::new();
        for recipe in &linked {
            if auto_import {
                let mut new =
                    new_recipe(recipe.extracted.clone(), Some(recipe.final_url.clone()), "email", sources::originator_from_sender(sender));
                match &recipe.stored {
                    Some(stored) => {
                        new.image_key = Some(stored.image_key.clone());
                        new.thumbnail_key = Some(stored.thumbnail_key.clone());
                    }
                    None => new.image_url = recipe.og_image_url.clone(),
                }
                recipe_ids.push(RecipeRepository::create_in(&mut transaction, tenant, &new, &[]).await?);
            } else {
                insert_candidate(&mut transaction, tenant, scanned_id, subject, sender, &recipe.extracted).await?;
            }
        }
        transaction.commit().await?;
        Ok::<Vec<i32>, sqlx::Error>(recipe_ids)
    }
    .await;
    match outcome {
        Ok(recipe_ids) => {
            auto_tag::spawn(state, tenant, recipe_ids.clone());
            for (recipe, recipe_id) in linked.iter().zip(recipe_ids) {
                if let Some(stored) = &recipe.stored {
                    state.storage.tag_with_recipe_id(&[&stored.image_key, &stored.thumbnail_key], recipe_id).await;
                }
                recipe_photos::save_from_source(state, tenant, recipe_id, &recipe.extracted.photos).await;
            }
            Ok(())
        }
        Err(error) => {
            for stored in linked.iter().filter_map(|recipe| recipe.stored.as_ref()) {
                if let Err(cleanup) = state.storage.delete(&[&stored.image_key, &stored.thumbnail_key]).await {
                    tracing::warn!("Could not remove an unsaved image {}: {cleanup}", stored.image_key);
                }
            }
            Err(error.into())
        }
    }
}

// ai: claude-sonnet-5-5 | 2026-12-19
/// Every route, all behind sign-in except the OAuth callback.
pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/email/auth/status", get(auth_status))
        .route("/email/auth/connect", get(auth_connect))
        .route(CALLBACK_PATH, get(auth_callback))
        .route("/email/auth", delete(auth_disconnect))
        .route("/email/scan", post(start_scan))
        .route("/email/scan/status", get(scan_status))
        .route("/email/scan/report", get(scan_report))
        .route("/email/folders", get(folder_list))
        .route("/email/senders", get(crate::email_senders::list_recent).post(crate::email_senders::read_senders))
        .route("/email/settings", get(get_settings).patch(update_settings))
        .route("/email/admin/reset-scan-history", delete(reset_scan_history))
        .route("/email/candidates", get(list_candidates))
        .route("/email/candidates/{candidate_id}/import", post(import_candidate))
        .route("/email/candidates/{candidate_id}", delete(discard_candidate))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Instant;

    use axum::Router;
    use axum::http::Method;
    use axum::http::header::LOCATION;
    use axum::response::Html;
    use axum::routing::get as get_route;
    use image::ImageFormat;
    use serde_json::json;

    use super::*;
    use crate::gmail::fake::{FakeGmail, fake_gmail, message, part, scratch_token_path};
    use crate::google_oauth::fake::{FakeGoogle, fake_google};
    use crate::page_fetcher::PageFetcher;
    use crate::test_support::{
        Seen, SignedIn, TestDatabase, TestStorage, claude_at, encoded_image, fake_api, get, send, send_raw, serve, unreachable_storage,
    };

    // ai: claude-sonnet-5-5 | 2026-12-20
    #[test]
    fn the_ingredients_key_ignores_case_punctuation_and_spacing_and_is_empty_without_ingredients() {
        use super::ingredients_key;
        assert_eq!(ingredients_key(Some("Flour,\nEGGS.")), "flour eggs");
        assert_eq!(ingredients_key(Some("  1 cup flour\r\n\r\n- 2 eggs  ")), "1 cup flour 2 eggs");
        assert_eq!(ingredients_key(Some("flour eggs")), ingredients_key(Some("Flour\nEggs")));
        assert_ne!(ingredients_key(Some("flour\nmilk")), ingredients_key(Some("flour\neggs")));
        assert_eq!(
            (ingredients_key(Some("")), ingredients_key(Some(" ,. ")), ingredients_key(None)),
            (String::new(), String::new(), String::new())
        );
    }

    // ai: claude-sonnet-5-5 | 2026-12-20
    /// A candidate in the review queue (or, with another `status`, one already dealt with).
    async fn candidate(db: &TestDatabase, tenant_id: i32, message_id: &str, title: &str, ingredients: &str, status: &str) {
        let mut connection = db.pool.acquire().await.unwrap();
        let scanned_email_id =
            insert_scanned_email(&mut connection, TenantId(tenant_id), message_id, "Subject", "cook@example.com", "candidate")
                .await
                .unwrap();
        sqlx::query(
            "INSERT INTO email_recipe_candidates (tenant_id, scanned_email_id, title, ingredients, status, created_at) \
             VALUES ($1, $2, $3, $4, $5, now() AT TIME ZONE 'UTC')",
        )
        .bind(tenant_id)
        .bind(scanned_email_id)
        .bind(title)
        .bind(ingredients)
        .bind(status)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    // ai: claude-sonnet-5-6 | 2026-12-29
    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see the README)"]
    async fn another_household_cannot_use_the_gmail_connection() {
        let world = world("other-household", vec![]).await;
        let joneses = world.db.signed_in("joneses", true).await;
        let as_joneses =
            |method: Method, path: &'static str, body: Option<Value>| send(&world.app, method, path, Some(&joneses.token), None, body);

        for (method, path, body) in [
            (Method::GET, "/email/auth/connect", None),
            (Method::DELETE, "/email/auth", None),
            (Method::GET, "/email/folders", None),
            (Method::GET, "/email/senders", None),
            (Method::POST, "/email/senders", Some(json!({"ids": []}))),
            (Method::POST, "/email/scan", None),
        ] {
            assert_eq!(as_joneses(method, path, body).await.0, StatusCode::FORBIDDEN, "{path}");
        }
        assert_eq!(as_joneses(Method::GET, "/email/auth/status", None).await.1, json!({"authenticated": false, "available": false}));
        assert_eq!(world.call(Method::GET, "/email/auth/status").await.1, json!({"authenticated": true, "available": true}));
        assert!(world.token_path.exists(), "the refused disconnect left the token alone");
    }

    // ai: claude-sonnet-5-6 | 2026-12-29
    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see the README)"]
    async fn recent_mail_is_listed_and_then_its_senders_are_read_in_batches() {
        let world = world("senders", vec![]).await;
        world.mail("a1", "One", "<p>Hello</p>");
        world.mail("a2", "Two", "<p>Hello</p>");
        world.mail("a3", "Three", "<p>Hello</p>");
        world.gmail.mailbox.lock().unwrap().inbox = ["a1", "a2", "a3"].map(str::to_owned).to_vec();
        let read = |ids: Value| send(&world.app, Method::POST, "/email/senders", Some(&world.me.token), None, Some(json!({"ids": ids})));

        let (status, listed) = world.call(Method::GET, "/email/senders").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(listed, json!({"days": 30, "truncated": false, "ids": ["a1", "a2", "a3"]}));

        let (status, senders) = read(listed["ids"].clone()).await;
        assert_eq!(status, StatusCode::OK);
        // ai: claude-sonnet-5-6 | 2026-12-31
        let domain = json!({"domain": "news.example.com", "messages": 3, "names": ["Chef"],
            "senders": [{"address": "chef@news.example.com", "names": ["Chef"], "messages": 3}]});
        assert_eq!(senders, json!({"unread": 0, "domains": [domain]}));

        assert_eq!(read(json!(["../labels"])).await.0, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(read(json!(vec!["a1"; 201])).await.0, StatusCode::UNPROCESSABLE_ENTITY);
    }

    // ai: claude-sonnet-5-6 | 2027-01-01
    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see the README)"]
    async fn a_sender_once_read_is_not_asked_for_again_and_is_forgotten_with_its_mail() {
        let world = world("senders-kept", vec![]).await;
        world.mail("a1", "One", "<p>Hello</p>");
        world.mail("a2", "Two", "<p>Hello</p>");
        world.gmail.mailbox.lock().unwrap().inbox = ["a1", "a2"].map(str::to_owned).to_vec();
        let joneses = world.db.household("joneses").await;
        sqlx::query("INSERT INTO email_sender_headers VALUES ($1, 'a1', 'Theirs <them@other.example.com>')")
            .bind(joneses)
            .execute(&world.db.pool)
            .await
            .unwrap();
        let read = |ids: Value| send(&world.app, Method::POST, "/email/senders", Some(&world.me.token), None, Some(json!({"ids": ids})));

        let first = read(json!(["a1", "a2"])).await.1;
        assert_eq!((&first["unread"], &first["domains"][0]["domain"]), (&json!(0), &json!("news.example.com")), "not theirs");
        // Gmail can no longer answer for either, so a second answer can only come from what was kept.
        world.gmail.mailbox.lock().unwrap().messages.clear();
        assert_eq!(read(json!(["a1", "a2"])).await.1, first);

        world.mail("a3", "Three", "<p>Hello</p>");
        let with_new = read(json!(["a3", "a1", "a2"])).await.1;
        assert_eq!((&with_new["unread"], &with_new["domains"][0]["messages"]), (&json!(0), &json!(3)));

        world.gmail.mailbox.lock().unwrap().inbox = vec!["a3".to_owned()];
        world.call(Method::GET, "/email/senders").await;
        let kept: Vec<(String, String)> = sqlx::query_as(
            "SELECT snd_gmail_message_id, snd_from_header FROM email_sender_headers ORDER BY tenant_id = $1, snd_gmail_message_id",
        )
        .bind(joneses)
        .fetch_all(&world.db.pool)
        .await
        .unwrap();
        let ids: Vec<&str> = kept.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, ["a3", "a1"], "ours that left the listing are gone; the other household's stays");
    }

    // ai: claude-sonnet-5-6 | 2026-12-29
    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see the README)"]
    async fn many_never_senders_are_listed_and_taken_away_instead_of_filling_the_search() {
        let world = world("many-never", vec![claude_says(NO_RECIPE)]).await;
        world.mail("kept", "Kept", "<p>Hello</p>");
        world.mail("ruled-out", "Ruled out", "<p>Hello</p>");
        let rules: Vec<Value> = (0..120).map(|index| json!({"pattern": format!("sender{index}.example.com"), "mode": "never"})).collect();
        let first: Vec<String> = (0..25).map(|index| format!("sender{index}.example.com")).collect();
        world.gmail.mailbox.lock().unwrap().by_query.insert(format!("from:({})", first.join(" OR ")), vec!["ruled-out".to_owned()]);
        let (status, _) = world.patch_settings(json!({"sender_rules": rules})).await;
        assert_eq!(status, StatusCode::OK);

        world.scan().await;

        assert_eq!(world.claude_seen.lock().unwrap().len(), 1, "only the message not ruled out is read");
        let mailbox = world.gmail.mailbox.lock().unwrap();
        assert!(mailbox.requests.iter().all(|(_, query, _)| query.get("q").is_none_or(|search| search.len() < 1500)));
    }

    // ai: claude-sonnet-5-5 | 2026-12-20
    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see the README)"]
    async fn a_known_recipe_is_found_by_its_ingredients_in_the_book_or_the_review_queue_but_never_across_households() {
        let db = TestDatabase::fresh().await;
        let smiths = db.household("smiths").await;
        let joneses = db.household("joneses").await;
        db.recipe(smiths, "Grandma's Pancakes", Some("1 cup Flour,\r\n2 EGGS.\n- 1 cup milk"), &[]).await;
        db.recipe(smiths, "No Ingredients Recipe", None, &[]).await;
        candidate(&db, smiths, "m1", "Queued Soup", "1 Onion;\n2 cups stock", "pending").await;
        candidate(&db, smiths, "m2", "Thrown Away Stew", "3 carrots\n4 potatoes", "discarded").await;
        db.recipe(joneses, "Jones Cake", Some("2 cups sugar\n1 cup butter"), &[]).await;
        let find = |tenant: i32, ingredients: &str| {
            let pool = db.pool.clone();
            let key = ingredients_key(Some(ingredients));
            async move { known_recipe_with_ingredients(&pool, TenantId(tenant), &key).await.unwrap() }
        };

        // The Rust key and the SQL expression agree, whatever the case, punctuation or line breaks.
        assert_eq!(find(smiths, "1 cup flour 2 eggs 1 cup milk").await.as_deref(), Some("Grandma's Pancakes"));
        assert_eq!(find(smiths, "1 CUP FLOUR\n2 eggs\n1 cup milk!").await.as_deref(), Some("Grandma's Pancakes"));
        // A candidate still waiting for review counts; one already discarded does not.
        assert_eq!(find(smiths, "1 onion\n2 cups stock").await.as_deref(), Some("Queued Soup"));
        assert_eq!(find(smiths, "3 carrots 4 potatoes").await, None);
        // A list that is only part of a stored one is a different recipe.
        assert_eq!(find(smiths, "1 cup flour 2 eggs").await, None);
        // Only this household's recipes are searched.
        assert_eq!(find(smiths, "2 cups sugar\n1 cup butter").await, None);
        assert_eq!(find(joneses, "2 cups sugar\n1 cup butter").await.as_deref(), Some("Jones Cake"));
        // Nothing to compare is never a match, not even for the recipe stored without ingredients.
        assert_eq!(known_recipe_with_ingredients(&db.pool, TenantId(smiths), "").await.unwrap(), None);
    }

    fn claude_says(text: &str) -> (u16, Value) {
        (200, json!({"content": [{"type": "text", "text": text}], "stop_reason": "end_turn"}))
    }

    fn recipe_json(title: &str) -> String {
        crate::email_parser::recipe_reply(json!({"title": title})).to_string()
    }

    const NO_RECIPE: &str = r#"{"has_recipe": false}"#;

    struct World {
        db: TestDatabase,
        app: Router,
        state: AppState,
        gmail: FakeGmail,
        google: FakeGoogle,
        claude_seen: Seen,
        token_path: PathBuf,
        me: SignedIn,
        site: String,
    }

    /// The recipe pages and picture a newsletter can link to.
    fn website() -> Router {
        let page = |name: &str, with_jsonld: bool, with_image: bool| {
            let jsonld = if with_jsonld {
                format!(
                    r#"<script type="application/ld+json">{{"@type":"Recipe","name":"{name}",
                    "recipeIngredient":["1 onion","2 cups stock"],"recipeInstructions":["Chop.","Simmer."]}}</script>"#
                )
            } else {
                String::new()
            };
            let og = if with_image { r#"<meta property="og:image" content="/hero.jpg">"# } else { "" };
            Html(format!("<html><head><title>{name}</title>{og}{jsonld}</head><body><h1>{name}</h1><p>Some words.</p></body></html>"))
        };
        let soup = page("Linked Soup", true, true);
        let plain = page("Plain Page", false, false);
        Router::new()
            .route("/recipes/soup", get_route(move || async move { soup }))
            .route("/recipes/plain", get_route(move || async move { plain }))
            .route("/recipes/empty", get_route(|| async { Html("<html><body><p>Nothing here.</p></body></html>") }))
            .route(
                "/hero.jpg",
                get_route(|| async { ([(axum::http::header::CONTENT_TYPE, "image/jpeg")], encoded_image(800, 600, ImageFormat::Jpeg)) }),
            )
    }

    fn an_hour_from_now() -> String {
        (Utc::now() + chrono::Duration::hours(1)).format("%Y-%m-%dT%H:%M:%SZ").to_string()
    }

    /// A household signed in, a connected Gmail, and the real router wired to fakes. `replies`
    /// are what Claude answers, in order; `storage` is where pictures go.
    async fn world_with(name: &str, replies: Vec<(u16, Value)>, storage: crate::storage::Storage) -> World {
        let db = TestDatabase::fresh().await;
        let gmail = fake_gmail().await;
        let google = fake_google().await;
        let token_path = scratch_token_path(name);
        gmail.write_token(&token_path, Some(&an_hour_from_now_text()), Some("saved-access-token"));
        let (claude_url, claude_seen) = fake_api(replies).await;
        let site_port = serve(website()).await;
        let fetcher = PageFetcher::for_tests(&[site_port], 5 * 1024 * 1024);
        let mut state = AppState::for_tests(db.pool.clone(), storage, claude_at(&claude_url), fetcher);
        let mut config = (*state.config).clone();
        config.email_scan = gmail.config(&token_path);
        config.auth.google_credentials_file = google.credentials_file(&format!("{name}.json"));
        config.auth.default_tenant_slug = "smiths".to_owned();
        state.config = Arc::new(config);
        state.google = google.oauth();
        let me = db.signed_in("smiths", true).await;
        World {
            app: crate::app::router(state.clone()),
            state,
            db,
            gmail,
            google,
            claude_seen,
            token_path,
            me,
            site: format!("http://127.0.0.1:{site_port}"),
        }
    }

    fn an_hour_from_now_text() -> String {
        an_hour_from_now()
    }

    async fn world(name: &str, replies: Vec<(u16, Value)>) -> World {
        world_with(name, replies, unreachable_storage()).await
    }

    impl World {
        /// Puts a message in the Gmail label `Cooking` (id `L0`), after the ones already there.
        fn mail(&self, id: &str, subject: &str, html: &str) {
            let mut mailbox = self.gmail.mailbox.lock().unwrap();
            if mailbox.labels.is_empty() {
                mailbox.labels.push(("L0".to_owned(), "Cooking".to_owned()));
            }
            mailbox.messages.insert(id.to_owned(), message(subject, "Chef <chef@news.example.com>", vec![part("text/html", html)]));
            mailbox.by_label.entry("L0".to_owned()).or_default().push(id.to_owned());
        }

        async fn call(&self, method: Method, path: &str) -> (StatusCode, Value) {
            send(&self.app, method, path, Some(&self.me.token), None, None).await
        }

        async fn patch_settings(&self, body: Value) -> (StatusCode, Value) {
            send(&self.app, Method::PATCH, "/email/settings", Some(&self.me.token), None, Some(body)).await
        }

        /// Runs a scan to the end and returns its final status.
        async fn scan(&self) -> Value {
            let (status, body) = self.call(Method::POST, "/email/scan").await;
            assert_eq!((status, body), (StatusCode::ACCEPTED, json!({"status": "started"})));
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                let (_, status) = self.call(Method::GET, "/email/scan/status").await;
                if status["running"] == false {
                    return status;
                }
                assert!(Instant::now() < deadline, "the scan did not finish: {status}");
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }

        /// `SELECT count(*)`; the table names are literals in this module.
        async fn count(&self, table: &str) -> i64 {
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}"))).fetch_one(&self.db.pool).await.unwrap()
        }

        fn claude_calls(&self) -> usize {
            self.claude_seen.lock().unwrap().len()
        }
    }

    // ── Connecting Gmail ──

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see the README)"]
    async fn the_connection_status_follows_the_saved_token_and_disconnecting_forgets_it() {
        let world = world("status", vec![]).await;
        assert_eq!(world.call(Method::GET, "/email/auth/status").await.1, json!({"authenticated": true, "available": true}));

        assert_eq!(world.call(Method::DELETE, "/email/auth").await, (StatusCode::OK, json!({"status": "disconnected"})));
        assert_eq!(world.call(Method::DELETE, "/email/auth").await.0, StatusCode::OK, "forgetting twice is fine");

        assert_eq!(world.call(Method::GET, "/email/auth/status").await.1, json!({"authenticated": false, "available": true}));
        assert_eq!(get(&world.app, "/email/auth/status", None).await.0, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see the README)"]
    async fn connecting_sends_the_user_to_google_for_read_only_offline_access_on_the_bound_port() {
        let world = world("connect", vec![]).await;

        let (status, body) = world.call(Method::GET, "/email/auth/connect").await;

        assert_eq!(status, StatusCode::OK);
        let url = reqwest::Url::parse(body["auth_url"].as_str().unwrap()).unwrap();
        let query: HashMap<String, String> = url.query_pairs().into_owned().collect();
        assert_eq!(query["scope"], "https://www.googleapis.com/auth/gmail.readonly");
        assert_eq!(query["redirect_uri"], "http://localhost:8001/email/auth/callback");
        assert_eq!(query["access_type"], "offline");
        assert_eq!(query["prompt"], "consent");
        assert_eq!(query["include_granted_scopes"], "true");
        assert_eq!(query["code_challenge_method"], "S256");
        assert_eq!(query["client_id"], crate::google_oauth::fake::CLIENT_ID);
        assert!(query.contains_key("state") && query.contains_key("code_challenge"));
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see the README)"]
    async fn connecting_without_google_credentials_is_a_400_that_says_where_to_put_them() {
        let mut world = world("noclient", vec![]).await;
        let mut config = (*world.state.config).clone();
        config.auth.google_credentials_file = PathBuf::from("nowhere/google_credentials.json");
        world.state.config = Arc::new(config);
        world.app = crate::app::router(world.state.clone());

        let (status, body) = world.call(Method::GET, "/email/auth/connect").await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body["detail"].as_str().unwrap().contains("google_credentials.json not found"), "{body}");
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see the README)"]
    async fn a_web_client_connects_gmail_only_from_the_browser_that_asked() {
        use tower::ServiceExt;
        let mut world = world("webclient", vec![]).await;
        std::fs::remove_file(&world.token_path).unwrap();
        let mut config = (*world.state.config).clone();
        config.auth.google_credentials_file = world.google.web_credentials_file("webclient_web.json");
        world.state.config = Arc::new(config);
        world.app = crate::app::router(world.state.clone());
        let oauth_state = pending_state(&world).await;
        let path = format!("/email/auth/callback?code=the-code&state={oauth_state}");

        let (_, location) = callback(&world, &format!("?code=the-code&state={oauth_state}")).await;
        assert!(location.ends_with("email_auth=error"), "{location}");
        assert!(!world.token_path.exists());

        let request = axum::http::Request::builder()
            .uri(path)
            .header("cookie", format!("recipe_oauth_state={oauth_state}"))
            .body(axum::body::Body::empty())
            .unwrap();
        let response = world.app.clone().oneshot(request).await.unwrap();
        let location = response.headers().get(LOCATION).unwrap().to_str().unwrap();
        assert!(location.ends_with("email_auth=success"), "{location}");
        let form = world.google.forms.lock().unwrap().last().unwrap().clone();
        assert_eq!(form["redirect_uri"], "http://recipe-box.localhost/api/email/auth/callback");
    }

    async fn callback(world: &World, query: &str) -> (StatusCode, String) {
        let (status, headers, _) = send_raw(&world.app, Method::GET, &format!("/email/auth/callback{query}"), None, None, None).await;
        (status, headers.get(LOCATION).map(|value| value.to_str().unwrap().to_owned()).unwrap_or_default())
    }

    async fn pending_state(world: &World) -> String {
        let (_, body) = world.call(Method::GET, "/email/auth/connect").await;
        let url = reqwest::Url::parse(body["auth_url"].as_str().unwrap()).unwrap();
        url.query_pairs().find(|(name, _)| name == "state").unwrap().1.into_owned()
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see the README)"]
    async fn the_callback_saves_a_token_python_can_read_and_the_state_works_once() {
        let world = world("callback", vec![]).await;
        std::fs::remove_file(&world.token_path).unwrap();
        let oauth_state = pending_state(&world).await;

        // No cookie: it is the browser coming back from Google, which only has the state.
        let (status, location) = callback(&world, &format!("?code=the-code&state={oauth_state}")).await;

        assert_eq!((status, location.as_str()), (StatusCode::TEMPORARY_REDIRECT, "http://recipe-box.localhost/add?email_auth=success"));
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&world.token_path).unwrap()).unwrap();
        assert_eq!(saved["token"], "fake-access-token");
        assert_eq!(saved["refresh_token"], "fake-refresh-token");
        assert_eq!(saved["client_id"], crate::google_oauth::fake::CLIENT_ID);
        assert_eq!(saved["client_secret"], "test-secret");
        assert_eq!(saved["token_uri"], format!("{}/token", world.google.base));
        assert_eq!(saved["scopes"], json!(["https://www.googleapis.com/auth/gmail.readonly"]));
        assert!(saved["expiry"].as_str().unwrap().ends_with('Z'));
        let form = world.google.forms.lock().unwrap().last().unwrap().clone();
        assert_eq!(form["code"], "the-code");
        assert_eq!(form["redirect_uri"], "http://localhost:8001/email/auth/callback");
        assert!(form["code_verifier"].len() >= 43, "the PKCE verifier went with the code");
        assert_eq!(world.call(Method::GET, "/email/auth/status").await.1, json!({"authenticated": true, "available": true}));
        // The saved file is one the Gmail client opens.
        GmailClient::open(&world.state.config.email_scan).await.expect("the saved token opens");

        // Replaying the same state fails: it was spent.
        std::fs::remove_file(&world.token_path).unwrap();
        let (_, location) = callback(&world, &format!("?code=the-code&state={oauth_state}")).await;
        assert!(location.ends_with("email_auth=error"), "{location}");
        assert!(!world.token_path.exists());
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see the README)"]
    async fn a_refused_cancelled_or_forged_callback_goes_back_to_the_app_with_an_error_and_saves_nothing() {
        let world = world("badcallback", vec![]).await;
        std::fs::remove_file(&world.token_path).unwrap();
        let good_state = pending_state(&world).await;

        for query in [
            "?error=access_denied".to_owned(),
            format!("?error=access_denied&code=x&state={good_state}"),
            format!("?state={good_state}"),
            "?code=x&state=forged".to_owned(),
            "?code=x".to_owned(),
        ] {
            let (status, location) = callback(&world, &query).await;
            assert_eq!(status, StatusCode::TEMPORARY_REDIRECT, "{query}");
            assert_eq!(location, "http://recipe-box.localhost/add?email_auth=error", "{query}");
        }
        assert!(!world.token_path.exists());
    }

    // ── Settings ──

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see the README)"]
    async fn settings_start_at_the_servers_defaults_change_one_field_at_a_time_and_belong_to_the_household() {
        let world = world("settings", vec![]).await;
        let other = world.db.signed_in("joneses", true).await;
        let defaults = json!({"auto_import": true, "labels": ["Cooking"], "scan_inbox": false, "inbox_unread_only": true, "inbox_lookback_days": 30, "max_per_folder": 50, "ignored_labels": [], "sender_rules": []});
        assert_eq!(world.call(Method::GET, "/email/settings").await, (StatusCode::OK, defaults));

        let (status, saved) =
            world.patch_settings(json!({"labels": [" Dinner ", "Cooking/Italian"], "scan_inbox": true, "max_per_folder": 0})).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            saved,
            json!({"auto_import": true, "labels": ["Dinner", "Cooking/Italian"], "scan_inbox": true, "inbox_unread_only": true, "inbox_lookback_days": 30, "max_per_folder": 0, "ignored_labels": [], "sender_rules": []})
        );
        let (_, more) = world.patch_settings(json!({"auto_import": false, "inbox_lookback_days": 7, "inbox_unread_only": false})).await;
        assert_eq!(
            (&more["auto_import"], &more["inbox_lookback_days"], &more["scan_inbox"], &more["inbox_unread_only"]),
            (&json!(false), &json!(7), &json!(true), &json!(false))
        );
        let (_, theirs) = send(&world.app, Method::GET, "/email/settings", Some(&other.token), None, None).await;
        assert_eq!(theirs["auto_import"], true, "another household still has the defaults");
        let (_, blank) = world.patch_settings(json!({"labels": ["", "  "]})).await;
        assert_eq!(blank["labels"], json!(["Cooking"]), "no usable label falls back to Cooking");
        assert_eq!(world.patch_settings(json!({})).await.0, StatusCode::OK);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see the README)"]
    async fn settings_refuse_a_lookback_under_one_day_a_negative_cap_and_the_wrong_types_and_change_nothing() {
        let world = world("badsettings", vec![]).await;

        for body in
            [json!({"inbox_lookback_days": 0}), json!({"max_per_folder": -1}), json!({"labels": "Cooking"}), json!({"auto_import": "yes"})]
        {
            let (status, _) = world.patch_settings(body.clone()).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        }
        let (status, body) = world.patch_settings(json!({"scan_inbox": true, "inbox_lookback_days": 0})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["detail"][0]["loc"], json!(["body", "inbox_lookback_days"]));
        assert_eq!(world.call(Method::GET, "/email/settings").await.1["scan_inbox"], false, "the valid field was not applied either");
        assert_eq!(world.count("app_settings").await, 0);
    }

    // ── Folder choices and sender rules ──

    fn rules(list: Value) -> Value {
        json!({"sender_rules": list})
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see the README)"]
    async fn ignored_folders_and_sender_rules_are_saved_tidied_and_belong_to_the_household() {
        let world = world("rulesettings", vec![]).await;
        let other = world.db.signed_in("joneses", true).await;

        let (status, saved) = world
            .patch_settings(json!({
                "ignored_labels": [" Newsletters ", "", "Newsletters", "Cook, Eat"],
                "sender_rules": [
                    {"pattern": " @SeriousEats.com ", "mode": "always"},
                    {"pattern": "spam@promo.example.com", "mode": "never"},
                    {"pattern": "seriouseats.com", "mode": "never"},
                ],
            }))
            .await;

        assert_eq!(status, StatusCode::OK, "{saved}");
        assert_eq!(saved["ignored_labels"], json!(["Newsletters", "Cook, Eat"]), "tidied; a comma in a name is kept");
        assert_eq!(
            saved["sender_rules"],
            json!([{"pattern": "spam@promo.example.com", "mode": "never"}, {"pattern": "seriouseats.com", "mode": "never"}]),
            "one rule per sender, the last one sent wins"
        );
        assert_eq!(world.call(Method::GET, "/email/settings").await.1, saved, "and they were saved");
        let (_, theirs) = send(&world.app, Method::GET, "/email/settings", Some(&other.token), None, None).await;
        assert_eq!((&theirs["ignored_labels"], &theirs["sender_rules"]), (&json!([]), &json!([])));
        let (_, kept) = world.patch_settings(json!({"scan_inbox": true})).await;
        assert_eq!(kept["sender_rules"], saved["sender_rules"], "a request that leaves them out leaves them alone");
        let (_, cleared) = world.patch_settings(json!({"ignored_labels": [], "sender_rules": []})).await;
        assert_eq!((&cleared["ignored_labels"], &cleared["sender_rules"]), (&json!([]), &json!([])));
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see the README)"]
    async fn a_sender_rule_that_is_not_an_address_or_domain_is_refused_and_nothing_is_saved() {
        let world = world("badrules", vec![]).await;

        for body in [
            rules(json!([{"pattern": "not a domain", "mode": "always"}])),
            rules(json!([{"pattern": "a.com OR b.com", "mode": "never"}])),
            rules(json!([{"pattern": "", "mode": "never"}])),
            rules(json!([{"pattern": "a.com", "mode": "sometimes"}])),
            rules(json!([{"pattern": "a.com"}])),
            rules(json!("a.com")),
        ] {
            let (status, answer) = world.patch_settings(body.clone()).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {answer}");
        }
        let (status, answer) =
            world.patch_settings(json!({"scan_inbox": true, "sender_rules": [{"pattern": "bad pattern", "mode": "never"}]})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(answer["detail"][0]["loc"], json!(["body", "sender_rules"]));
        assert_eq!(world.count("app_settings").await, 0, "the valid field was not applied either");
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see the README)"]
    async fn a_list_that_was_saved_wrongly_reads_as_empty_instead_of_breaking_the_settings() {
        let world = world("brokenrules", vec![]).await;
        sqlx::query("INSERT INTO app_settings (tenant_id, key, value) VALUES ($1, $2, 'not json')")
            .bind(world.me.tenant_id)
            .bind(KEY_SENDER_RULES)
            .execute(&world.db.pool)
            .await
            .unwrap();

        let (status, settings) = world.call(Method::GET, "/email/settings").await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(settings["sender_rules"], json!([]));
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see the README)"]
    async fn the_folder_list_is_the_accounts_own_labels_and_needs_gmail_connected() {
        let world = world("folderlist", vec![]).await;
        std::fs::remove_file(&world.token_path).unwrap();
        let (status, body) = world.call(Method::GET, "/email/folders").await;
        assert_eq!((status, body["detail"].as_str()), (StatusCode::UNAUTHORIZED, Some("Not authenticated with Gmail.")));

        world.gmail.write_token(&world.token_path, Some(&an_hour_from_now_text()), Some("t"));
        world.gmail.mailbox.lock().unwrap().labels = vec![
            ("INBOX".to_owned(), "INBOX".to_owned()),
            ("Label_2".to_owned(), "Newsletters".to_owned()),
            ("Label_1".to_owned(), "Cooking".to_owned()),
        ];
        {
            let mut mailbox = world.gmail.mailbox.lock().unwrap();
            mailbox.by_label.insert("Label_1".to_owned(), vec!["a".to_owned(), "b".to_owned(), "c".to_owned()]);
            mailbox.broken_label_details.push("Label_2".to_owned());
        }
        let (status, body) = world.call(Method::GET, "/email/folders").await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!([{"id": "Label_1", "name": "Cooking", "messages": 3}, {"id": "Label_2", "name": "Newsletters", "messages": null}]),
            "each folder's message count; one Gmail won't count is null, not an error"
        );
    }

    /// Gmail labels `Cooking` (L0), `Cooking/Dessert` (L1) and `Newsletters` (L2), and mail in them.
    fn labelled_mailbox(world: &World) {
        let mut mailbox = world.gmail.mailbox.lock().unwrap();
        mailbox.labels = vec![
            ("L0".to_owned(), "Cooking".to_owned()),
            ("L1".to_owned(), "Cooking/Dessert".to_owned()),
            ("L2".to_owned(), "Newsletters".to_owned()),
        ];
        for id in ["a", "b", "c", "d", "e"] {
            mailbox.messages.insert(id.to_owned(), message(id, "x@y.com", vec![part("text/plain", "hello")]));
        }
        mailbox.by_label.insert("L0".to_owned(), vec!["a".to_owned(), "b".to_owned()]);
        mailbox.by_label.insert("L1".to_owned(), vec!["c".to_owned()]);
        mailbox.by_label.insert("L2".to_owned(), vec!["b".to_owned(), "d".to_owned()]);
    }

    /// The subjects of the last scan's report, in order.
    async fn scanned_subjects(world: &World) -> Vec<String> {
        let (_, report) = world.call(Method::GET, "/email/scan/report").await;
        report["entries"].as_array().unwrap().iter().map(|entry| entry["subject"].as_str().unwrap().to_owned()).collect()
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see the README)"]
    async fn an_ignored_folder_and_its_sublabels_are_not_scanned_even_for_mail_that_is_also_in_a_scanned_folder() {
        let world = world("ignorelabels", vec![claude_says(NO_RECIPE), claude_says(NO_RECIPE)]).await;
        labelled_mailbox(&world);
        // Cooking and Newsletters are scanned; Cooking/Dessert is ignored, and so is whatever
        // else carries Newsletters, so b (in Cooking and Newsletters) is not read.
        world.patch_settings(json!({"labels": ["Cooking", "Newsletters"], "ignored_labels": ["Cooking/Dessert", "Newsletters"]})).await;

        let status = world.scan().await;

        assert_eq!(scanned_subjects(&world).await, ["a"], "{status}");
        assert_eq!(world.claude_calls(), 1, "c (in the ignored sublabel) and b and d (in the ignored Newsletters) were not read");
    }

    // ai: claude-sonnet-5-5 | 2026-12-19
    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see the README)"]
    async fn the_nearest_folder_choice_decides_so_a_subfolder_can_be_left_out_and_a_deeper_one_put_back() {
        let world = world("nearestchoice", vec![claude_says(NO_RECIPE), claude_says(NO_RECIPE), claude_says(NO_RECIPE)]).await;
        {
            let mut mailbox = world.gmail.mailbox.lock().unwrap();
            mailbox.labels = vec![
                ("L0".to_owned(), "Cooking".to_owned()),
                ("L1".to_owned(), "Cooking/Old".to_owned()),
                ("L2".to_owned(), "Cooking/Old/Keep".to_owned()),
                ("L3".to_owned(), "Cooking/Italian".to_owned()),
                ("L4".to_owned(), "Work".to_owned()),
            ];
            for id in ["a", "b", "c", "d", "e", "f"] {
                mailbox.messages.insert(id.to_owned(), message(id, "x@y.com", vec![part("text/plain", "hello")]));
            }
            mailbox.by_label.insert("L0".to_owned(), vec!["a".to_owned()]);
            mailbox.by_label.insert("L1".to_owned(), vec!["b".to_owned(), "e".to_owned()]);
            mailbox.by_label.insert("L2".to_owned(), vec!["c".to_owned(), "e".to_owned()]);
            mailbox.by_label.insert("L3".to_owned(), vec!["d".to_owned()]);
            mailbox.by_label.insert("L4".to_owned(), vec!["f".to_owned()]);
        }
        // Scan Cooking; take Cooking/Old out of it; put Cooking/Old/Keep back. Work is not chosen.
        world.patch_settings(json!({"labels": ["Cooking", "Cooking/Old/Keep"], "ignored_labels": ["Cooking/Old"]})).await;

        let status = world.scan().await;

        assert_eq!(
            scanned_subjects(&world).await,
            ["a", "d", "c"],
            "Cooking, its other sublabel, and the folder put back; not b (in the one taken out), not f (Work). {status}"
        );
        assert_eq!(world.claude_calls(), 3, "e is in the folder put back but also in the one taken out, so it is held back too");
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see the README)"]
    async fn a_scan_that_cannot_read_the_ignored_folders_scans_nothing() {
        let world = world("ignorefails", vec![]).await;
        labelled_mailbox(&world);
        world.patch_settings(json!({"labels": ["Cooking"], "ignored_labels": ["Newsletters"]})).await;
        world.gmail.mailbox.lock().unwrap().broken_listings.push("L2".to_owned());

        let status = world.scan().await;

        assert_eq!(scanned_subjects(&world).await, Vec::<String>::new());
        assert_eq!(world.claude_calls(), 0, "mail the user said to ignore must not be read just because the list failed");
        assert_eq!(status["errors"], json!(["Could not read your Gmail folders, so nothing was scanned."]));
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see the README)"]
    async fn an_always_sender_is_scanned_from_the_whole_mailbox_and_never_senders_are_left_out_of_every_search() {
        let world = world("senderrules", vec![claude_says(NO_RECIPE); 5]).await;
        labelled_mailbox(&world);
        {
            let mut mailbox = world.gmail.mailbox.lock().unwrap();
            for id in ["s1", "s2"] {
                mailbox.messages.insert(id.to_owned(), message(id, "Serious Eats <hi@seriouseats.com>", vec![part("text/plain", "hello")]));
            }
            mailbox.by_query.insert(
                "from:seriouseats.com -from:(promo.example.com)".to_owned(),
                vec!["s1".to_owned(), "s2".to_owned(), "a".to_owned()],
            );
        }
        world
            .patch_settings(rules(
                json!([{"pattern": "seriouseats.com", "mode": "always"}, {"pattern": "promo.example.com", "mode": "never"}]),
            ))
            .await;
        world.patch_settings(json!({"labels": ["Cooking"], "scan_inbox": false})).await;

        let status = world.scan().await;

        // Cooking's a and b, its sublabel's c, then the sender's s1 and s2 (a is already queued).
        assert_eq!(scanned_subjects(&world).await, ["a", "b", "c", "s1", "s2"], "{status}");
        let (_, report) = world.call(Method::GET, "/email/scan/report").await;
        let folders: Vec<&str> = report["entries"].as_array().unwrap().iter().map(|entry| entry["folder"].as_str().unwrap()).collect();
        assert_eq!(
            folders,
            ["Cooking, From seriouseats.com", "Cooking", "Cooking/Dessert", "From seriouseats.com", "From seriouseats.com"]
        );
        let requests = world.gmail.mailbox.lock().unwrap().requests.clone();
        let searches: Vec<String> =
            requests.iter().filter_map(|(path, query, _)| (path == "messages").then(|| query.get("q").cloned()).flatten()).collect();
        assert!(searches.contains(&"-from:(promo.example.com)".to_owned()), "the label listing leaves the never sender out: {searches:?}");
        assert!(
            searches.contains(&"from:seriouseats.com -from:(promo.example.com)".to_owned()),
            "and so does the sender listing: {searches:?}"
        );
    }

    // ── Scanning ──

    const INLINE_RECIPE: &str = r#"<p>Pancakes!</p><img src="https://img.example.com/hero.jpg" width="600" height="400" alt="Pancakes">
        <p>Ingredients: flour, eggs.</p><p>Mix and cook.</p>"#;

    fn newsletter_linking(site: &str, path: &str) -> String {
        format!(r#"<p>This week's pick</p><a href="{site}{path}">Get the recipe</a>"#)
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see the README)"]
    async fn a_scan_saves_recipes_from_the_text_and_from_links_remembers_what_it_read_and_reports_each_email() {
        let world = world("scan", vec![claude_says(&recipe_json("Pancakes")), claude_says(NO_RECIPE), claude_says(NO_RECIPE)]).await;
        world.mail("m1", "Weekend brunch", INLINE_RECIPE);
        world.mail("m2", "This week", &newsletter_linking(&world.site, "/recipes/soup"));
        world.mail("m3", "50% off", "<p>Sale!</p>");

        let status = world.scan().await;

        assert_eq!(
            (
                status["total"].as_i64(),
                status["processed"].as_i64(),
                status["imported"].as_i64(),
                status["no_recipe"].as_i64(),
                status["already_scanned"].as_i64()
            ),
            (Some(3), Some(3), Some(2), Some(1), Some(0))
        );
        assert_eq!(status["errors"], json!([]));
        assert!(status["started_at"].as_str().unwrap().ends_with("+00:00"));
        assert!(status["last_completed"].is_string() && status["current_folder"].is_null());

        // The recipe in the text, with its picture offered for the user to pick.
        let (title, source_type, source_url, pending): (String, String, Option<String>, bool) =
            sqlx::query_as("SELECT title, source_type, source_url, image_pending FROM recipes WHERE title = 'Pancakes'")
                .fetch_one(&world.db.pool)
                .await
                .unwrap();
        assert_eq!((title.as_str(), source_type.as_str(), source_url, pending), ("Pancakes", "email", None, true));
        let originators: Vec<Option<String>> =
            sqlx::query_scalar("SELECT source_originator FROM recipes WHERE title IN ('Pancakes', 'Linked Soup') ORDER BY title")
                .fetch_all(&world.db.pool)
                .await
                .unwrap();
        assert_eq!(
            originators,
            [Some("Chef".to_owned()), Some("Chef".to_owned())],
            "the sender's name, for a recipe in the text and one from a link"
        );
        let candidates: Vec<(String, i32, i32, Option<String>)> =
            sqlx::query_as("SELECT image_url, score, rank, sender_domain FROM recipe_image_candidates ORDER BY rank")
                .fetch_all(&world.db.pool)
                .await
                .unwrap();
        assert_eq!(
            candidates,
            [("https://img.example.com/hero.jpg".to_owned(), 30 + 30 + 18 + 12, 0, Some("news.example.com".to_owned()))]
        );
        // The recipe from the linked page: JSON-LD, so Claude wasn't asked, saved under its final address.
        let linked: (String, String, Option<String>, Option<String>) =
            sqlx::query_as("SELECT title, source_type, source_url, image_url FROM recipes WHERE title = 'Linked Soup'")
                .fetch_one(&world.db.pool)
                .await
                .unwrap();
        assert_eq!(linked.2.as_deref(), Some(format!("{}/recipes/soup", world.site).as_str()));
        assert_eq!(
            linked.3.as_deref(),
            Some(format!("{}/hero.jpg", world.site).as_str()),
            "storage was down, so the page's picture is linked"
        );
        assert_eq!(world.count("recipes").await, 2);
        let scanned: Vec<(String, String)> =
            sqlx::query_as("SELECT gmail_message_id, disposition FROM scanned_emails ORDER BY gmail_message_id")
                .fetch_all(&world.db.pool)
                .await
                .unwrap();
        assert_eq!(
            scanned,
            [("m1".to_owned(), "imported".to_owned()), ("m2".to_owned(), "imported".to_owned()), ("m3".to_owned(), "no_recipe".to_owned())]
        );
        assert_eq!(world.claude_calls(), 3, "one call per email, none for the linked page's JSON-LD");

        let (_, report) = world.call(Method::GET, "/email/scan/report").await;
        assert_eq!(
            (report["total_processed"].as_i64(), report["imported"].as_i64(), report["no_recipe"].as_i64(), report["error_count"].as_i64()),
            (Some(3), Some(2), Some(1), Some(0))
        );
        let entries = report["entries"].as_array().unwrap();
        assert_eq!(
            entries[0],
            json!({"sender": "Chef <chef@news.example.com>", "subject": "Weekend brunch", "folder": "Cooking", "result": "imported", "title": "Pancakes", "reason": null})
        );
        assert_eq!(entries[1]["title"], "1 recipe via links: Linked Soup");
        assert_eq!(entries[2]["result"], "no_recipe");
        assert_eq!(entries[2]["reason"], "No recipe content detected");

        // A second scan has nothing new: no reads of the messages, no Claude calls.
        let again = world.scan().await;
        assert_eq!((again["total"].as_i64(), again["already_scanned"].as_i64(), again["processed"].as_i64()), (Some(0), Some(3), Some(0)));
        assert_eq!(world.claude_calls(), 3);
        assert!(again["last_completed"].is_string());
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see the README)"]
    async fn without_auto_import_recipes_wait_as_candidates_until_the_user_keeps_or_discards_them() {
        let world = world("candidates", vec![claude_says(&recipe_json("Pancakes")), claude_says(NO_RECIPE)]).await;
        world.mail("m1", "Weekend brunch", INLINE_RECIPE);
        world.mail("m2", "This week", &newsletter_linking(&world.site, "/recipes/soup"));
        world.patch_settings(json!({"auto_import": false})).await;

        let status = world.scan().await;

        assert_eq!(status["imported"], 2, "queued candidates count as found");
        assert_eq!(world.count("recipes").await, 0);
        let (code, listed) = world.call(Method::GET, "/email/candidates").await;
        assert_eq!(code, StatusCode::OK);
        let listed = listed.as_array().unwrap();
        assert_eq!(listed.iter().map(|c| c["title"].as_str().unwrap()).collect::<Vec<_>>(), ["Linked Soup", "Pancakes"], "newest first");
        assert_eq!(listed[1]["source_subject"], "Weekend brunch");
        assert_eq!(listed[1]["source_sender"], "Chef <chef@news.example.com>");
        assert_eq!(listed[1]["ingredients"], "flour\neggs");
        assert!(listed[1]["created_at"].is_string());
        let pancakes = listed[1]["id"].as_i64().unwrap();
        let soup = listed[0]["id"].as_i64().unwrap();
        let dispositions: Vec<String> =
            sqlx::query_scalar("SELECT disposition FROM scanned_emails ORDER BY gmail_message_id").fetch_all(&world.db.pool).await.unwrap();
        assert_eq!(dispositions, ["candidate", "candidate"]);

        let (code, recipe) = world.call(Method::POST, &format!("/email/candidates/{pancakes}/import")).await;
        assert_eq!(code, StatusCode::CREATED, "{recipe}");
        assert_eq!(
            (recipe["title"].as_str(), recipe["source_type"].as_str(), recipe["image_pending"].as_bool()),
            (Some("Pancakes"), Some("email"), Some(true))
        );
        assert_eq!(recipe["source_originator"], "Chef", "a candidate imported later still names who sent it");
        assert_eq!(recipe["ingredients"], "flour\neggs");
        // The picture candidates came from the email, read from Gmail again.
        let offered: Vec<String> =
            sqlx::query_scalar("SELECT image_url FROM recipe_image_candidates").fetch_all(&world.db.pool).await.unwrap();
        assert_eq!(offered, ["https://img.example.com/hero.jpg"]);
        let (kept_status, recipe_id): (String, Option<i32>) =
            sqlx::query_as("SELECT status, recipe_id FROM email_recipe_candidates WHERE id = $1")
                .bind(pancakes as i32)
                .fetch_one(&world.db.pool)
                .await
                .unwrap();
        assert_eq!((kept_status.as_str(), recipe_id), ("imported", Some(recipe["id"].as_i64().unwrap() as i32)));
        assert_eq!(
            world.call(Method::POST, &format!("/email/candidates/{pancakes}/import")).await,
            (StatusCode::CONFLICT, json!({"detail": "Candidate already imported."}))
        );
        assert_eq!(world.count("recipes").await, 1, "the second click made no second recipe");

        assert_eq!(world.call(Method::DELETE, &format!("/email/candidates/{soup}")).await.0, StatusCode::NO_CONTENT);
        assert_eq!(
            world.call(Method::POST, &format!("/email/candidates/{soup}/import")).await,
            (StatusCode::CONFLICT, json!({"detail": "Candidate already discarded."}))
        );
        assert_eq!(world.call(Method::GET, "/email/candidates").await.1, json!([]));
        assert_eq!(
            world.call(Method::DELETE, "/email/candidates/99999").await,
            (StatusCode::NOT_FOUND, json!({"detail": "Candidate not found."}))
        );
        assert_eq!(
            world.call(Method::POST, "/email/candidates/99999/import").await,
            (StatusCode::NOT_FOUND, json!({"detail": "Candidate not found."}))
        );
        let dispositions: Vec<String> =
            sqlx::query_scalar("SELECT disposition FROM scanned_emails ORDER BY gmail_message_id").fetch_all(&world.db.pool).await.unwrap();
        assert_eq!(dispositions, ["imported", "discarded"]);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see the README)"]
    async fn importing_a_candidate_still_works_when_gmail_can_no_longer_be_read() {
        let world = world("importoffline", vec![claude_says(&recipe_json("Pancakes"))]).await;
        world.mail("m1", "Weekend brunch", INLINE_RECIPE);
        world.patch_settings(json!({"auto_import": false})).await;
        world.scan().await;
        let candidate = world.call(Method::GET, "/email/candidates").await.1[0]["id"].as_i64().unwrap();
        std::fs::remove_file(&world.token_path).unwrap();

        let (code, recipe) = world.call(Method::POST, &format!("/email/candidates/{candidate}/import")).await;

        assert_eq!(code, StatusCode::CREATED, "{recipe}");
        assert_eq!((recipe["title"].as_str(), recipe["image_pending"].as_bool()), (Some("Pancakes"), Some(false)));
        assert_eq!(world.count("recipe_image_candidates").await, 0);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see the README)"]
    async fn a_message_that_fails_is_reported_left_unscanned_and_the_rest_carry_on() {
        let world = world("failing", vec![claude_says(&recipe_json("Pancakes"))]).await;
        world.mail("bad", "Broken", "<p>x</p>");
        world.mail("m2", "Weekend brunch", INLINE_RECIPE);
        world.gmail.mailbox.lock().unwrap().broken.push("bad".to_owned());

        let status = world.scan().await;

        assert_eq!((status["processed"].as_i64(), status["imported"].as_i64()), (Some(2), Some(1)));
        let errors = status["errors"].as_array().unwrap();
        assert_eq!(errors.len(), 1);
        assert!(errors[0].as_str().unwrap().starts_with("bad: Gmail answered HTTP 500"), "{errors:?}");
        let (_, report) = world.call(Method::GET, "/email/scan/report").await;
        assert_eq!(report["entries"][0]["result"], "error");
        assert_eq!(report["entries"][0]["subject"], "(message ID: bad)", "nothing was read of it");
        assert!(report["entries"][0]["reason"].as_str().unwrap().contains("HTTP 500"));
        assert_eq!(report["entries"][1]["result"], "imported");
        let scanned: Vec<String> =
            sqlx::query_scalar("SELECT gmail_message_id FROM scanned_emails").fetch_all(&world.db.pool).await.unwrap();
        assert_eq!(scanned, ["m2"], "the failed one will be tried again");

        // Gmail recovers: the next scan reads just the one that failed.
        world.gmail.mailbox.lock().unwrap().broken.clear();
        let again = world.scan().await;
        assert_eq!((again["total"].as_i64(), again["already_scanned"].as_i64()), (Some(1), Some(1)));
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see the README)"]
    async fn a_claude_failure_is_a_per_email_error_and_saves_nothing() {
        let world = world(
            "claudedown",
            vec![(401, json!({"type": "error", "error": {"type": "authentication_error", "message": "invalid x-api-key"}}))],
        )
        .await;
        world.mail("m1", "Weekend brunch", INLINE_RECIPE);

        let status = world.scan().await;

        assert_eq!(status["imported"], 0);
        assert!(status["errors"][0].as_str().unwrap().starts_with("m1: Claude API error 401"), "{status}");
        assert_eq!(world.count("scanned_emails").await, 0);
        assert_eq!(world.count("recipes").await, 0);
    }

    // ai: claude-sonnet-5-5 | 2026-12-20
    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see the README)"]
    async fn a_recipe_with_the_same_ingredients_as_one_already_known_is_not_added_again_but_a_shared_title_alone_is_not_enough() {
        let world = world(
            "sameingredients",
            vec![
                claude_says(&recipe_json("Pancakes")),
                claude_says(&crate::email_parser::recipe_reply(json!({"title": "Crepes", "ingredients": "Flour,\nEGGS."})).to_string()),
                claude_says(&crate::email_parser::recipe_reply(json!({"title": "Pancakes", "ingredients": "flour\nmilk"})).to_string()),
            ],
        )
        .await;
        world.mail("m1", "Weekend brunch", INLINE_RECIPE);
        world.scan().await;
        world.mail("m2", "Another site, same recipe", INLINE_RECIPE);
        world.mail("m3", "Same name, different recipe", INLINE_RECIPE);

        let status = world.scan().await;

        assert_eq!(
            (status["imported"].as_i64(), status["duplicates"].as_i64(), status["no_recipe"].as_i64()),
            (Some(1), Some(1), Some(0)),
            "{status}"
        );
        let recipes: Vec<(String, Option<String>)> =
            sqlx::query_as("SELECT title, ingredients FROM recipes ORDER BY id").fetch_all(&world.db.pool).await.unwrap();
        assert_eq!(
            recipes,
            [("Pancakes".to_owned(), Some("flour\neggs".to_owned())), ("Pancakes".to_owned(), Some("flour\nmilk".to_owned()))],
            "Crepes has Pancakes' ingredients, so it is not added; the second Pancakes has its own"
        );
        let (_, report) = world.call(Method::GET, "/email/scan/report").await;
        let crepes = &report["entries"][0];
        assert_eq!((&crepes["result"], &crepes["title"]), (&json!("duplicate"), &json!("Crepes")), "{report}");
        assert_eq!(crepes["reason"], "Already in your recipe book as \"Pancakes\" (same ingredients)");
        let dispositions: Vec<String> =
            sqlx::query_scalar("SELECT disposition FROM scanned_emails ORDER BY gmail_message_id").fetch_all(&world.db.pool).await.unwrap();
        assert_eq!(dispositions, ["imported", "no_recipe", "imported"], "the duplicate is remembered, so it is not read again");
        let again = world.scan().await;
        assert_eq!(again["total"], 0);
    }

    // ai: claude-sonnet-5-5 | 2026-12-20
    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see the README)"]
    async fn a_recipe_waiting_in_the_review_queue_counts_as_known_but_a_discarded_one_does_not() {
        let world = world(
            "queueddup",
            vec![
                claude_says(&recipe_json("Pancakes")),
                claude_says(&recipe_json("Pancakes again")),
                claude_says(&recipe_json("Pancakes once more")),
            ],
        )
        .await;
        world.patch_settings(json!({"auto_import": false})).await;
        world.mail("m1", "First", INLINE_RECIPE);
        world.scan().await;
        world.mail("m2", "Second", INLINE_RECIPE);
        let status = world.scan().await;
        assert_eq!((status["imported"].as_i64(), status["duplicates"].as_i64()), (Some(0), Some(1)), "{status}");
        assert_eq!(world.count("email_recipe_candidates").await, 1);

        let (_, listed) = world.call(Method::GET, "/email/candidates").await;
        let id = listed[0]["id"].as_i64().unwrap();
        let (code, _) = world.call(Method::DELETE, &format!("/email/candidates/{id}")).await;
        assert_eq!(code, StatusCode::NO_CONTENT);
        world.mail("m3", "Third", INLINE_RECIPE);
        let status = world.scan().await;
        assert_eq!(
            (status["imported"].as_i64(), status["duplicates"].as_i64()),
            (Some(1), Some(0)),
            "a recipe the user discarded can come back"
        );
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see the README)"]
    async fn linked_pages_that_hold_no_recipe_are_scanned_as_no_recipe_and_duplicates_are_skipped() {
        let world = world("links", vec![claude_says(NO_RECIPE)]).await;
        // Two addresses for the same page, then a page with nothing and a dead link, then the soup again.
        world.mail(
            "m1",
            "Soup twice",
            &format!("{}{}", newsletter_linking(&world.site, "/recipes/soup"), newsletter_linking(&world.site, "/recipes/soup?utm=2")),
        );
        world.mail(
            "m2",
            "Dead ends",
            &format!("{}{}", newsletter_linking(&world.site, "/recipes/empty"), newsletter_linking(&world.site, "/recipes/missing")),
        );
        world.mail("m3", "Soup again", &newsletter_linking(&world.site, "/recipes/soup"));

        let status = world.scan().await;

        assert_eq!((status["imported"].as_i64(), status["no_recipe"].as_i64(), status["duplicates"].as_i64()), (Some(1), Some(1), Some(1)));
        let titles: Vec<String> = sqlx::query_scalar("SELECT title FROM recipes").fetch_all(&world.db.pool).await.unwrap();
        assert_eq!(titles, ["Linked Soup"], "one recipe despite three links to it");
        let (_, report) = world.call(Method::GET, "/email/scan/report").await;
        assert_eq!(report["entries"][1]["reason"], "Followed 2 link(s) but found no recipe content");
        assert_eq!(
            (&report["entries"][2]["result"], &report["entries"][2]["reason"]),
            (&json!("duplicate"), &json!("Already in your recipe book (1 linked recipe)"))
        );
        assert_eq!(report["duplicates"], 1);
        let dispositions: Vec<String> =
            sqlx::query_scalar("SELECT disposition FROM scanned_emails ORDER BY gmail_message_id").fetch_all(&world.db.pool).await.unwrap();
        assert_eq!(dispositions, ["imported", "no_recipe", "no_recipe"]);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see the README)"]
    async fn folders_are_named_per_message_sublabels_and_the_inbox_are_scanned_and_the_cap_applies_per_folder() {
        let world = world("folders", vec![claude_says(NO_RECIPE)]).await;
        {
            let mut mailbox = world.gmail.mailbox.lock().unwrap();
            mailbox.labels = vec![("L0".to_owned(), "Cooking".to_owned()), ("L1".to_owned(), "Cooking/Italian".to_owned())];
            for id in ["a", "b", "c", "d"] {
                mailbox.messages.insert(id.to_owned(), message(id, "x@y.com", vec![part("text/plain", "hello")]));
            }
            mailbox.by_label.insert("L0".to_owned(), vec!["a".to_owned(), "b".to_owned()]);
            mailbox.by_label.insert("L1".to_owned(), vec!["b".to_owned(), "c".to_owned()]);
            mailbox.inbox = vec!["c".to_owned(), "d".to_owned()];
        }
        world.patch_settings(json!({"scan_inbox": true, "max_per_folder": 1})).await;

        let status = world.scan().await;

        // Cooking takes a (its cap of one); Cooking/Italian takes b (b is in Cooking too, but
        // Cooking's one was a); the inbox takes c. d waits for a later scan.
        assert_eq!(status["total"], 3, "{status}");
        assert_eq!(
            (&status["found"], &status["waiting"], &status["per_folder_limit"]),
            (&json!(4), &json!(1), &json!(1)),
            "four emails in the folders and inbox; d is left for later because of the limit of one"
        );
        let (_, report) = world.call(Method::GET, "/email/scan/report").await;
        assert_eq!((&report["found"], &report["waiting"], &report["per_folder_limit"]), (&json!(4), &json!(1), &json!(1)));
        let folders: Vec<(String, String)> = report["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| (entry["subject"].as_str().unwrap().to_owned(), entry["folder"].as_str().unwrap().to_owned()))
            .collect();
        assert_eq!(
            folders,
            [
                ("a".to_owned(), "Cooking".to_owned()),
                ("b".to_owned(), "Cooking, Cooking/Italian".to_owned()),
                ("c".to_owned(), "Cooking/Italian + Inbox".to_owned())
            ]
        );
    }

    // ai: claude-sonnet-5-5 | 2026-12-19
    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see the README)"]
    async fn with_no_limit_nothing_waits_and_what_an_earlier_scan_read_is_not_counted_as_waiting() {
        let world =
            world("nowaiting", vec![claude_says(NO_RECIPE), claude_says(NO_RECIPE), claude_says(NO_RECIPE), claude_says(NO_RECIPE)]).await;
        {
            let mut mailbox = world.gmail.mailbox.lock().unwrap();
            mailbox.labels = vec![("L0".to_owned(), "Cooking".to_owned())];
            for id in ["a", "b", "c", "d"] {
                mailbox.messages.insert(id.to_owned(), message(id, "x@y.com", vec![part("text/plain", "hello")]));
            }
            mailbox.by_label.insert("L0".to_owned(), vec!["a".to_owned(), "b".to_owned(), "c".to_owned(), "d".to_owned()]);
        }
        world.patch_settings(json!({"max_per_folder": 0})).await;
        let unlimited = world.scan().await;
        assert_eq!(
            (&unlimited["found"], &unlimited["total"], &unlimited["waiting"], &unlimited["per_folder_limit"]),
            (&json!(4), &json!(4), &json!(0), &json!(0))
        );

        // The same four again: all found, none new, none waiting.
        let again = world.scan().await;
        assert_eq!((&again["found"], &again["total"], &again["waiting"]), (&json!(4), &json!(0), &json!(0)), "{again}");
    }

    #[test]
    fn the_cap_counts_a_message_against_the_first_folder_that_lists_it_and_zero_means_all() {
        let listed = vec![
            ("One".to_owned(), vec!["a".to_owned(), "b".to_owned(), "c".to_owned()]),
            ("Two".to_owned(), vec!["b".to_owned(), "c".to_owned(), "d".to_owned(), "e".to_owned()]),
        ];
        let scanned: HashSet<String> = ["a".to_owned()].into();

        assert_eq!(choose_messages(&listed, &scanned, 2), ["b", "c", "d", "e"].map(String::from), "a is done; b,c from One; Two adds d,e");
        assert_eq!(choose_messages(&listed, &scanned, 1), ["b", "c"].map(String::from));
        assert_eq!(choose_messages(&listed, &scanned, 0), ["b", "c", "d", "e"].map(String::from));
        assert!(choose_messages(&listed, &["a", "b", "c", "d", "e"].map(String::from).into(), 5).is_empty());
    }

    // ── Control ──

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see the README)"]
    async fn a_scan_needs_gmail_connected_and_only_one_runs_at_a_time() {
        let world = world("control", vec![claude_says(NO_RECIPE)]).await;
        world.mail("m1", "x", "<p>x</p>");

        std::fs::remove_file(&world.token_path).unwrap();
        assert_eq!(
            world.call(Method::POST, "/email/scan").await,
            (StatusCode::UNAUTHORIZED, json!({"detail": "Not authenticated with Gmail."}))
        );
        world.gmail.write_token(&world.token_path, Some(&an_hour_from_now()), Some("t"));

        // Another household's scan is under way: this one waits, and so does the history reset.
        assert!(world.state.email_scan.try_start(TenantId(world.me.tenant_id + 1000)));
        assert_eq!(world.call(Method::POST, "/email/scan").await, (StatusCode::CONFLICT, json!({"detail": "A scan is already running."})));
        assert_eq!(
            world.call(Method::DELETE, "/email/admin/reset-scan-history").await,
            (StatusCode::CONFLICT, json!({"detail": "Cannot reset while a scan is running."}))
        );
        assert_eq!(world.call(Method::GET, "/email/scan/status").await.1["running"], false, "and it isn't shown to this household");
        drop(ScanFinished(&world.state.email_scan));

        assert_eq!(world.scan().await["processed"], 1);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see the README)"]
    async fn a_scan_whose_token_google_rejects_stops_with_the_reason_and_is_not_left_running() {
        let world = world("rejected", vec![]).await;
        world.mail("m1", "x", "<p>x</p>");
        world.gmail.write_token(&world.token_path, Some("2020-01-01T00:00:00Z"), Some("stale"));
        world.gmail.mailbox.lock().unwrap().token_status = 400;

        let status = world.scan().await;

        assert!(status["errors"][0].as_str().unwrap().contains("Re-authenticate via /email/auth/connect"), "{status}");
        assert_eq!(status["running"], false);
        assert!(status["last_completed"].is_null(), "it never got as far as scanning");
        assert!(!world.token_path.exists());
        assert_eq!(world.call(Method::GET, "/email/auth/status").await.1, json!({"authenticated": false, "available": true}));
    }

    #[test]
    fn a_scan_that_panics_still_frees_the_slot() {
        let scan = EmailScanState::new();
        assert!(scan.try_start(TenantId(1)));
        assert!(!scan.try_start(TenantId(2)), "one at a time");

        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _finished = ScanFinished(&scan);
            panic!("a bug in the scan");
        }));

        assert!(outcome.is_err());
        assert!(!scan.is_running());
        assert!(scan.status_for(TenantId(1)).last_completed.is_some());
        assert!(scan.try_start(TenantId(2)), "the next scan can start");
    }

    #[test]
    fn a_new_scan_clears_the_log_and_progress_but_keeps_when_the_last_one_ended() {
        let scan = EmailScanState::new();
        scan.try_start(TenantId(1));
        scan.update(|status| status.imported = 4);
        scan.add_log(ScanLogEntry {
            sender: "s".into(),
            subject: "t".into(),
            folder: "f".into(),
            result: "imported".into(),
            title: None,
            reason: None,
        });
        drop(ScanFinished(&scan));
        let finished = scan.status_for(TenantId(1)).last_completed;

        assert!(scan.try_start(TenantId(1)));

        assert_eq!(scan.status_for(TenantId(1)).imported, 0);
        assert_eq!(scan.status_for(TenantId(1)).last_completed, finished);
        assert!(scan.report_for(TenantId(1)).entries.is_empty());
    }

    // ── Households ──

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see the README)"]
    async fn one_household_sees_nothing_of_anothers_scan_candidates_or_history_and_resets_only_its_own() {
        let world = world("tenancy", vec![claude_says(&recipe_json("Pancakes"))]).await;
        let other = world.db.signed_in("joneses", true).await;
        world.mail("m1", "Weekend brunch", INLINE_RECIPE);
        world.patch_settings(json!({"auto_import": false})).await;
        world.scan().await;
        let candidate = world.call(Method::GET, "/email/candidates").await.1[0]["id"].as_i64().unwrap();
        // The other household has a scanned email of its own.
        sqlx::query(
            "INSERT INTO scanned_emails (tenant_id, gmail_message_id, disposition, scanned_at) VALUES ($1, 'theirs', 'no_recipe', now())",
        )
        .bind(other.tenant_id)
        .execute(&world.db.pool)
        .await
        .unwrap();
        let as_other = |method: Method, path: String| {
            let app = world.app.clone();
            let token = other.token.clone();
            async move { send(&app, method, &path, Some(&token), None, None).await }
        };

        assert_eq!(as_other(Method::GET, "/email/candidates".to_owned()).await.1, json!([]));
        let (_, status) = as_other(Method::GET, "/email/scan/status".to_owned()).await;
        assert_eq!((status["running"].clone(), status["processed"].clone(), status["errors"].clone()), (json!(false), json!(0), json!([])));
        let (_, report) = as_other(Method::GET, "/email/scan/report".to_owned()).await;
        assert_eq!((report["entries"].clone(), report["total_processed"].clone()), (json!([]), json!(0)));
        assert_eq!(as_other(Method::POST, format!("/email/candidates/{candidate}/import")).await.0, StatusCode::NOT_FOUND);
        assert_eq!(as_other(Method::DELETE, format!("/email/candidates/{candidate}")).await.0, StatusCode::NOT_FOUND);
        assert_eq!(
            world.call(Method::GET, "/email/candidates").await.1.as_array().unwrap().len(),
            1,
            "still pending for its own household"
        );

        assert_eq!(as_other(Method::DELETE, "/email/admin/reset-scan-history".to_owned()).await, (StatusCode::OK, json!({"deleted": 1})));
        assert_eq!(world.count("scanned_emails").await, 1, "the other household's reset left ours");
        assert_eq!(world.call(Method::DELETE, "/email/admin/reset-scan-history").await, (StatusCode::OK, json!({"deleted": 1})));
        assert_eq!((world.count("scanned_emails").await, world.count("email_recipe_candidates").await), (0, 0));
        assert_eq!(world.call(Method::DELETE, "/email/admin/reset-scan-history").await.1, json!({"deleted": 0}));
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see the README)"]
    async fn every_email_route_but_the_callback_needs_a_signed_in_user() {
        let world = world("signedin", vec![]).await;
        let routes = [
            (Method::GET, "/email/auth/status"),
            (Method::GET, "/email/auth/connect"),
            (Method::DELETE, "/email/auth"),
            (Method::POST, "/email/scan"),
            (Method::GET, "/email/scan/status"),
            (Method::GET, "/email/scan/report"),
            (Method::GET, "/email/settings"),
            (Method::PATCH, "/email/settings"),
            (Method::DELETE, "/email/admin/reset-scan-history"),
            (Method::GET, "/email/candidates"),
            (Method::POST, "/email/candidates/1/import"),
            (Method::DELETE, "/email/candidates/1"),
        ];

        for (method, path) in routes {
            let body = (method == Method::PATCH).then(|| json!({}));
            let (status, _) = send(&world.app, method.clone(), path, None, None, body).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
        }
        assert_eq!(callback(&world, "").await.0, StatusCode::TEMPORARY_REDIRECT, "the callback is public");
    }

    // ── Pictures in storage ──

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL, TEST_MINIO_* (the local dev MinIO)"]
    async fn an_auto_imported_linked_recipe_keeps_its_pages_picture_in_storage() {
        let bucket = TestStorage::fresh().await;
        let world = world_with("linkedimage", vec![claude_says(NO_RECIPE)], bucket.storage.clone()).await;
        world.mail("m1", "This week", &newsletter_linking(&world.site, "/recipes/soup"));

        world.scan().await;

        let (image_key, thumbnail_key, image_url): (Option<String>, Option<String>, Option<String>) =
            sqlx::query_as("SELECT image_key, thumbnail_key, image_url FROM recipes WHERE title = 'Linked Soup'")
                .fetch_one(&world.db.pool)
                .await
                .unwrap();
        let (image_key, thumbnail_key) = (image_key.expect("a stored image"), thumbnail_key.expect("a thumbnail"));
        assert!(image_key.starts_with(&format!("tenants/{}/originals/", world.me.tenant_id)), "{image_key}");
        assert_eq!(image_url, None);
        assert!(bucket.exists(&image_key).await && bucket.exists(&thumbnail_key).await);
        bucket.cleanup().await;
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL, TEST_MINIO_* (the local dev MinIO)"]
    async fn a_candidate_import_applies_the_senders_usual_picture_without_asking_and_a_candidate_never_stores_one() {
        let bucket = TestStorage::fresh().await;
        let world =
            world_with("autoapply", vec![claude_says(&recipe_json("Pancakes")), claude_says(NO_RECIPE)], bucket.storage.clone()).await;
        // A recipe email linking to a page whose picture (92) is the top candidate, from a sender
        // whose past choices (3) allow applying it unasked.
        let html = format!("{}{}", newsletter_linking(&world.site, "/recipes/soup"), INLINE_RECIPE);
        world.mail("m1", "Weekend brunch", &html);
        world.patch_settings(json!({"auto_import": false})).await;
        world.scan().await;
        assert!(bucket.keys().await.is_empty(), "scanning for candidates stored no picture");
        sqlx::query("INSERT INTO email_image_preferences (tenant_id, sender_domain, url_domain, preferred_rank, selection_count, last_used_at) VALUES ($1, 'news.example.com', NULL, NULL, 3, now())")
            .bind(world.me.tenant_id)
            .execute(&world.db.pool)
            .await
            .unwrap();
        let candidate = world.call(Method::GET, "/email/candidates").await.1[0]["id"].as_i64().unwrap();

        let (code, recipe) = world.call(Method::POST, &format!("/email/candidates/{candidate}/import")).await;

        assert_eq!(code, StatusCode::CREATED, "{recipe}");
        assert_eq!(recipe["image_pending"], false, "{recipe}");
        let (image_key, selected): (Option<String>, bool) = sqlx::query_as(
            "SELECT r.image_key, c.selected FROM recipes r JOIN recipe_image_candidates c ON c.recipe_id = r.id WHERE c.rank = 0",
        )
        .fetch_one(&world.db.pool)
        .await
        .unwrap();
        assert!(bucket.exists(&image_key.expect("applied")).await);
        assert!(selected);
        bucket.cleanup().await;
    }
}
