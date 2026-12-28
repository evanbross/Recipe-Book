//! Importing a website: `/crawl`. A run walks the site (its sitemap, or else its links), sends
//! the recipes it finds to the review queue and stops after the number asked for. Only pages
//! that publish complete recipe data are kept, so reading them costs no Claude call.
//!
//! `crawl_pages` is the record of the walk: each page's outcome is committed as it happens, so
//! the next run (after a stop, a cap or a restart) carries on from the pages still pending.
//! It stays on the start address's host, obeys robots.txt and waits between requests.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tokio::sync::watch;

use crate::app::AppState;
use crate::auth::{AuthContext, TenantId};
use crate::crawl_rules::{self, Robots};
use crate::email_scan::{self, PageToQueue, QueuedPage};
use crate::error::ApiError;
use crate::exclusions::{EXCLUDED_DETAIL, Excluded};
use crate::extract::{ValidJson, ValidPath};
use crate::extraction;
use crate::page_fetcher::{FetchError, Fetched};
use crate::page_parser::{self, PageLink, ParsedPage};
use crate::{capture, sources};

/// The pause between two requests to the site, unless its robots.txt asks for longer.
const DEFAULT_DELAY: Duration = Duration::from_secs(3);
const DEFAULT_LIMIT: u32 = 50;
const MAX_LIMIT: u32 = 500;
/// A run also ends after this many pages per recipe asked for, so a site with few recipes
/// can't keep it going indefinitely.
const PAGES_PER_RECIPE: u32 = 10;
/// Most pages one site import remembers.
const MAX_SITE_PAGES: i64 = 20_000;
const MAX_SITEMAP_FILES: usize = 50;
/// How far links are followed from the start page when there is no sitemap.
const MAX_LINK_DEPTH: i32 = 10;
/// This many failed requests in a row ends the run: the site is down or refusing us.
const MAX_CONSECUTIVE_FAILURES: u32 = 5;

/// A run in progress. A household has at most one.
struct Running {
    site_id: i32,
    limit: u32,
    added: AtomicU32,
    checked: AtomicU32,
    stop: watch::Sender<bool>,
}

/// The imports running in this process. Nothing here needs to survive a restart.
pub struct CrawlState {
    delay: Duration,
    running: Mutex<HashMap<i32, Arc<Running>>>,
}

impl CrawlState {
    pub fn new() -> Self {
        Self { delay: DEFAULT_DELAY, running: Mutex::default() }
    }

    /// No pause between requests: the "site" is a stand-in on this machine.
    #[cfg(test)]
    pub fn for_tests() -> Self {
        Self { delay: Duration::ZERO, running: Mutex::default() }
    }

    fn running(&self) -> std::sync::MutexGuard<'_, HashMap<i32, Arc<Running>>> {
        // The map stays consistent through a panic: every change to it is a single call.
        self.running.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Frees the household's slot when its run ends, however it ends.
struct Slot {
    crawl: Arc<CrawlState>,
    tenant: TenantId,
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.crawl.running().remove(&self.tenant.0);
    }
}

#[derive(sqlx::FromRow)]
struct PendingPage {
    crp_id: i32,
    crp_url: String,
    crp_follows: bool,
    crp_depth: i32,
}

/// What became of one page.
enum Outcome {
    Queued,
    Duplicate(String),
    Skipped(String),
    Failed(String),
}

impl Outcome {
    fn status(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Duplicate(_) => "duplicate",
            Self::Skipped(_) => "skipped",
            Self::Failed(_) => "failed",
        }
    }

    fn detail(&self) -> Option<&str> {
        match self {
            Self::Queued => None,
            Self::Duplicate(detail) | Self::Skipped(detail) | Self::Failed(detail) => Some(detail),
        }
    }
}

/// Why a run ended before it got to the end of the list.
enum Halt {
    /// The user pressed stop.
    Stopped,
    /// Something about the site; the message is for the user.
    Site(String),
    Database(sqlx::Error),
}

impl From<sqlx::Error> for Halt {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

struct Run {
    state: AppState,
    tenant: TenantId,
    start: Url,
    robots: Robots,
    progress: Arc<Running>,
    stop: watch::Receiver<bool>,
    requested: bool,
}

fn slow_down(code: u16) -> Halt {
    Halt::Site(format!("The site asked us to slow down (HTTP {code}). Resume later."))
}

impl Run {
    // ai: claude-sonnet-5-6 | 2026-12-28
    /// One request to the site, after the pause since the previous one. Stop cuts the pause short.
    async fn fetch(&mut self, url: &str) -> Result<Result<Fetched, FetchError>, Halt> {
        let delay = self.robots.crawl_delay.unwrap_or_default().max(self.state.crawl.delay);
        let delay = if self.requested { delay } else { Duration::ZERO };
        if *self.stop.borrow() {
            return Err(Halt::Stopped);
        }
        tokio::select! {
            () = tokio::time::sleep(delay) => {}
            _ = self.stop.changed() => return Err(Halt::Stopped),
        }
        self.requested = true;
        Ok(self.state.fetcher.fetch(url).await)
    }

