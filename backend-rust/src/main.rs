mod account_email;
mod admin;
mod app;
mod auth;
mod auth_routes;
mod auto_tag;
mod caddy;
mod capture;
mod claude;
mod claude_json;
mod config;
mod crawl;
mod crawl_rules;
mod email_links;
mod email_parser;
mod email_rules;
mod email_scan;
mod email_senders;
mod enrich;
mod environment;
mod error;
mod exclusions;
mod extract;
mod extraction;
mod gmail;
mod gmail_quota;
mod google_oauth;
mod households;
mod image_backup;
mod image_candidates;
mod images;
mod imaging;
mod listener;
mod mail;
mod migrate;
mod origin;
mod page_fetcher;
mod page_parser;
mod passkey_routes;
mod password_routes;
mod passwords;
mod recipe_photos;
mod recipes;
mod repair;
mod rich_text;
mod search;
mod sign_in;
mod slug;
mod source_aliases;
mod sources;
mod storage;
mod system_settings;
mod tagger;
mod tags;
#[cfg(test)]
mod test_support;
mod watchlist;
mod webauthn;
mod wire;

use std::error::Error;
use std::str::FromStr;
use std::time::Duration;

use sqlx::postgres::PgPoolOptions;
use tokio::sync::watch;

use app::{AppState, router};
use caddy::CaddyClient;
use environment::Environment;

/// Where the port search starts. Not a promise: the port actually bound is what
/// gets published to Caddy and printed.
const DEFAULT_PREFERRED_PORT: u16 = 8001;

// ai: claude-sonnet-5-5 | 2026-12-16
/// Reads an optional setting, failing on a value that is set but invalid rather than
/// quietly falling back to the default.
fn env_or<T: FromStr>(environment: &Environment, name: &str, default: T) -> Result<T, Box<dyn Error>>
where
    T::Err: Error + 'static,
{
    match environment.get(name) {
        Some(value) => Ok(value.to_str().ok_or_else(|| format!("{name} is not valid unicode"))?.parse::<T>()?),
        None => Ok(default),
    }
}

// ai: claude-sonnet-5-5 | 2026-12-16
/// Resolves when the process is asked to stop: Ctrl-C, or SIGTERM, which is what
/// `docker stop` sends (without handling it the container would be killed after its grace period).
async fn shutdown_signal() {
    #[cfg(unix)]
    let terminated = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut stream) => {
                stream.recv().await;
            }
            Err(error) => {
                tracing::error!("could not listen for SIGTERM: {error}");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminated = std::future::pending::<()>();

    let interrupted = async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            tracing::error!("could not listen for Ctrl-C: {error}");
            // This signal can't arrive, but the other one still can, so don't resolve.
            std::future::pending::<()>().await;
        }
    };

    tokio::select! {
        () = interrupted => {}
        () = terminated => {}
    }
}

// ai: claude-sonnet-5-5 | 2026-12-19
/// `RECIPE_STANDALONE=true`: run behind a fixed reverse proxy instead of the shared dev Caddy.
/// The API doesn't register with Caddy and binds exactly `API_PORT`, failing rather than
/// moving to another port the proxy doesn't know about.
const STANDALONE_VAR: &str = "RECIPE_STANDALONE";

// ai: claude-sonnet-5-6 | 2026-12-29
/// Everything the routes (and the `enrich` command) work with.
fn app_state(
    pool: sqlx::PgPool,
    settings: config::Settings,
    storage: storage::Storage,
    claude: claude::ClaudeClient,
    port: u16,
) -> Result<AppState, Box<dyn std::error::Error>> {
    Ok(AppState {
        pool,
        config: std::sync::Arc::new(settings.runtime),
        storage,
        claude,
        fetcher: page_fetcher::PageFetcher::new(),
        google: google_oauth::GoogleOAuth::new()?,
        api_port: port,
        passkey_flows: std::sync::Arc::new(google_oauth::PendingStore::new(passkey_routes::FLOW_TTL)),
        email_scan: std::sync::Arc::new(email_scan::EmailScanState::new()),
        crawl: std::sync::Arc::new(crawl::CrawlState::new()),
    })
}

