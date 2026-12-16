mod caddy;
mod listener;

use std::env::{self, VarError};
use std::error::Error;
use std::str::FromStr;

use axum::{Json, Router, routing::get};
use serde::Serialize;
use tokio::sync::watch;

use caddy::CaddyClient;

/// Where the port search starts. Not a promise: the port actually bound is what
/// gets published to Caddy and printed.
const DEFAULT_PREFERRED_PORT: u16 = 8001;
/// Matches `CADDY_APP_NAME` in backend/.env.example, which main.py also reads.
const DEFAULT_APP_NAME: &str = "recipe-box";

// ai: gpt-6 | 2026-12-14
#[derive(Serialize)]
struct Health {
    status: &'static str,
}

// ai: gpt-6 | 2026-12-14
async fn health() -> Json<Health> {
    Json(Health { status: "ok" })
}

// ai: claude-sonnet-5-5 | 2026-12-16
/// Reads an optional environment variable, failing on a value that is set but invalid
/// rather than quietly falling back to the default.
fn env_or<T: FromStr>(name: &str, default: T) -> Result<T, Box<dyn Error>>
where
    T::Err: Error + 'static,
{
    match env::var(name) {
        Ok(value) => Ok(value.parse::<T>()?),
        Err(VarError::NotPresent) => Ok(default),
        Err(error) => Err(error.into()),
    }
}

// ai: claude-sonnet-5-5 | 2026-12-16
/// Resolves when the process is asked to stop (Ctrl-C).
async fn shutdown_signal() {
    if let Err(error) = tokio::signal::ctrl_c().await {
        eprintln!("[main] could not listen for Ctrl-C: {error}");
        // Without a signal handler the only way out is to be killed, so never resolve.
        std::future::pending::<()>().await;
    }
}

// ai: claude-sonnet-5-5 | 2026-12-16
#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let preferred_port = env_or("API_PORT", DEFAULT_PREFERRED_PORT)?;
    let app_name = env_or("CADDY_APP_NAME", DEFAULT_APP_NAME.to_owned())?;
    let caddy = CaddyClient::new(&app_name)?;

    let listener = listener::bind_first_free(preferred_port).await?;
    let port = listener.local_addr()?.port();
    if port != preferred_port {
        println!("[main] port {preferred_port} is unavailable; using {port}");
    }

    // Registered after binding, from the port that was really bound, so Caddy can
    // never be pointed at a port this process doesn't hold.
    match caddy.register(port).await {
        Ok(()) => println!("[READY] url={}", caddy.public_url()),
        Err(error) => {
            eprintln!(
                "[main] WARNING: not registered with Caddy ({error}); {} will be blank. \
                 Start the shared infra stack: cd ../infra && docker-compose up -d",
                caddy.public_url()
            );
        }
    }
    println!("[main] Direct: backend http://localhost:{port}");

    // Started even if registration failed, so a Caddy started later gets the route.
    let (stop_reconciler, shutdown) = watch::channel(false);
    let (served, ()) = tokio::join!(
        async {
            let app = Router::new().route("/health", get(health));
            let served = axum::serve(listener, app)
                .with_graceful_shutdown(shutdown_signal())
                .await;
            // Let the reconciler finish before the route is removed, so it can't re-add it.
            let _ = stop_reconciler.send(true);
            served
        },
        caddy.keep_registered(port, shutdown),
    );

    if let Err(error) = caddy.deregister().await {
        eprintln!("[main] could not remove the Caddy route: {error}");
    }
    served?;
    Ok(())
}