    // ai: claude-sonnet-5-6 | 2026-12-28
    async fn read_robots(&mut self) -> Result<(), Halt> {
        let address = self.start.join("/robots.txt").map_err(|_| Halt::Site("That address has no site to read.".to_owned()))?;
        match self.fetch(address.as_str()).await? {
            Ok(fetched) => self.robots = Robots::parse(&fetched.text()),
            Err(FetchError::Status(429)) => return Err(slow_down(429)),
            // No robots.txt (any other 4xx) means no rules.
            Err(FetchError::Status(400..=499)) => {}
            // Not knowing the rules is not permission.
            Err(error) => return Err(Halt::Site(format!("Could not read the site's robots.txt, so nothing was fetched: {error}."))),
        }
        Ok(())
    }

    /// The recipe-like pages the site's sitemaps list; empty if it has none.
    async fn sitemap_pages(&mut self) -> Result<Vec<String>, Halt> {
        let declared: Vec<String> = self.robots.sitemaps.clone();
        let usual = ["/sitemap_index.xml", "/sitemap.xml", "/wp-sitemap.xml"];
        let guessed = declared.is_empty();
        let mut files: VecDeque<Url> = if guessed {
            usual.iter().filter_map(|path| self.start.join(path).ok()).collect()
        } else {
            declared.iter().filter_map(|address| crawl_rules::on_site(address, &self.start)).collect()
        };
        let mut pages = Vec::new();
        let mut read = 0;
        while let Some(file) = files.pop_front() {
            if read == MAX_SITEMAP_FILES || pages.len() >= MAX_SITE_PAGES as usize {
                break;
            }
            read += 1;
            let fetched = match self.fetch(file.as_str()).await? {
                Ok(fetched) => fetched,
                Err(FetchError::Status(code @ (429 | 503))) => return Err(slow_down(code)),
                Err(error) => {
                    tracing::info!("[crawl] no sitemap at {file}: {error}");
                    continue;
                }
            };
            let (is_index, locations) = crawl_rules::parse_sitemap(&fetched.text());
            if guessed && !locations.is_empty() {
                // The first of the usual names that answers is the site's; the others repeat it.
                files.retain(|other| !usual.contains(&other.path()));
            }
            let locations = locations.iter().filter_map(|address| crawl_rules::on_site(address, &self.start));
            if is_index {
                files.extend(locations);
            } else {
                pages.extend(
                    locations.filter(|url| crawl_rules::openable(url) && page_parser::address_could_be_a_recipe(url)).map(String::from),
                );
            }
        }
        Ok(pages)
    }

    async fn add_pages(&self, pool: impl sqlx::PgExecutor<'_>, urls: &[String], follows: bool, depth: i32) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO crawl_pages (tenant_id, crp_site_id, crp_url, crp_follows, crp_depth) \
             SELECT $1, $2, listed.link, $4, $5 FROM unnest($3::text[]) WITH ORDINALITY AS listed(link, place) \
             ORDER BY listed.place LIMIT GREATEST($6 - (SELECT count(*) FROM crawl_pages WHERE crp_site_id = $2), 0) \
             ON CONFLICT (crp_site_id, crp_url) DO NOTHING",
        )
        .bind(self.tenant.0)
        .bind(self.progress.site_id)
        .bind(urls)
        .bind(follows)
        .bind(depth)
        .bind(MAX_SITE_PAGES)
        .execute(pool)
        .await?;
        Ok(())
    }

    // ai: claude-sonnet-5-6 | 2026-12-28
    /// Puts on the list what this run should look at, besides what earlier runs left pending.
    /// The sitemap (or the section's first page) is read again, which finds recipes published
    /// since; pages already on the list keep their outcome.
    async fn seed(&mut self) -> Result<(), Halt> {
        if crawl_rules::is_whole_site(&self.start) {
            let pages = self.sitemap_pages().await?;
            if !pages.is_empty() {
                self.add_pages(&self.state.pool, &pages, false, 0).await?;
                return Ok(());
            }
        }
        sqlx::query(
            "INSERT INTO crawl_pages (tenant_id, crp_site_id, crp_url, crp_follows) VALUES ($1, $2, $3, TRUE) \
             ON CONFLICT (crp_site_id, crp_url) DO UPDATE SET crp_status = 'pending', crp_follows = TRUE, crp_checked_at = NULL \
             WHERE crawl_pages.crp_status <> 'queued'",
        )
        .bind(self.tenant.0)
        .bind(self.progress.site_id)
        .bind(self.start.as_str())
        .execute(&self.state.pool)
        .await?;
        Ok(())
    }

