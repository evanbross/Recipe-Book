//! `/auth/*` for Google sign-in, linking and re-auth, plus `me`, `methods`, unlinking and
//! logout. Port of backend/app/routes/auth.py; read its module docstring for the flow.
//!
//! A Desktop OAuth client redirects to `http://localhost:<port>/auth/callback`, which is not
//! the app's own host, so the callback never sets a session cookie. It verifies Google's
//! answer and hands the browser a one-time ticket; `/auth/complete`, reached through the
//! app's own host, trades the ticket for the cookie. A Web client redirects to the app's own
//! public address, where anyone's browser could be sent, so its flows also carry a cookie
//! from start to finish.

use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::extract::State;
use axum::http::header::SET_COOKIE;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use serde::{Deserialize, Serialize};

use crate::app::AppState;
use crate::auth::{
    AUTH_METHOD_GOOGLE, AuthContext, REAUTH_REQUIRED, authenticate, clearing_cookie, create_session, delete_session,
    mark_reauthenticated, oauth_cookie, started_oauth_flow, require_app_origin, require_recent_auth, session_cookie, session_token,
};
use crate::error::ApiError;
use crate::extract::{ValidPath, ValidQuery};
use crate::google_oauth::{ClientSecrets, FlowState, GoogleIdentity, Purpose, SIGN_IN_SCOPES, Ticket};
use crate::sign_in::{self, LinkError, SignInError, SignInMethodsOut};

/// Re-auth only counts if the user typed their Google password this recently.
const REAUTH_MAX_AGE_SECONDS: i64 = 300;

// ai: claude-sonnet-5-5 | 2026-12-18
fn to_login_page(state: &AppState, error: &str) -> Redirect {
    Redirect::to(&format!("{}/login?error={error}", state.config.auth.public_url))
}

fn to_settings(state: &AppState, query: &str) -> Redirect {
    Redirect::to(&format!("{}/settings?{query}", state.config.auth.public_url))
}

/// Where a failed flow lands: the login page for a sign-in, Settings for the rest.
fn failure(state: &AppState, purpose: Purpose, error: &str) -> Redirect {
    match purpose {
        Purpose::SignIn => to_login_page(state, error),
        Purpose::Link | Purpose::Reauth => to_settings(state, &format!("error={error}")),
    }
}