// ai: claude-sonnet-5-5 | 2026-12-16
#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    // Filename and line number in every record, per COMMON_CODING_STANDARDS "Logging Format".
    tracing_subscriber::fmt().with_target(true).with_file(true).with_line_number(true).init();

    let environment = Environment::load()?; // ai: claude-sonnet-5-6 | 2026-12-30
    let preferred_port = env_or(&environment, "API_PORT", DEFAULT_PREFERRED_PORT)?;
    let app_name = env_or(&environment, "CADDY_APP_NAME", config::DEFAULT_APP_NAME.to_owned())?;
    let standalone = env_or(&environment, STANDALONE_VAR, false)?;
    let caddy = if standalone { None } else { Some(CaddyClient::new(&app_name)?) };

    let arguments: Vec<String> = std::env::args().skip(1).collect();

    // ai: claude-sonnet-5-6 | 2026-12-30
    // These are handled before the settings are read: migrating needs only the database, and the
    // image commands only the image store.
    if let Some((command, rest)) = arguments.split_first()
        && image_backup::is_command(command)
    {
        image_backup::run(&environment, command, rest).await?;
        return Ok(());
    }
    if arguments.first().is_some_and(|command| command == "migrate") {
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(Duration::from_secs(10))
            .connect(&config::database_url(&environment)?)
            .await?;
        migrate::run(&pool).await?;
        return Ok(());
    }

    // Connected before binding: a bad URL or an unreachable database should stop startup, not
    // leave a server that registers with Caddy and then fails every request.
    // ai: claude-sonnet-5-5 | 2026-12-17
    let settings = config::Settings::load(&environment)?;
    let pool = PgPoolOptions::new().max_connections(5).acquire_timeout(Duration::from_secs(10)).connect(&settings.database_url).await?;
    // Refuse to start if image storage isn't there, instead of failing later on the
    // first image.
    let storage = storage::Storage::new(&settings.storage);
    storage.check().await?;
    let claude = claude::ClaudeClient::new(&settings.claude)?;
    // ai: claude-sonnet-5-6 | 2026-12-28
    if let Some((command, rest)) = arguments.split_first()
        && command == "categorize"
    {
        let only = auto_tag::parse_only(rest)?;
        auto_tag::categorize_all(&pool, &claude, only.as_deref()).await?;
        return Ok(());
    }
    // ai: claude-sonnet-5-6 | 2026-12-28
    if arguments.first().is_some_and(|command| command == "repair-instructions") {
        repair::run(&pool, arguments.get(1).map(String::as_str)).await?;
        return Ok(());
    }
    // ai: claude-sonnet-5-6 | 2027-01-01
    if arguments.first().is_some_and(|command| command == "repair-markup") {
        repair::run_markup(&pool).await?;
        return Ok(());
    }
    // ai: claude-sonnet-5-6 | 2026-12-29
    if let Some((command, rest)) = arguments.split_first()
        && command == "enrich"
    {
        let state = app_state(pool, settings, storage, claude, preferred_port)?;
        return enrich::run(&state, rest).await;
    }
    let listener = if standalone { listener::bind_exact(preferred_port).await? } else { listener::bind_first_free(preferred_port).await? };
    let port = listener.local_addr()?.port();
    if port != preferred_port {
        tracing::info!("port {preferred_port} is unavailable; using {port}");
    }
    let state = app_state(pool, settings, storage, claude, port)?;

    let Some(caddy) = caddy else {
        tracing::info!("[READY] standalone: listening on port {port}");
        axum::serve(listener, router(state)).with_graceful_shutdown(shutdown_signal()).await?;
        return Ok(());
    };

    // Registered after binding, from the port that was really bound, so Caddy can
    // never be pointed at a port this process doesn't hold.
    match caddy.register(port).await {
        Ok(()) => println!("[READY] url={}", caddy.public_url()),
        Err(error) => {
            tracing::warn!(
                "not registered with Caddy ({error}); {} will be blank. \
                 Start the shared infra stack: cd ../infra && docker-compose up -d",
                caddy.public_url()
            );
        }
    }
    tracing::info!("Direct: backend http://localhost:{port}");

    // Started even if registration failed, so a Caddy started later gets the route.
    let (stop_reconciler, shutdown) = watch::channel(false);
    let (served, ()) = tokio::join!(
        async {
            let served = axum::serve(listener, router(state)).with_graceful_shutdown(shutdown_signal()).await;
            // Let the reconciler finish before the route is removed, so it can't re-add it.
            let _ = stop_reconciler.send(true);
            served
        },
        caddy.keep_registered(port, shutdown),
    );

    if let Err(error) = caddy.deregister().await {
        tracing::warn!("could not remove the Caddy route: {error}");
    }
    served?;
    Ok(())
}