    async fn next_page(&self, run_started: DateTime<Utc>) -> Result<Option<PendingPage>, sqlx::Error> {
        // A failed page gets two more tries, each in a later run, after everything untried.
        sqlx::query_as(
            "SELECT crp_id, crp_url, crp_follows, crp_depth FROM crawl_pages \
             WHERE crp_site_id = $1 AND tenant_id = $2 \
             AND (crp_status = 'pending' OR (crp_status = 'failed' AND crp_attempts < 3)) \
             AND (crp_checked_at IS NULL OR crp_checked_at < $3) \
             ORDER BY (crp_status = 'failed'), crp_id LIMIT 1",
        )
        .bind(self.progress.site_id)
        .bind(self.tenant.0)
        .bind(run_started)
        .fetch_optional(&self.state.pool)
        .await
    }

    /// Whether the household already has this page: in the book, waiting for review, or dealt
    /// with by another of its imports (which covers one the user then discarded).
    async fn already_handled(&self, url: &str) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM recipes WHERE tenant_id = $1 AND source_url = $2) \
             OR EXISTS (SELECT 1 FROM email_recipe_candidates WHERE tenant_id = $1 AND status = 'pending' AND web_source_url = $2) \
             OR EXISTS (SELECT 1 FROM crawl_pages WHERE tenant_id = $1 AND crp_url = $2 AND crp_site_id <> $3 \
                        AND crp_status IN ('queued', 'duplicate'))",
        )
        .bind(self.tenant.0)
        .bind(url)
        .bind(self.progress.site_id)
        .fetch_one(&self.state.pool)
        .await
    }

    /// Sorts a page's links into those to collect links from and those only to check for a recipe.
    fn links_to_add(&self, page: &PendingPage, links: &[PageLink]) -> (Vec<String>, Vec<String>) {
        let whole = crawl_rules::is_whole_site(&self.start);
        let (mut listings, mut recipes) = (Vec::new(), Vec::new());
        for link in links {
            let Some(url) = crawl_rules::on_site(&link.url, &self.start).filter(crawl_rules::openable) else {
                continue;
            };
            if whole {
                if page.crp_depth < MAX_LINK_DEPTH {
                    listings.push(url.into());
                }
            } else if crawl_rules::in_section(&url, &self.start) {
                listings.push(url.into());
            } else if link.likely_recipe && page_parser::address_could_be_a_recipe(&url) {
                recipes.push(url.into());
            }
        }
        (listings, recipes)
    }

    /// Reads a fetched page: collects its links if it is a listing, and queues its recipe.
    async fn read_page(&self, page: &PendingPage, fetched: Fetched, known: bool) -> Result<Outcome, Halt> {
        let final_url = fetched.final_url.clone();
        if crawl_rules::on_site(final_url.as_str(), &self.start).is_none() {
            return Ok(Outcome::Skipped("Redirects to another site".to_owned()));
        }
        if !fetched.content_type.contains("html") {
            return Ok(Outcome::Skipped("Not a web page".to_owned()));
        }
        let (html, base, follows) = (fetched.text(), final_url.to_string(), page.crp_follows);
        // Parsing is CPU-bound, so it runs off the async workers.
        let parsed: Result<(ParsedPage, Vec<PageLink>), _> = tokio::task::spawn_blocking(move || {
            let links = if follows { page_parser::extract_links(&html, &base) } else { Vec::new() };
            (page_parser::parse_page_html(&html, &base), links)
        })
        .await;
        let Ok((parsed, links)) = parsed else {
            return Ok(Outcome::Failed("The page could not be read".to_owned()));
        };
        if follows {
            let (listings, recipes) = self.links_to_add(page, &links);
            let mut transaction = self.state.pool.begin().await?;
            self.add_pages(&mut *transaction, &recipes, false, page.crp_depth + 1).await?;
            self.add_pages(&mut *transaction, &listings, true, page.crp_depth + 1).await?;
            transaction.commit().await?;
        }
        if known {
            return Ok(Outcome::Duplicate("Already have it".to_owned()));
        }
        let extracted = parsed.jsonld_recipe.as_ref().map(extraction::extract_from_jsonld).filter(|recipe| {
            let filled = |text: &Option<String>| text.as_deref().is_some_and(|text| !text.is_empty());
            filled(&recipe.ingredients) && filled(&recipe.instructions)
        });
        let Some(extracted) = extracted else {
            return Ok(Outcome::Skipped("No complete recipe on the page".to_owned()));
        };
        // ai: claude-sonnet-5-6 | 2026-12-28
        // Read for each recipe, so a word added during a run counts from then on.
        if let Some(word) = Excluded::load(&self.state.pool, self.tenant).await?.word_in(&extracted.title) {
            return Ok(Outcome::Skipped(format!("{EXCLUDED_DETAIL}{word}")));
        }
        let site_name = sources::resolve_source_name(&parsed.final_url, parsed.jsonld_recipe.as_ref()).filter(|name| !name.is_empty());
        let image_url = capture::best_image_url(&parsed);
        let to_queue = PageToQueue { source_url: &page.crp_url, image_url: image_url.as_deref(), site_name: site_name.as_deref() };
        Ok(match email_scan::queue_page_candidate(&self.state.pool, self.tenant, to_queue, &extracted).await? {
            QueuedPage::Queued => Outcome::Queued,
            QueuedPage::Duplicate(reason) => Outcome::Duplicate(reason),
        })
    }

    async fn record(&self, page: &PendingPage, outcome: &Outcome) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE crawl_pages SET crp_status = $2, crp_detail = $3, crp_checked_at = clock_timestamp(), \
             crp_attempts = crp_attempts + CASE WHEN $2 = 'failed' THEN 1 ELSE 0 END WHERE crp_id = $1",
        )
        .bind(page.crp_id)
        .bind(outcome.status())
        .bind(outcome.detail())
        .execute(&self.state.pool)
        .await?;
        Ok(())
    }

    // ai: claude-sonnet-5-6 | 2026-12-28
    /// Works down the list until the cap, the end, or a reason to halt. The message says which.
    async fn walk(&mut self) -> Result<String, Halt> {
        self.read_robots().await?;
        let run_started: DateTime<Utc> = sqlx::query_scalar("SELECT clock_timestamp()").fetch_one(&self.state.pool).await?;
        self.seed().await?;
        let limit = self.progress.limit;
        let mut failures = 0;
        loop {
            if self.progress.added.load(Ordering::Relaxed) >= limit {
                return Ok(format!("Stopped at the limit of {limit} recipes. Resume for more."));
            }
            if self.progress.checked.load(Ordering::Relaxed) >= limit.saturating_mul(PAGES_PER_RECIPE) {
                return Ok("Stopped after checking many pages. Resume to carry on.".to_owned());
            }
            if *self.stop.borrow() {
                return Err(Halt::Stopped);
            }
            let Some(page) = self.next_page(run_started).await? else {
                return Ok("Every page found has been checked.".to_owned());
            };
            let known = self.already_handled(&page.crp_url).await?;
            let allowed = Url::parse(&page.crp_url).is_ok_and(|url| self.robots.allows(&url));
            let outcome = if !allowed {
                Outcome::Skipped("The site's robots.txt asks crawlers not to open it".to_owned())
            } else if known && !page.crp_follows {
                Outcome::Duplicate("Already have it".to_owned())
            } else {
                match self.fetch(&page.crp_url).await? {
                    Ok(fetched) => {
                        failures = 0;
                        self.read_page(&page, fetched, known).await?
                    }
                    // Left pending: the page is fine, the timing isn't.
                    Err(FetchError::Status(code @ (429 | 503))) => return Err(slow_down(code)),
                    Err(FetchError::Status(code @ (404 | 410))) => Outcome::Skipped(format!("The page is gone (HTTP {code})")),
                    Err(error) => {
                        failures += 1;
                        Outcome::Failed(error.to_string())
                    }
                }
            };
            self.record(&page, &outcome).await?;
            self.progress.checked.fetch_add(1, Ordering::Relaxed);
            if matches!(outcome, Outcome::Queued) {
                self.progress.added.fetch_add(1, Ordering::Relaxed);
            }
            if failures >= MAX_CONSECUTIVE_FAILURES {
                let why = outcome.detail().unwrap_or("unknown error");
                return Err(Halt::Site(format!("Stopped after {failures} failures in a row: {why}. Resume later.")));
            }
        }
    }
}