// ai: claude-sonnet-5-6 | 2026-12-27
/// Where Google sends the browser back to after a sign-in flow.
fn callback_uri(state: &AppState, client: &ClientSecrets) -> String {
    client.redirect_uri(&state.config.auth.public_url, &state.config.api_public_prefix, state.api_port, "/auth/callback")
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// Redirects to Google, remembering the flow under the OAuth state Google echoes back.
fn start_google(
    state: &AppState,
    purpose: Purpose,
    on_error: Redirect,
    user_and_session: Option<(i32, i32)>,
    extra: &[(&str, &str)],
) -> Response {
    let client = match ClientSecrets::load(&state.config.auth.google_credentials_file) {
        Ok(client) => client,
        Err(error) => {
            tracing::error!("Google sign-in is not configured: {error}");
            return on_error.into_response();
        }
    };
    match state.google.authorization_url(&client, &callback_uri(state, &client), &SIGN_IN_SCOPES, extra) {
        Ok((url, oauth_state, code_verifier)) => {
            let cookie = client.is_web().then(|| oauth_cookie(&oauth_state, &state.config.auth));
            state.google.flows.add(
                oauth_state,
                FlowState {
                    code_verifier,
                    purpose,
                    user_id: user_and_session.map(|(user, _)| user),
                    session_id: user_and_session.map(|(_, session)| session),
                },
            );
            match cookie {
                Some(cookie) => ([(SET_COOKIE, cookie)], Redirect::to(&url)).into_response(),
                None => Redirect::to(&url).into_response(),
            }
        }
        Err(error) => {
            tracing::error!("Google sign-in is not configured: {error}");
            on_error.into_response()
        }
    }
}

/// Sends the browser to Google's account chooser.
pub async fn login(State(state): State<AppState>) -> Response {
    let on_error = to_login_page(&state, "not_configured");
    start_google(&state, Purpose::SignIn, on_error, None, &[("prompt", "select_account")])
}

/// Settings: link another Google account. A browser navigation, so a stale re-auth
/// redirects back to Settings instead of answering 403 JSON.
pub async fn google_link(State(state): State<AppState>, auth: AuthContext) -> Response {
    if chrono::Utc::now() > auth.reauth_valid_until(state.config.auth.reauth_window_minutes) {
        return to_settings(&state, &format!("error={REAUTH_REQUIRED}")).into_response();
    }
    let on_error = to_settings(&state, "error=not_configured");
    start_google(&state, Purpose::Link, on_error, Some((auth.user_id, auth.session_id)), &[("prompt", "select_account")])
}

/// Proves it's you again with Google: `max_age=0` makes Google ask for the password.
pub async fn reauth_google(State(state): State<AppState>, auth: AuthContext) -> Response {
    let on_error = to_settings(&state, "error=not_configured");
    start_google(
        &state,
        Purpose::Reauth,
        on_error,
        Some((auth.user_id, auth.session_id)),
        &[("prompt", "login"), ("max_age", "0")],
    )
}

#[derive(Deserialize)]
pub struct CallbackQuery {
    code: Option<String>,
    #[serde(default)]
    state: String,
    error: Option<String>,
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// Google redirects here. Never sets a session cookie: see the module docs.
pub async fn callback(
    State(state): State<AppState>,
    headers: HeaderMap,
    ValidQuery(query): ValidQuery<CallbackQuery>,
) -> Result<Redirect, ApiError> {
    // ai: claude-sonnet-5-6 | 2026-12-27
    // Checked before the state is spent, so a stranger's visit can't use up someone's flow.
    let web = ClientSecrets::load(&state.config.auth.google_credentials_file).is_ok_and(|client| client.is_web());
    if web && !started_oauth_flow(&headers, &query.state) {
        tracing::warn!("Google callback from a browser that didn't start the flow; refused.");
        return Ok(to_login_page(&state, "expired"));
    }
    let browser_state = web.then(|| query.state.clone());
    let Some(flow) = state.google.flows.pop(&query.state) else {
        tracing::warn!("Google callback with an unknown or expired state.");
        return Ok(to_login_page(&state, "expired"));
    };
    let code = match (&query.error, query.code.as_deref()) {
        (None, Some(code)) if !code.is_empty() => code,
        (error, _) => {
            tracing::info!("Google flow did not complete: {}", error.as_deref().unwrap_or("no code"));
            return Ok(failure(&state, flow.purpose, "cancelled"));
        }
    };

    // Talk to Google before opening a database connection, so no pooled connection waits on it.
    let identity = match exchange(&state, code, &flow).await {
        Ok(identity) => identity,
        Err(error) => {
            tracing::warn!("Google sign-in failed: {error}");
            return Ok(failure(&state, flow.purpose, "google_error"));
        }
    };

    let ticket = match flow.purpose {
        Purpose::SignIn => {
            let mut transaction = state.pool.begin().await?;
            match sign_in::sign_in(&mut transaction, &state.config.auth, &identity).await {
                Ok((user_id, tenant_id)) => {
                    transaction.commit().await?;
                    Ticket { browser_state, purpose: Purpose::SignIn, user_id, tenant_id: Some(tenant_id), session_id: None, identity: None }
                }
                Err(SignInError::Refused(refusal)) => {
                    transaction.rollback().await?;
                    tracing::info!("Sign-in refused ({}).", refusal.code());
                    return Ok(to_login_page(&state, refusal.code()));
                }
                Err(SignInError::NoDefaultHousehold(why)) => {
                    tracing::error!("{why}");
                    return Err(ApiError::Database(sqlx::Error::RowNotFound));
                }
                Err(SignInError::Database(error)) => return Err(error.into()),
            }
        }
        Purpose::Link | Purpose::Reauth => {
            let (Some(user_id), Some(session_id)) = (flow.user_id, flow.session_id) else {
                // Only start_google creates these, and always with both.
                return Err(ApiError::Database(sqlx::Error::RowNotFound));
            };
            if flow.purpose == Purpose::Reauth
                && let Some(refusal) = reauth_refusal(&state, user_id, &identity).await?
            {
                return Ok(failure(&state, flow.purpose, refusal));
            }
            Ticket { browser_state, purpose: flow.purpose, user_id, tenant_id: None, session_id: Some(session_id), identity: Some(identity) }
        }
    };

    let ticket = state.google.tickets.put(ticket);
    Ok(Redirect::to(&format!(
        "{}{}/auth/complete?ticket={ticket}",
        state.config.auth.public_url, state.config.api_public_prefix
    )))
}

async fn exchange(state: &AppState, code: &str, flow: &FlowState) -> Result<GoogleIdentity, crate::google_oauth::GoogleError> {
    let client = ClientSecrets::load(&state.config.auth.google_credentials_file)?;
    state.google.identity_from_code(&client, &callback_uri(state, &client), code, &flow.code_verifier).await
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// Why a Google re-auth doesn't count, or `None` if it does: it must be one of the user's
/// own linked Google accounts, and the password typed just now.
async fn reauth_refusal(state: &AppState, user_id: i32, identity: &GoogleIdentity) -> Result<Option<&'static str>, ApiError> {
    let linked: Option<i32> = sqlx::query_scalar(
        "SELECT id FROM user_identities WHERE user_id = $1 AND provider = $2 AND subject = $3",
    )
    .bind(user_id)
    .bind(sign_in::PROVIDER_GOOGLE)
    .bind(&identity.subject)
    .fetch_optional(&state.pool)
    .await?;
    if linked.is_none() {
        tracing::info!("Google re-auth by an account not linked to user {user_id}.");
        return Ok(Some("reauth_wrong_account"));
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_secs() as i64);
    match identity.auth_time {
        Some(auth_time) if now - auth_time <= REAUTH_MAX_AGE_SECONDS => Ok(None),
        other => {
            tracing::info!("Google re-auth for user {user_id} without a fresh auth_time ({other:?}).");
            Ok(Some("reauth_failed"))
        }
    }
}

#[derive(Deserialize)]
pub struct CompleteQuery {
    #[serde(default)]
    ticket: String,
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// Finishes a Google flow on the app's own host, where the session cookie lives.
pub async fn complete(
    State(state): State<AppState>,
    headers: HeaderMap,
    ValidQuery(query): ValidQuery<CompleteQuery>,
) -> Result<Response, ApiError> {
    let Some(ticket) = state.google.tickets.pop(&query.ticket) else {
        return Ok(to_login_page(&state, "expired").into_response());
    };

    // ai: claude-sonnet-5-6 | 2026-12-27
    if ticket.browser_state.as_deref().is_some_and(|expected| !started_oauth_flow(&headers, expected)) {
        tracing::warn!("Google ticket presented by a browser that didn't start the flow; refused.");
        return Ok(to_login_page(&state, "expired").into_response());
    }

    if ticket.purpose == Purpose::SignIn {
        let Some(tenant_id) = ticket.tenant_id else {
            return Err(ApiError::Database(sqlx::Error::RowNotFound));
        };
        let mut connection = state.pool.acquire().await?;
        let token = create_session(
            &mut connection,
            ticket.user_id,
            tenant_id,
            AUTH_METHOD_GOOGLE,
            state.config.auth.session_lifetime_days,
        )
        .await?;
        let cookie = session_cookie(&token, &state.config.auth);
        let home = Redirect::to(&format!("{}/", state.config.auth.public_url));
        return Ok(([(SET_COOKIE, cookie)], home).into_response());
    }

    // Link / re-auth: only the session that started the flow may finish it, so a ticket URL
    // leaked to another browser (or user) is worthless there.
    let Some(auth) = authenticate(&state, &headers).await? else {
        return Ok(to_login_page(&state, "expired").into_response());
    };
    let identity = match ticket.identity {
        Some(identity) if ticket.session_id == Some(auth.session_id) && ticket.user_id == auth.user_id => identity,
        _ => {
            tracing::warn!("Google {:?} ticket presented by a different session; refused.", ticket.purpose);
            return Ok(to_settings(&state, "error=expired").into_response());
        }
    };

    let mut connection = state.pool.acquire().await?;
    if ticket.purpose == Purpose::Reauth {
        mark_reauthenticated(&mut connection, auth.session_id).await?;
        return Ok(to_settings(&state, "reauth=ok").into_response());
    }
    match sign_in::link_google(&mut connection, auth.user_id, &identity).await {
        Ok(_) => {
            tracing::info!("User {} linked a Google account.", auth.user_id);
            Ok(to_settings(&state, "linked=google").into_response())
        }
        Err(LinkError::AlreadyLinked) => Ok(to_settings(&state, "error=already_linked").into_response()),
        Err(LinkError::Database(error)) => Err(error.into()),
    }
}

// ai: claude-sonnet-5-5 | 2026-12-18
#[derive(Serialize, sqlx::FromRow)]
struct SignedInUser {
    id: i32,
    email: String,
    display_name: Option<String>,
}

#[derive(Serialize, sqlx::FromRow)]
struct HouseholdRef {
    id: i32,
    name: String,
}

#[derive(Serialize)]
pub struct MeOut {
    user: SignedInUser,
    household: HouseholdRef,
    role: String,
    is_admin: bool,
}

pub async fn me(State(state): State<AppState>, auth: AuthContext) -> Result<Json<MeOut>, ApiError> {
    let user = sqlx::query_as("SELECT id, email, display_name FROM users WHERE id = $1")
        .bind(auth.user_id)
        .fetch_one(&state.pool)
        .await?;
    let household = sqlx::query_as("SELECT id, name FROM tenants WHERE id = $1")
        .bind(auth.tenant_id.0)
        .fetch_one(&state.pool)
        .await?;
    Ok(Json(MeOut { user, household, role: auth.role, is_admin: auth.is_admin }))
}

pub async fn sign_in_methods(State(state): State<AppState>, auth: AuthContext) -> Result<Json<SignInMethodsOut>, ApiError> {
    let mut connection = state.pool.acquire().await?;
    let valid_until = auth.reauth_valid_until(state.config.auth.reauth_window_minutes);
    Ok(Json(sign_in::methods_for(&mut connection, auth.user_id, valid_until).await?))
}

pub async fn unlink_identity(
    State(state): State<AppState>,
    headers: HeaderMap,
    auth: AuthContext,
    ValidPath(identity_id): ValidPath<i32>,
) -> Result<StatusCode, ApiError> {
    require_app_origin(&headers, &state.config.auth)?;
    require_recent_auth(&auth, &state.config.auth)?;
    let mut transaction = state.pool.begin().await?;
    match sign_in::unlink_identity(&mut transaction, auth.user_id, identity_id).await? {
        None => Err(ApiError::not_found("not_found")),
        Some(false) => Err(ApiError::conflict("last_method")),
        Some(true) => {
            transaction.commit().await?;
            Ok(StatusCode::NO_CONTENT)
        }
    }
}

pub async fn logout(State(state): State<AppState>, headers: HeaderMap) -> Result<Response, ApiError> {
    if let Some(token) = session_token(&headers) {
        let mut connection = state.pool.acquire().await?;
        delete_session(&mut connection, token).await?;
    }
    Ok((StatusCode::NO_CONTENT, [(SET_COOKIE, clearing_cookie())]).into_response())
}

pub fn routes() -> axum::Router<AppState> {
    use axum::routing::{delete, get, post};
    axum::Router::new()
        .route("/auth/login", get(login))
        .route("/auth/google/link", get(google_link))
        .route("/auth/reauth/google", get(reauth_google))
        .route("/auth/callback", get(callback))
        .route("/auth/complete", get(complete))
        .route("/auth/me", get(me))
        .route("/auth/methods", get(sign_in_methods))
        .route("/auth/identities/{identity_id}", delete(unlink_identity))
        .route("/auth/logout", post(logout))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::Router;
    use axum::http::Method;
    use axum::http::header::LOCATION;
    use serde_json::{Value, json};

    use super::*;
    use crate::config::{RuntimeConfig, test_auth};
    use crate::google_oauth::fake::{FakeGoogle, fake_google, now};
    use crate::test_support::{SignedIn, TestDatabase, get, send, send_raw};

    const APP: &str = "http://recipe-box.localhost";

    struct World {
        db: TestDatabase,
        google: FakeGoogle,
        app: Router,
    }

    async fn world(allowed: &[&str]) -> World {
        world_with(allowed, false).await
    }

    async fn world_with(allowed: &[&str], web_client: bool) -> World {
        let db = TestDatabase::fresh().await;
        let google = fake_google().await;
        let mut state = db.state();
        let mut auth = test_auth();
        auth.allowed_emails = allowed.iter().map(|email| (*email).to_owned()).collect();
        auth.google_credentials_file = if web_client {
            google.web_credentials_file("google_credentials_web.json")
        } else {
            google.credentials_file("google_credentials.json")
        };
        state.config = Arc::new(RuntimeConfig { auth, ..(*state.config).clone() });
        state.google = google.oauth();
        let app = crate::app::router(state);
        World { db, google, app }
    }

    fn location(headers: &axum::http::HeaderMap) -> String {
        headers.get(LOCATION).expect("a redirect").to_str().unwrap().to_owned()
    }

    fn query_of(url: &str, name: &str) -> String {
        let parsed = reqwest::Url::parse(url).unwrap();
        parsed.query_pairs().find(|(key, _)| key == name).map(|(_, value)| value.into_owned()).unwrap_or_default()
    }

    fn cookie_token(headers: &axum::http::HeaderMap) -> Option<String> {
        let value = headers.get(SET_COOKIE)?.to_str().ok()?;
        let token = value.split(';').next()?.strip_prefix("recipe_session=")?;
        (!token.is_empty() && token != "\"\"").then(|| token.to_owned())
    }

    /// Runs `/auth/login` and `/auth/callback` for what Google is set to answer; returns the
    /// callback's redirect target.
    async fn through_google(world: &World, claims: Value) -> String {
        world.google.set_claims(claims);
        let (status, headers, _) = send_raw(&world.app, Method::GET, "/auth/login", None, None, None).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        let to_google = location(&headers);
        assert!(to_google.starts_with(&format!("{}/auth?", world.google.base)), "{to_google}");
        let oauth_state = query_of(&to_google, "state");
        let (status, headers, _) =
            send_raw(&world.app, Method::GET, &format!("/auth/callback?code=abc&state={oauth_state}"), None, None, None).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        location(&headers)
    }

    /// Follows the ticket to `/auth/complete`; returns the session token it set.
    async fn complete(world: &World, callback_target: &str) -> String {
        let ticket = query_of(callback_target, "ticket");
        let (status, headers, _) =
            send_raw(&world.app, Method::GET, &format!("/auth/complete?ticket={ticket}"), None, None, None).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(location(&headers), format!("{APP}/"));
        cookie_token(&headers).expect("a session cookie")
    }

    /// A GET carrying only the OAuth state cookie.
    async fn get_holding(app: &Router, path: &str, oauth_state: &str) -> (StatusCode, axum::http::HeaderMap) {
        use tower::ServiceExt;
        let request = axum::http::Request::builder()
            .uri(path)
            .header("cookie", format!("recipe_oauth_state={oauth_state}"))
            .body(axum::body::Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        (response.status(), response.headers().clone())
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn a_web_client_redirects_to_the_public_address_and_only_the_starting_browser_can_finish() {
        let world = world_with(&["cook@example.com"], true).await;
        world.google.set_claims(json!({}));

        let (_, headers, _) = send_raw(&world.app, Method::GET, "/auth/login", None, None, None).await;
        let to_google = location(&headers);
        assert_eq!(query_of(&to_google, "redirect_uri"), format!("{APP}/api/auth/callback"));
        let oauth_state = query_of(&to_google, "state");
        let cookie = headers.get(SET_COOKIE).unwrap().to_str().unwrap();
        assert!(cookie.starts_with(&format!("recipe_oauth_state={oauth_state};")), "{cookie}");

        let callback = format!("/auth/callback?code=abc&state={oauth_state}");
        let (_, headers, _) = send_raw(&world.app, Method::GET, &callback, None, None, None).await;
        assert_eq!(location(&headers), format!("{APP}/login?error=expired"));

        // The refused visit didn't spend the flow.
        let (_, headers) = get_holding(&world.app, &callback, &oauth_state).await;
        let target = location(&headers);
        let finish = format!("/auth/complete?ticket={}", query_of(&target, "ticket"));
        let (_, headers) = get_holding(&world.app, &finish, &oauth_state).await;
        assert!(cookie_token(&headers).is_some(), "signed in");
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn a_web_client_ticket_is_worthless_in_another_browser() {
        let world = world_with(&["cook@example.com"], true).await;
        world.google.set_claims(json!({}));
        let (_, headers, _) = send_raw(&world.app, Method::GET, "/auth/login", None, None, None).await;
        let oauth_state = query_of(&location(&headers), "state");
        let (_, headers) = get_holding(&world.app, &format!("/auth/callback?code=abc&state={oauth_state}"), &oauth_state).await;
        let ticket = query_of(&location(&headers), "ticket");

        let (_, headers, _) = send_raw(&world.app, Method::GET, &format!("/auth/complete?ticket={ticket}"), None, None, None).await;

        assert_eq!(location(&headers), format!("{APP}/login?error=expired"));
        assert!(cookie_token(&headers).is_none());
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn an_allowlisted_google_user_signs_in_becomes_owner_and_is_known_to_me() {
        let world = world(&["cook@example.com"]).await;

        let target = through_google(&world, json!({})).await;
        assert!(target.starts_with(&format!("{APP}/api/auth/complete?ticket=")), "{target}");
        let token = complete(&world, &target).await;

        let (status, me) = get(&world.app, "/auth/me", Some(&token)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(me["user"]["email"], "cook@example.com");
        assert_eq!(me["user"]["display_name"], "Cook Example");
        assert_eq!(me["household"]["name"], "My household", "the migration-seeded default household");
        assert_eq!(me["role"], "owner");
        assert_eq!(me["is_admin"], false);
        // The token is stored hashed, never raw.
        let stored: Vec<String> = sqlx::query_scalar("SELECT token_hash FROM user_sessions")
            .fetch_all(&world.db.pool)
            .await
            .unwrap();
        assert_eq!(stored, [crate::auth::hash_session_token(&token)]);
        let method: String = sqlx::query_scalar("SELECT auth_method FROM user_sessions").fetch_one(&world.db.pool).await.unwrap();
        assert_eq!(method, "google");
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn the_callback_sets_no_cookie_and_a_ticket_works_once() {
        let world = world(&["cook@example.com"]).await;
        world.google.set_claims(json!({}));
        let (_, headers, _) = send_raw(&world.app, Method::GET, "/auth/login", None, None, None).await;
        let oauth_state = query_of(&location(&headers), "state");

        let (_, callback_headers, _) =
            send_raw(&world.app, Method::GET, &format!("/auth/callback?code=abc&state={oauth_state}"), None, None, None).await;
        assert!(callback_headers.get(SET_COOKIE).is_none(), "cookies belong to the app's own host");
        let ticket = query_of(&location(&callback_headers), "ticket");

        let first = send_raw(&world.app, Method::GET, &format!("/auth/complete?ticket={ticket}"), None, None, None).await;
        let second = send_raw(&world.app, Method::GET, &format!("/auth/complete?ticket={ticket}"), None, None, None).await;
        assert!(cookie_token(&first.1).is_some());
        assert_eq!(location(&second.1), format!("{APP}/login?error=expired"));
        assert!(second.1.get(SET_COOKIE).is_none());
        // The OAuth state is single-use too.
        let replay =
            send_raw(&world.app, Method::GET, &format!("/auth/callback?code=abc&state={oauth_state}"), None, None, None).await;
        assert_eq!(location(&replay.1), format!("{APP}/login?error=expired"));
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn the_second_allowlisted_user_is_a_member_not_an_owner() {
        let world = world(&["cook@example.com", "second@example.com"]).await;
        let first = complete(&world, &through_google(&world, json!({})).await).await;
        let second = complete(
            &world,
            &through_google(&world, json!({"sub": "google-sub-2", "email": "second@example.com", "name": null})).await,
        )
        .await;

        assert_eq!(get(&world.app, "/auth/me", Some(&first)).await.1["role"], "owner");
        let (_, me) = get(&world.app, "/auth/me", Some(&second)).await;
        assert_eq!(me["role"], "member");
        assert_eq!(me["user"]["display_name"], Value::Null);
        assert_eq!(me["household"]["id"], get(&world.app, "/auth/me", Some(&first)).await.1["household"]["id"]);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn a_stranger_is_not_invited_and_an_unverified_email_is_refused() {
        let world = world(&["someone-else@example.com"]).await;

        let stranger = through_google(&world, json!({})).await;
        let unverified = through_google(&world, json!({"email_verified": false})).await;

        assert_eq!(stranger, format!("{APP}/login?error=not_invited"));
        assert_eq!(unverified, format!("{APP}/login?error=unverified_email"));
        let users: i64 = sqlx::query_scalar("SELECT count(*) FROM users").fetch_one(&world.db.pool).await.unwrap();
        let sessions: i64 = sqlx::query_scalar("SELECT count(*) FROM user_sessions").fetch_one(&world.db.pool).await.unwrap();
        assert_eq!((users, sessions), (0, 0), "a refused sign-in leaves nothing behind");
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn an_invited_email_joins_the_inviting_household_and_the_invite_is_used_up() {
        let world = world(&[]).await;
        let owner = world.db.signed_in("smiths", true).await;
        sqlx::query("INSERT INTO tenant_invites (tenant_id, email, created_at) VALUES ($1, 'cook@example.com', now())")
            .bind(owner.tenant_id)
            .execute(&world.db.pool)
            .await
            .unwrap();

        let token = complete(&world, &through_google(&world, json!({})).await).await;

        let (_, me) = get(&world.app, "/auth/me", Some(&token)).await;
        assert_eq!(me["role"], "member");
        assert_eq!(me["household"]["id"], owner.tenant_id);
        let invites: i64 = sqlx::query_scalar("SELECT count(*) FROM tenant_invites").fetch_one(&world.db.pool).await.unwrap();
        assert_eq!(invites, 0);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn a_known_email_that_signs_in_another_way_must_link_from_settings() {
        let world = world(&["cook@example.com"]).await;
        let household = world.db.household("smiths").await;
        let user = world.db.member(household, "cook@example.com").await;
        sqlx::query("INSERT INTO password_credentials (user_id, password_hash, created_at, updated_at) VALUES ($1, 'x', now(), now())")
            .bind(user)
            .execute(&world.db.pool)
            .await
            .unwrap();

        let target = through_google(&world, json!({})).await;

        assert_eq!(target, format!("{APP}/login?error=link_required"));
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn a_user_from_the_earlier_google_flow_is_adopted_by_verified_email() {
        let world = world(&[]).await;
        let household = world.db.household("smiths").await;
        let user = world.db.member(household, "cook@example.com").await;

        let token = complete(&world, &through_google(&world, json!({})).await).await;

        let (_, me) = get(&world.app, "/auth/me", Some(&token)).await;
        assert_eq!(me["user"]["id"], user);
        let identities: i64 = sqlx::query_scalar("SELECT count(*) FROM user_identities WHERE user_id = $1")
            .bind(user)
            .fetch_one(&world.db.pool)
            .await
            .unwrap();
        assert_eq!(identities, 1);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn a_cancelled_or_unknown_callback_goes_back_to_login() {
        let world = world(&["cook@example.com"]).await;
        let (_, headers, _) = send_raw(&world.app, Method::GET, "/auth/login", None, None, None).await;
        let oauth_state = query_of(&location(&headers), "state");

        let cancelled =
            send_raw(&world.app, Method::GET, &format!("/auth/callback?error=access_denied&state={oauth_state}"), None, None, None).await;
        let unknown = send_raw(&world.app, Method::GET, "/auth/callback?code=abc&state=nope", None, None, None).await;
        let missing = send_raw(&world.app, Method::GET, "/auth/callback", None, None, None).await;

        assert_eq!(location(&cancelled.1), format!("{APP}/login?error=cancelled"));
        assert_eq!(location(&unknown.1), format!("{APP}/login?error=expired"));
        assert_eq!(location(&missing.1), format!("{APP}/login?error=expired"));
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn an_unreachable_google_or_a_bad_token_is_a_google_error_not_a_crash() {
        let world = world(&["cook@example.com"]).await;

        // Wrong audience: Google's token endpoint answers, but the token isn't ours.
        let wrong_audience = through_google(&world, json!({"aud": "someone-elses-client"})).await;

        assert_eq!(wrong_audience, format!("{APP}/login?error=google_error"));
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn login_without_credentials_says_not_configured() {
        let db = TestDatabase::fresh().await;
        let app = crate::app::router(db.state());

        let (status, headers, _) = send_raw(&app, Method::GET, "/auth/login", None, None, None).await;

        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(location(&headers), format!("{APP}/login?error=not_configured"));
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn logout_ends_the_session_and_clears_the_cookie() {
        let world = world(&[]).await;
        let SignedIn { token, .. } = world.db.signed_in("smiths", true).await;

        let (status, headers, _) = send_raw(&world.app, Method::POST, "/auth/logout", Some(&token), None, None).await;

        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(headers.get(SET_COOKIE).unwrap().to_str().unwrap().contains("Max-Age=0"));
        assert_eq!(get(&world.app, "/auth/me", Some(&token)).await.0, StatusCode::UNAUTHORIZED);
        // Signing out when already signed out still succeeds.
        assert_eq!(send_raw(&world.app, Method::POST, "/auth/logout", None, None, None).await.0, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn me_and_methods_need_a_session_and_methods_lists_what_the_user_has() {
        let world = world(&[]).await;
        let me = world.db.signed_in("smiths", true).await;
        sqlx::query("INSERT INTO user_identities (user_id, provider, subject, email, created_at) VALUES ($1, 'google', 's', 'smiths@example.com', now())")
            .bind(me.user_id)
            .execute(&world.db.pool)
            .await
            .unwrap();

        assert_eq!(get(&world.app, "/auth/me", None).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(get(&world.app, "/auth/methods", None).await.0, StatusCode::UNAUTHORIZED);
        let (status, methods) = get(&world.app, "/auth/methods", Some(&me.token)).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(methods["has_password"], false);
        assert_eq!(methods["passkeys"], json!([]));
        assert_eq!(methods["google"][0]["email"], "smiths@example.com");
        assert!(methods["reauth_valid_until"].as_str().unwrap().ends_with('Z'));
    }

    async fn link_google_identity(world: &World, user_id: i32, subject: &str) -> i32 {
        sqlx::query_scalar(
            "INSERT INTO user_identities (user_id, provider, subject, email, created_at) VALUES ($1, 'google', $2, $2, now()) RETURNING id",
        )
        .bind(user_id)
        .bind(subject)
        .fetch_one(&world.db.pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn unlinking_needs_the_app_origin_a_recent_proof_and_another_method() {
        let world = world(&[]).await;
        let me = world.db.signed_in("smiths", true).await;
        let only = link_google_identity(&world, me.user_id, "only").await;
        let other = world.db.signed_in("jones", true).await;
        let theirs = link_google_identity(&world, other.user_id, "theirs").await;
        let path = |id: i32| format!("/auth/identities/{id}");
        let delete = |id: i32, origin: Option<&'static str>| {
            let app = world.app.clone();
            let token = me.token.clone();
            async move { send(&app, Method::DELETE, &path(id), Some(&token), origin, None).await }
        };

        // Signed out: 401 before anything else. A foreign origin is refused before the re-auth check.
        assert_eq!(send(&world.app, Method::DELETE, &path(only), None, Some(APP), None).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(delete(only, None).await, (StatusCode::FORBIDDEN, json!({"detail": "untrusted_origin"})));
        assert_eq!(
            delete(only, Some("chrome-extension://abc")).await,
            (StatusCode::FORBIDDEN, json!({"detail": "untrusted_origin"}))
        );
        // Last method, someone else's row, and a row that doesn't exist.
        assert_eq!(delete(only, Some(APP)).await, (StatusCode::CONFLICT, json!({"detail": "last_method"})));
        assert_eq!(delete(theirs, Some(APP)).await, (StatusCode::NOT_FOUND, json!({"detail": "not_found"})));
        assert_eq!(delete(0, Some(APP)).await.0, StatusCode::NOT_FOUND);

        // With a second method it goes through; and an old proof is refused.
        let second = link_google_identity(&world, me.user_id, "second").await;
        sqlx::query("UPDATE user_sessions SET authenticated_at = now() - interval '11 minutes' WHERE user_id = $1")
            .bind(me.user_id)
            .execute(&world.db.pool)
            .await
            .unwrap();
        assert_eq!(delete(second, Some(APP)).await, (StatusCode::FORBIDDEN, json!({"detail": "reauth_required"})));
        sqlx::query("UPDATE user_sessions SET authenticated_at = now() WHERE user_id = $1")
            .bind(me.user_id)
            .execute(&world.db.pool)
            .await
            .unwrap();
        assert_eq!(delete(second, Some(APP)).await.0, StatusCode::NO_CONTENT);
        let left: i64 = sqlx::query_scalar("SELECT count(*) FROM user_identities WHERE user_id = $1")
            .bind(me.user_id)
            .fetch_one(&world.db.pool)
            .await
            .unwrap();
        assert_eq!(left, 1);
    }

    /// Starts a flow that needs a session (`path`), lets Google answer with `claims`, and
    /// returns the `/auth/complete` URL the callback hands the browser.
    async fn session_flow(world: &World, path: &str, token: &str, claims: Value) -> (String, String) {
        world.google.set_claims(claims);
        let (status, headers, _) = send_raw(&world.app, Method::GET, path, Some(token), None, None).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        let to_google = location(&headers);
        assert!(to_google.starts_with(&world.google.base), "{to_google}");
        let oauth_state = query_of(&to_google, "state");
        let (_, headers, _) =
            send_raw(&world.app, Method::GET, &format!("/auth/callback?code=abc&state={oauth_state}"), None, None, None).await;
        let target = location(&headers);
        (to_google, target)
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn linking_a_google_account_needs_a_recent_proof_and_the_same_session_to_finish() {
        let world = world(&[]).await;
        let me = world.db.signed_in("smiths", true).await;
        let other = world.db.signed_in("jones", true).await;

        // A stale proof goes back to Settings, not to Google.
        sqlx::query("UPDATE user_sessions SET authenticated_at = now() - interval '11 minutes' WHERE user_id = $1")
            .bind(me.user_id)
            .execute(&world.db.pool)
            .await
            .unwrap();
        let stale = send_raw(&world.app, Method::GET, "/auth/google/link", Some(&me.token), None, None).await;
        assert_eq!(location(&stale.1), format!("{APP}/settings?error=reauth_required"));
        sqlx::query("UPDATE user_sessions SET authenticated_at = now() WHERE user_id = $1")
            .bind(me.user_id)
            .execute(&world.db.pool)
            .await
            .unwrap();

        let (to_google, target) =
            session_flow(&world, "/auth/google/link", &me.token, json!({"sub": "linked-sub", "email": "me@gmail.example"})).await;
        assert_eq!(query_of(&to_google, "prompt"), "select_account");
        let complete_path = format!("/auth/complete?ticket={}", query_of(&target, "ticket"));

        // Another browser or user holding the ticket gets nothing (and burns it).
        let stolen = send_raw(&world.app, Method::GET, &complete_path, Some(&other.token), None, None).await;
        assert_eq!(location(&stolen.1), format!("{APP}/settings?error=expired"));
        let gone = send_raw(&world.app, Method::GET, &complete_path, Some(&me.token), None, None).await;
        assert_eq!(location(&gone.1), format!("{APP}/login?error=expired"));

        // The right session finishes it.
        let (_, target) =
            session_flow(&world, "/auth/google/link", &me.token, json!({"sub": "linked-sub", "email": "me@gmail.example"})).await;
        let path = format!("/auth/complete?ticket={}", query_of(&target, "ticket"));
        let done = send_raw(&world.app, Method::GET, &path, Some(&me.token), None, None).await;
        assert_eq!(location(&done.1), format!("{APP}/settings?linked=google"));
        let (_, methods) = get(&world.app, "/auth/methods", Some(&me.token)).await;
        assert_eq!(methods["google"][0]["email"], "me@gmail.example");

        // The same Google account can't be linked twice, by anyone.
        let (_, target) =
            session_flow(&world, "/auth/google/link", &other.token, json!({"sub": "linked-sub", "email": "me@gmail.example"})).await;
        let path = format!("/auth/complete?ticket={}", query_of(&target, "ticket"));
        let again = send_raw(&world.app, Method::GET, &path, Some(&other.token), None, None).await;
        assert_eq!(location(&again.1), format!("{APP}/settings?error=already_linked"));
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn google_reauth_needs_the_users_own_account_and_a_password_typed_just_now() {
        let world = world(&[]).await;
        let me = world.db.signed_in("smiths", true).await;
        link_google_identity(&world, me.user_id, "mine").await;
        sqlx::query("UPDATE user_sessions SET authenticated_at = now() - interval '1 hour' WHERE user_id = $1")
            .bind(me.user_id)
            .execute(&world.db.pool)
            .await
            .unwrap();

        let (to_google, wrong_account) =
            session_flow(&world, "/auth/reauth/google", &me.token, json!({"sub": "someone-else"})).await;
        assert_eq!((query_of(&to_google, "prompt").as_str(), query_of(&to_google, "max_age").as_str()), ("login", "0"));
        assert_eq!(wrong_account, format!("{APP}/settings?error=reauth_wrong_account"));
        let (_, stale_login) =
            session_flow(&world, "/auth/reauth/google", &me.token, json!({"sub": "mine", "auth_time": now() - 3600})).await;
        assert_eq!(stale_login, format!("{APP}/settings?error=reauth_failed"));
        let (_, no_auth_time) = session_flow(&world, "/auth/reauth/google", &me.token, json!({"sub": "mine", "auth_time": null})).await;
        assert_eq!(no_auth_time, format!("{APP}/settings?error=reauth_failed"));

        let (_, target) = session_flow(&world, "/auth/reauth/google", &me.token, json!({"sub": "mine"})).await;
        let path = format!("/auth/complete?ticket={}", query_of(&target, "ticket"));
        let done = send_raw(&world.app, Method::GET, &path, Some(&me.token), None, None).await;

        assert_eq!(location(&done.1), format!("{APP}/settings?reauth=ok"));
        let fresh: bool = sqlx::query_scalar("SELECT authenticated_at > now() - interval '1 minute' FROM user_sessions WHERE user_id = $1")
            .bind(me.user_id)
            .fetch_one(&world.db.pool)
            .await
            .unwrap();
        assert!(fresh);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn link_and_reauth_need_a_session_to_start() {
        let world = world(&[]).await;

        for path in ["/auth/google/link", "/auth/reauth/google"] {
            assert_eq!(get(&world.app, path, None).await.0, StatusCode::UNAUTHORIZED, "{path}");
        }
    }
}