// ai: claude-sonnet-5-6 | 2026-12-28
/// A whole run, in the background. Its ending is written to the site's row for the user.
async fn run(mut import: Run, slot: Slot) {
    let message = match import.walk().await {
        Ok(message) => message,
        Err(Halt::Stopped) => "Stopped. Resume to carry on.".to_owned(),
        Err(Halt::Site(message)) => message,
        Err(Halt::Database(error)) => {
            tracing::error!("[crawl] import of {} failed: {error}", import.start);
            "The import failed with a database error. Resume to try again.".to_owned()
        }
    };
    let added = import.progress.added.load(Ordering::Relaxed);
    let checked = import.progress.checked.load(Ordering::Relaxed);
    let message = format!("Sent {added} to review from {checked} pages. {message}");
    tracing::info!("[crawl] {}: {message}", import.start);
    let saved = sqlx::query("UPDATE crawl_sites SET crs_message = $3, crs_last_run_at = now() WHERE crs_id = $1 AND tenant_id = $2")
        .bind(import.progress.site_id)
        .bind(import.tenant.0)
        .bind(message)
        .execute(&import.state.pool)
        .await;
    if let Err(error) = saved {
        tracing::error!("[crawl] could not record how the import of {} ended: {error}", import.start);
    }
    // Freed only now, so "not running" is never seen before the message is there.
    drop(slot);
}

/// Claims the household's slot and starts a run for one of its sites.
fn start(state: &AppState, tenant: TenantId, site_id: i32, start_url: &str, limit: u32) -> Result<(), ApiError> {
    let start = Url::parse(start_url).map_err(|_| ApiError::invalid_field("url", "That is not a web address."))?;
    let (sender, receiver) = watch::channel(false);
    let progress = Arc::new(Running { site_id, limit, added: AtomicU32::new(0), checked: AtomicU32::new(0), stop: sender });
    {
        let mut running = state.crawl.running();
        if running.contains_key(&tenant.0) {
            return Err(ApiError::conflict("A site import is already running. Stop it or wait for it to finish."));
        }
        running.insert(tenant.0, progress.clone());
    }
    let slot = Slot { crawl: state.crawl.clone(), tenant };
    let import = Run { state: state.clone(), tenant, start, robots: Robots::default(), progress, stop: receiver, requested: false };
    tokio::spawn(run(import, slot));
    Ok(())
}

fn limit_in_range(limit: u32) -> Result<u32, ApiError> {
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(ApiError::invalid_field("limit", "Choose between 1 and 500 recipes."));
    }
    Ok(limit)
}

#[derive(Serialize)]
struct RunningOut {
    added: u32,
    checked: u32,
    limit: u32,
    stopping: bool,
}

#[derive(Serialize, sqlx::FromRow)]
struct SiteRow {
    id: i32,
    url: String,
    message: Option<String>,
    pending: i64,
    added: i64,
    duplicate: i64,
    skipped: i64,
    failed: i64,
}

#[derive(Serialize)]
pub struct SiteOut {
    #[serde(flatten)]
    site: SiteRow,
    running: Option<RunningOut>,
}

async fn list_rows(pool: &PgPool, tenant: TenantId) -> Result<Vec<SiteRow>, sqlx::Error> {
    sqlx::query_as(
        "SELECT s.crs_id AS id, s.crs_start_url AS url, s.crs_message AS message, \
         count(*) FILTER (WHERE p.crp_status = 'pending') AS pending, \
         count(*) FILTER (WHERE p.crp_status = 'queued') AS added, \
         count(*) FILTER (WHERE p.crp_status = 'duplicate') AS duplicate, \
         count(*) FILTER (WHERE p.crp_status = 'skipped') AS skipped, \
         count(*) FILTER (WHERE p.crp_status = 'failed') AS failed \
         FROM crawl_sites s LEFT JOIN crawl_pages p ON p.crp_site_id = s.crs_id \
         WHERE s.tenant_id = $1 GROUP BY s.crs_id ORDER BY s.crs_id DESC",
    )
    .bind(tenant.0)
    .fetch_all(pool)
    .await
}

/// `GET /crawl`: the household's site imports, newest first, with the running one's progress.
async fn list_sites(State(state): State<AppState>, auth: AuthContext) -> Result<Json<Vec<SiteOut>>, ApiError> {
    // Read before the rows, so a run that ends in between shows as running once more, not as
    // finished without its message.
    let running = state.crawl.running().get(&auth.tenant_id.0).cloned();
    let sites = list_rows(&state.pool, auth.tenant_id).await?;
    Ok(Json(
        sites
            .into_iter()
            .map(|site| {
                let running = running.as_ref().filter(|run| run.site_id == site.id).map(|run| RunningOut {
                    added: run.added.load(Ordering::Relaxed),
                    checked: run.checked.load(Ordering::Relaxed),
                    limit: run.limit,
                    stopping: *run.stop.borrow(),
                });
                SiteOut { site, running }
            })
            .collect(),
    ))
}

#[derive(Deserialize)]
struct StartRequest {
    url: String,
    #[serde(default = "default_limit")]
    limit: u32,
}

#[derive(Deserialize)]
struct ResumeRequest {
    #[serde(default = "default_limit")]
    limit: u32,
}

fn default_limit() -> u32 {
    DEFAULT_LIMIT
}

#[derive(Serialize)]
struct Started {
    id: i32,
}

// ai: claude-sonnet-5-6 | 2026-12-28
/// `POST /crawl`: imports from an address. One given before carries on where it left off.
async fn start_import(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidJson(payload): ValidJson<StartRequest>,
) -> Result<(StatusCode, Json<Started>), ApiError> {
    let limit = limit_in_range(payload.limit)?;
    let mut url = Url::parse(payload.url.trim())
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https") && url.host_str().is_some())
        .ok_or_else(|| ApiError::invalid_field("url", "Enter a web address starting with http:// or https://."))?;
    url.set_fragment(None);
    let id: i32 = sqlx::query_scalar(
        "INSERT INTO crawl_sites (tenant_id, crs_start_url) VALUES ($1, $2) \
         ON CONFLICT (tenant_id, crs_start_url) DO UPDATE SET crs_start_url = EXCLUDED.crs_start_url RETURNING crs_id",
    )
    .bind(auth.tenant_id.0)
    .bind(url.as_str())
    .fetch_one(&state.pool)
    .await?;
    start(&state, auth.tenant_id, id, url.as_str(), limit)?;
    Ok((StatusCode::ACCEPTED, Json(Started { id })))
}

fn no_such_import() -> ApiError {
    ApiError::not_found("Site import not found.")
}

/// `POST /crawl/{site_id}/run`: carries on an import.
async fn resume_import(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidPath(site_id): ValidPath<i32>,
    ValidJson(payload): ValidJson<ResumeRequest>,
) -> Result<(StatusCode, Json<Started>), ApiError> {
    let limit = limit_in_range(payload.limit)?;
    let url: String = sqlx::query_scalar("SELECT crs_start_url FROM crawl_sites WHERE crs_id = $1 AND tenant_id = $2")
        .bind(site_id)
        .bind(auth.tenant_id.0)
        .fetch_optional(&state.pool)
        .await?
        .ok_or_else(no_such_import)?;
    start(&state, auth.tenant_id, site_id, &url, limit)?;
    Ok((StatusCode::ACCEPTED, Json(Started { id: site_id })))
}

/// `POST /crawl/{site_id}/stop`: asks the running import to stop. 404 if it isn't running.
async fn stop_import(State(state): State<AppState>, auth: AuthContext, ValidPath(site_id): ValidPath<i32>) -> Result<StatusCode, ApiError> {
    let running = state.crawl.running().get(&auth.tenant_id.0).filter(|run| run.site_id == site_id).cloned();
    let run = running.ok_or_else(|| ApiError::not_found("That import is not running."))?;
    run.stop.send_replace(true);
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /crawl/{site_id}`: forgets an import and its record of pages. Recipes stay.
async fn forget_import(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidPath(site_id): ValidPath<i32>,
) -> Result<StatusCode, ApiError> {
    if state.crawl.running().get(&auth.tenant_id.0).is_some_and(|run| run.site_id == site_id) {
        return Err(ApiError::conflict("Stop the import before forgetting it."));
    }
    let removed = sqlx::query("DELETE FROM crawl_sites WHERE crs_id = $1 AND tenant_id = $2")
        .bind(site_id)
        .bind(auth.tenant_id.0)
        .execute(&state.pool)
        .await?;
    if removed.rows_affected() == 0 {
        return Err(no_such_import());
    }
    Ok(StatusCode::NO_CONTENT)
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/crawl", get(list_sites).post(start_import))
        .route("/crawl/{site_id}", delete(forget_import))
        .route("/crawl/{site_id}/run", post(resume_import))
        .route("/crawl/{site_id}/stop", post(stop_import))
}

#[cfg(test)]
mod tests {
    use axum::http::{Method, Uri, header};
    use axum::response::IntoResponse;
    use serde_json::{Value, json};

    use super::*;
    use crate::page_fetcher::PageFetcher;
    use crate::test_support::{TestDatabase, claude_at, send, serve, unreachable_storage};

    type Requested = Arc<Mutex<Vec<String>>>;

    fn recipe(name: &str) -> String {
        format!(
            r#"<html><head><script type="application/ld+json">{{"@type":"Recipe","name":"{name}","recipeIngredient":["1 {name}"],"recipeInstructions":"Cook the {name}."}}</script></head><body><h1>{name}</h1></body></html>"#
        )
    }

    /// A website on a loopback port. `{origin}` in a body becomes the site's own address;
    /// an unlisted path is a 404. Returns the address and the paths asked for.
    async fn website(pages: Vec<(&'static str, u16, String)>) -> (String, u16, Requested) {
        let requested: Requested = Arc::default();
        let table = Arc::new(pages);
        let app = Router::new().fallback({
            let requested = requested.clone();
            move |headers: axum::http::HeaderMap, uri: Uri| {
                let (requested, table) = (requested.clone(), table.clone());
                async move {
                    requested.lock().unwrap().push(uri.path().to_owned());
                    let Some((path, status, body)) = table.iter().find(|page| page.0 == uri.path()) else {
                        return StatusCode::NOT_FOUND.into_response();
                    };
                    let host = headers[header::HOST].to_str().unwrap();
                    let body = body.replace("{origin}", &format!("http://{host}"));
                    let kind = if path.ends_with(".xml") || path.ends_with(".txt") { "text/plain" } else { "text/html" };
                    (StatusCode::from_u16(*status).unwrap(), [(header::CONTENT_TYPE, kind)], body).into_response()
                }
            }
        });
        let port = serve(app).await;
        (format!("http://127.0.0.1:{port}"), port, requested)
    }

    fn app_for(database: &TestDatabase, port: u16) -> Router {
        database.app_with_all(unreachable_storage(), claude_at("http://127.0.0.1:1"), PageFetcher::for_tests(&[port], 1 << 20))
    }

    /// The household's imports once none is running.
    async fn finished(app: &Router, token: &str) -> Value {
        for _ in 0..600 {
            let (status, sites) = send(app, Method::GET, "/crawl", Some(token), None, None).await;
            assert_eq!(status, StatusCode::OK);
            if sites.as_array().unwrap().iter().all(|site| site["running"].is_null()) {
                return sites;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the import did not finish");
    }

    async fn queued_titles(database: &TestDatabase, tenant: i32) -> Vec<String> {
        sqlx::query_scalar("SELECT title FROM email_recipe_candidates WHERE tenant_id = $1 ORDER BY id")
            .bind(tenant)
            .fetch_all(&database.pool)
            .await
            .unwrap()
    }

    fn counts(site: &Value) -> [i64; 5] {
        ["pending", "added", "duplicate", "skipped", "failed"].map(|name| site[name].as_i64().unwrap())
    }

    // ai: claude-sonnet-5-6 | 2026-12-28
    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn a_capped_run_resumes_from_the_sitemap_without_repeating_pages() {
        let database = TestDatabase::fresh().await;
        let me = database.signed_in("ours", false).await;
        let sitemap = "<urlset>".to_owned()
            + &["/soup", "/private/stew", "/story", "/gone", "/pie", "/cake"]
                .map(|path| format!("<url><loc>{{origin}}{path}</loc></url>"))
                .concat()
            + "<url><loc>https://elsewhere.example/tart</loc></url></urlset>";
        let (origin, port, requested) = website(vec![
            ("/robots.txt", 200, "User-agent: *\nDisallow: /private\n".to_owned()),
            ("/sitemap_index.xml", 200, "<sitemapindex><sitemap><loc>{origin}/posts.xml</loc></sitemap></sitemapindex>".to_owned()),
            ("/posts.xml", 200, sitemap),
            ("/soup", 200, recipe("Soup")),
            ("/private/stew", 200, recipe("Stew")),
            ("/story", 200, "<html><body>Just a story</body></html>".to_owned()),
            ("/pie", 200, recipe("Pie")),
            ("/cake", 200, recipe("Cake")),
        ])
        .await;
        let app = app_for(&database, port);
        let token = me.token.as_str();

        let (status, started) = send(&app, Method::POST, "/crawl", Some(token), None, Some(json!({"url": origin, "limit": 2}))).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{started}");
        let first = finished(&app, token).await;

        assert_eq!(queued_titles(&database, me.tenant_id).await, ["Soup", "Pie"]);
        assert_eq!(counts(&first[0]), [1, 2, 0, 3, 0], "{first}");
        assert!(first[0]["message"].as_str().unwrap().contains("limit of 2"), "{first}");
        assert!(!requested.lock().unwrap().contains(&"/private/stew".to_owned()), "robots.txt is obeyed");

        requested.lock().unwrap().clear();
        let resume = format!("/crawl/{}/run", started["id"]);
        let (status, _) = send(&app, Method::POST, &resume, Some(token), None, Some(json!({}))).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let second = finished(&app, token).await;

        assert_eq!(queued_titles(&database, me.tenant_id).await, ["Soup", "Pie", "Cake"]);
        assert_eq!(counts(&second[0]), [0, 3, 0, 3, 0], "{second}");
        assert_eq!(*requested.lock().unwrap(), ["/robots.txt", "/sitemap_index.xml", "/posts.xml", "/cake"]);
    }

    // ai: claude-sonnet-5-6 | 2026-12-28
    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn excluded_words_leave_recipes_out_until_they_are_removed() {
        let database = TestDatabase::fresh().await;
        let me = database.signed_in("ours", false).await;
        let (origin, port, _) = website(vec![
            ("/sitemap.xml", 200, "<urlset><url><loc>{origin}/a</loc></url><url><loc>{origin}/b</loc></url></urlset>".to_owned()),
            ("/a", 200, recipe("Mushroom Soup")),
            ("/b", 200, recipe("Pork Soup")),
        ])
        .await;
        let app = app_for(&database, port);
        let token = me.token.as_str();

        let words = json!({"words": [" Mushrooms ", "mushrooms", ""]});
        let (status, saved) = send(&app, Method::PUT, "/import/exclusions", Some(token), None, Some(words)).await;
        assert_eq!((status, saved), (StatusCode::OK, json!({"words": ["mushrooms"]})));
        let (_, started) = send(&app, Method::POST, "/crawl", Some(token), None, Some(json!({"url": origin}))).await;
        let first = finished(&app, token).await;

        assert_eq!(queued_titles(&database, me.tenant_id).await, ["Pork Soup"]);
        assert_eq!(counts(&first[0]), [0, 1, 0, 1, 0], "{first}");

        send(&app, Method::PUT, "/import/exclusions", Some(token), None, Some(json!({"words": []}))).await;
        send(&app, Method::POST, &format!("/crawl/{}/run", started["id"]), Some(token), None, Some(json!({}))).await;
        let second = finished(&app, token).await;

        assert_eq!(queued_titles(&database, me.tenant_id).await, ["Pork Soup", "Mushroom Soup"]);
        assert_eq!(counts(&second[0]), [0, 2, 0, 0, 0], "{second}");
    }

    // ai: claude-sonnet-5-6 | 2026-12-28
    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn a_section_follows_its_own_pages_and_the_recipes_they_link_to() {
        let database = TestDatabase::fresh().await;
        let me = database.signed_in("ours", false).await;
        let (origin, port, requested) = website(vec![
            ("/pork/", 200, r#"<nav><a href="/menu">Menu</a></nav><a href="/ribs">Ribs</a><a href="/pork/page/2/">Next</a><a href="https://elsewhere.example/x">Ad</a>"#.to_owned()),
            ("/pork/page/2/", 200, r#"<a href="/belly">Belly</a><a href="/pork/">Back</a>"#.to_owned()),
            ("/ribs", 200, recipe("Ribs") + r#"<a href="/not-followed">More</a>"#),
            ("/belly", 200, recipe("Belly")),
        ])
        .await;
        let app = app_for(&database, port);
        let token = me.token.as_str();

        let (status, _) = send(&app, Method::POST, "/crawl", Some(token), None, Some(json!({"url": format!("{origin}/pork/")}))).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let sites = finished(&app, token).await;

        assert_eq!(queued_titles(&database, me.tenant_id).await, ["Ribs", "Belly"]);
        assert_eq!(counts(&sites[0]), [0, 2, 0, 2, 0], "{sites}");
        assert_eq!(*requested.lock().unwrap(), ["/robots.txt", "/pork/", "/ribs", "/pork/page/2/", "/belly"]);
    }

    // ai: claude-sonnet-5-6 | 2026-12-28
    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn stop_cuts_a_long_pause_short_and_a_second_run_is_refused_meanwhile() {
        let database = TestDatabase::fresh().await;
        let me = database.signed_in("ours", false).await;
        let (origin, port, _) = website(vec![("/robots.txt", 200, "User-agent: *\nCrawl-delay: 30\n".to_owned())]).await;
        let app = app_for(&database, port);
        let token = me.token.as_str();

        let (_, started) = send(&app, Method::POST, "/crawl", Some(token), None, Some(json!({"url": origin}))).await;
        let id = &started["id"];
        let (again, _) = send(&app, Method::POST, "/crawl", Some(token), None, Some(json!({"url": origin}))).await;
        let (forget, _) = send(&app, Method::DELETE, &format!("/crawl/{id}"), Some(token), None, None).await;
        let (stop, _) = send(&app, Method::POST, &format!("/crawl/{id}/stop"), Some(token), None, None).await;
        let sites = finished(&app, token).await;

        assert_eq!((again, forget, stop), (StatusCode::CONFLICT, StatusCode::CONFLICT, StatusCode::NO_CONTENT));
        assert!(sites[0]["message"].as_str().unwrap().ends_with("Stopped. Resume to carry on."), "{sites}");
    }

    // ai: claude-sonnet-5-6 | 2026-12-28
    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn a_refusing_site_ends_the_run_and_other_households_cannot_touch_it() {
        let database = TestDatabase::fresh().await;
        let me = database.signed_in("ours", false).await;
        let other = database.signed_in("theirs", false).await;
        let (origin, port, _) = website(vec![
            ("/sitemap.xml", 200, "<urlset><url><loc>{origin}/busy</loc></url></urlset>".to_owned()),
            ("/busy", 429, String::new()),
        ])
        .await;
        let app = app_for(&database, port);
        let (token, theirs) = (me.token.as_str(), other.token.as_str());

        let (_, started) = send(&app, Method::POST, "/crawl", Some(token), None, Some(json!({"url": origin}))).await;
        let sites = finished(&app, token).await;

        assert_eq!(counts(&sites[0]), [1, 0, 0, 0, 0], "the page stays pending: {sites}");
        assert!(sites[0]["message"].as_str().unwrap().contains("slow down"), "{sites}");

        let id = &started["id"];
        assert_eq!(send(&app, Method::GET, "/crawl", Some(theirs), None, None).await.1, json!([]));
        for (method, path) in [
            (Method::POST, format!("/crawl/{id}/run")),
            (Method::POST, format!("/crawl/{id}/stop")),
            (Method::DELETE, format!("/crawl/{id}")),
        ] {
            let (status, _) = send(&app, method, &path, Some(theirs), None, Some(json!({}))).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        }
        for body in [json!({"url": "nonsense"}), json!({"url": origin, "limit": 0}), json!({"url": origin, "limit": 501})] {
            let (status, _) = send(&app, Method::POST, "/crawl", Some(token), None, Some(body)).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        }
        assert_eq!(send(&app, Method::GET, "/crawl", None, None, None).await.0, StatusCode::UNAUTHORIZED);
        let (status, _) = send(&app, Method::DELETE, &format!("/crawl/{id}"), Some(token), None, None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
}
