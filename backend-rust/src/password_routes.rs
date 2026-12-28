//! Password sign-in: log in, register by verified email, reset, re-confirm, set and remove.
//! Port of backend/app/routes/auth_password.py and `PasswordService` in
//! backend/app/services/sign_in_methods.py.
//!
//! The throttle counts failed attempts per email address (known or not, so it doesn't reveal
//! which addresses have accounts), which means a failed attempt must be *committed* even
//! though the request is answered with an error.

use axum::extract::State;
use axum::http::header::SET_COOKIE;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Duration, Utc};
use serde::Deserialize;
use sqlx::{Connection, PgConnection};

use crate::account_email::{EmailKind, EmailToSend, SendError, reset_password_link, send_account_email, verify_email_link};
use crate::app::AppState;
use crate::auth::{
    AUTH_METHOD_PASSWORD, AuthContext, create_session, delete_all_sessions, hash_session_token, mark_reauthenticated, new_token,
    require_app_origin, require_recent_auth, session_cookie,
};
use crate::config::AuthConfig;
use crate::error::{ApiError, FieldIssue, is_unique_violation};
use crate::extract::ValidJson;
use crate::households::normalized_email;
use crate::passwords::{self, WeakPassword};
use crate::sign_in::{self, SignInError};

const LOGIN_FAILURE_LIMIT: usize = 5;
const LOGIN_FAILURE_WINDOW: Duration = Duration::minutes(15);
const EMAIL_LIMIT_PER_HOUR: i64 = 3;
const REGISTER_TOKEN_LIFETIME: Duration = Duration::hours(24);
const RESET_TOKEN_LIFETIME: Duration = Duration::hours(1);
const PURPOSE_REGISTER: &str = "register";
const PURPOSE_PASSWORD_RESET: &str = "password_reset";
const INVALID_CREDENTIALS: &str = "invalid_credentials";

// ai: claude-sonnet-5-5 | 2026-12-18
#[derive(Debug)]
enum CheckError {
    /// Too many recent failures; the number is the seconds until another try.
    Throttled(i64),
    /// Wrong password, or an unknown address; deliberately one error.
    Invalid,
    /// The password was right but the address was never verified.
    Unverified,
    Database(sqlx::Error),
}

impl From<sqlx::Error> for CheckError {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

/// The user's row, as far as a password check needs it.
#[derive(sqlx::FromRow)]
struct Account {
    id: i32,
    email: String,
    email_verified_at: Option<DateTime<Utc>>,
}

async fn raise_if_throttled(connection: &mut PgConnection, email: &str) -> Result<(), CheckError> {
    // A soft limit: two attempts racing past the check can make it 6, not 5. Good enough for
    // slowing guessing; not worth serialising every sign-in.
    let failures: Vec<DateTime<Utc>> = sqlx::query_scalar(
        "SELECT created_at FROM login_attempts \
         WHERE email = $1 AND NOT succeeded AND created_at > $2 \
         ORDER BY created_at DESC LIMIT $3",
    )
    .bind(email)
    .bind(Utc::now() - LOGIN_FAILURE_WINDOW)
    .bind(LOGIN_FAILURE_LIMIT as i64)
    .fetch_all(connection)
    .await?;
    if failures.len() < LOGIN_FAILURE_LIMIT {
        return Ok(());
    }
    // Allowed again once the oldest of the last LIMIT failures leaves the window.
    let reopens_at = failures[LOGIN_FAILURE_LIMIT - 1] + LOGIN_FAILURE_WINDOW;
    let retry_after = ((reopens_at - Utc::now()).num_seconds() + 1).max(1);
    tracing::info!("Password sign-in throttled for an address ({} failures).", failures.len());
    Err(CheckError::Throttled(retry_after))
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// `PasswordService._check`: records the attempt either way; the caller commits even when
/// this fails with `Invalid` or `Unverified`, or the throttle never sees the failure.
async fn check(connection: &mut PgConnection, email: &str, account: Option<Account>, password: &str) -> Result<i32, CheckError> {
    raise_if_throttled(connection, email).await?;
    let stored: Option<String> = match &account {
        Some(account) => {
            sqlx::query_scalar("SELECT password_hash FROM password_credentials WHERE user_id = $1")
                .bind(account.id)
                .fetch_optional(&mut *connection)
                .await?
        }
        None => None,
    };
    // Always runs one argon2 verify, so an unknown address costs the same time as a wrong password.
    let ok = passwords::verify_or_burn_time(stored.as_deref(), password).await;
    sqlx::query("INSERT INTO login_attempts (email, succeeded, created_at) VALUES ($1, $2, now())")
        .bind(email)
        .bind(ok)
        .execute(&mut *connection)
        .await?;
    let (Some(account), Some(stored), true) = (account, stored, ok) else {
        return Err(CheckError::Invalid);
    };
    if passwords::needs_rehash(&stored)
        && let Ok(upgraded) = passwords::hash(password).await
    {
        sqlx::query("UPDATE password_credentials SET password_hash = $1, updated_at = now() WHERE user_id = $2")
            .bind(upgraded)
            .bind(account.id)
            .execute(&mut *connection)
            .await?;
        tracing::info!("Rehashed the password of user {} with current parameters.", account.id);
    }
    if account.email_verified_at.is_none() {
        return Err(CheckError::Unverified);
    }
    Ok(account.id)
}

async fn account_by_email(connection: &mut PgConnection, email: &str) -> Result<Option<Account>, sqlx::Error> {
    sqlx::query_as("SELECT id, email, email_verified_at FROM users WHERE email = $1").bind(email).fetch_optional(connection).await
}

fn weak(reason: WeakPassword) -> ApiError {
    ApiError::Detail(StatusCode::UNPROCESSABLE_ENTITY, format!("weak_password:{}", reason.code()))
}

fn too_many(retry_after_seconds: i64) -> ApiError {
    ApiError::TooManyAttempts { retry_after_seconds }
}

/// Failures of the email send, as the route reports them.
fn send_failure(error: SendError) -> ApiError {
    match error {
        // The relay and reason are already logged; the client only learns it failed.
        SendError::Delivery => ApiError::Detail(StatusCode::BAD_GATEWAY, "email_failed".to_owned()),
        SendError::Settings(why) => {
            tracing::error!("could not load the SMTP settings: {why:?}");
            ApiError::Database(sqlx::Error::RowNotFound)
        }
    }
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// The user proved who they are: pick the household, start a session, commit, and answer 204
/// with the cookie. A user with no household gets 403 `not_invited`, and whatever the sign-in
/// already created (e.g. a newly verified account) stays.
async fn finish_sign_in(
    state: &AppState,
    mut transaction: sqlx::Transaction<'_, sqlx::Postgres>,
    user_id: i32,
    method: &str,
) -> Result<Response, ApiError> {
    let email: String = sqlx::query_scalar("SELECT email FROM users WHERE id = $1").bind(user_id).fetch_one(&mut *transaction).await?;
    let config = &state.config.auth;
    let tenant_id = match sign_in::resolve_household(&mut transaction, config, user_id, &email).await {
        Ok(tenant_id) => tenant_id,
        Err(SignInError::Refused(refusal)) => {
            transaction.commit().await?;
            tracing::info!("Sign-in of user {user_id} refused ({}).", refusal.code());
            return Err(ApiError::forbidden(refusal.code()));
        }
        Err(other) => return Err(other.into()),
    };
    let token = create_session(&mut transaction, user_id, tenant_id, method, config.session_lifetime_days).await?;
    transaction.commit().await?;
    Ok((StatusCode::NO_CONTENT, [(SET_COOKIE, session_cookie(&token, config))]).into_response())
}

// ── request bodies ────────────────────────────────────────────────────────────

/// `Password` in schemas.py: 1-1024 characters. The 12-256 rule lives in `passwords` so a
/// short one comes back as `weak_password:too_short`, not a generic validation error.
fn password_field(raw: String) -> Result<String, ApiError> {
    match raw.chars().count() {
        0 => Err(ApiError::invalid_field("password", "String should have at least 1 character")),
        1..=1024 => Ok(raw),
        _ => Err(ApiError::invalid_field("password", "String should have at most 1024 characters")),
    }
}

fn token_field(raw: String) -> Result<String, ApiError> {
    match raw.chars().count() {
        0 => Err(ApiError::invalid_field("token", "String should have at least 1 character")),
        1..=200 => Ok(raw),
        _ => Err(ApiError::invalid_field("token", "String should have at most 200 characters")),
    }
}

#[derive(Deserialize)]
pub struct PasswordLogin {
    email: String,
    password: String,
}

#[derive(Deserialize)]
pub struct Register {
    email: String,
    password: String,
    display_name: Option<String>,
}

#[derive(Deserialize)]
pub struct Forgot {
    email: String,
}

#[derive(Deserialize)]
pub struct Reset {
    token: String,
    password: String,
}

#[derive(Deserialize)]
pub struct TokenBody {
    token: String,
}

#[derive(Deserialize)]
pub struct PasswordBody {
    password: String,
}

// ── public ────────────────────────────────────────────────────────────────────

pub async fn password_login(State(state): State<AppState>, ValidJson(body): ValidJson<PasswordLogin>) -> Result<Response, ApiError> {
    let email = normalized_email(&body.email)?;
    let password = password_field(body.password)?;
    let mut transaction = state.pool.begin().await?;
    let account = account_by_email(&mut transaction, &email).await?;
    match check(&mut transaction, &email, account, &password).await {
        Ok(user_id) => finish_sign_in(&state, transaction, user_id, AUTH_METHOD_PASSWORD).await,
        Err(CheckError::Throttled(seconds)) => Err(too_many(seconds)),
        Err(failure @ (CheckError::Invalid | CheckError::Unverified)) => {
            // Keep the recorded failure: it is what the throttle counts.
            transaction.commit().await?;
            Err(match failure {
                CheckError::Unverified => ApiError::forbidden("unverified_email"),
                _ => ApiError::Detail(StatusCode::UNAUTHORIZED, INVALID_CREDENTIALS.to_owned()),
            })
        }
        Err(CheckError::Database(error)) => Err(error.into()),
    }
}

/// Addresses that already got their hourly share of account emails. Every account email
/// carries a token, so the token table doubles as the send log.
async fn email_quota_left(connection: &mut PgConnection, email: &str) -> Result<bool, sqlx::Error> {
    let sent: i64 = sqlx::query_scalar("SELECT count(*) FROM email_tokens WHERE email = $1 AND created_at > now() - interval '1 hour'")
        .bind(email)
        .fetch_one(connection)
        .await?;
    if sent >= EMAIL_LIMIT_PER_HOUR {
        tracing::warn!("Account email not sent: hourly limit reached for an address.");
        return Ok(false);
    }
    Ok(true)
}

/// Stores a new single-use token and returns the raw one, which only ever leaves in the email.
async fn new_email_token(
    connection: &mut PgConnection,
    purpose: &str,
    email: &str,
    lifetime: Duration,
    user_id: Option<i32>,
    password_hash: Option<&str>,
    display_name: Option<&str>,
) -> Result<String, sqlx::Error> {
    let token = new_token();
    let now = Utc::now();
    sqlx::query(
        "INSERT INTO email_tokens (token_hash, purpose, email, user_id, password_hash, display_name, created_at, expires_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(hash_session_token(&token))
    .bind(purpose)
    .bind(email)
    .bind(user_id)
    .bind(password_hash)
    .bind(display_name)
    .bind(now)
    .bind(now + lifetime)
    .execute(connection)
    .await?;
    Ok(token)
}

#[derive(sqlx::FromRow)]
struct ConsumedToken {
    email: String,
    user_id: Option<i32>,
    password_hash: Option<String>,
    display_name: Option<String>,
}

/// Marks a token used, atomically: of two clicks racing, exactly one wins. `None` for an
/// unknown, already used, expired or wrong-purpose token.
async fn consume_token(connection: &mut PgConnection, token: &str, purpose: &str) -> Result<Option<ConsumedToken>, sqlx::Error> {
    sqlx::query_as(
        "UPDATE email_tokens SET used_at = now() \
         WHERE token_hash = $1 AND purpose = $2 AND used_at IS NULL AND expires_at > now() \
         RETURNING email, user_id, password_hash, display_name",
    )
    .bind(hash_session_token(token))
    .bind(purpose)
    .fetch_optional(connection)
    .await
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// Validates the password and decides which email to send. `None` when this address has had
/// its hourly share of emails (the route still says 202).
async fn start_registration(
    connection: &mut PgConnection,
    config: &AuthConfig,
    email: &str,
    password: &str,
    display_name: Option<&str>,
) -> Result<Option<EmailToSend>, ApiError> {
    passwords::validate_new(password, email).map_err(weak)?;
    // Hash before branching, so both branches cost the same time.
    let password_hash = passwords::hash(password).await.map_err(|error| {
        tracing::error!("could not hash a password: {error}");
        ApiError::Database(sqlx::Error::RowNotFound)
    })?;
    if !email_quota_left(connection, email).await? {
        return Ok(None);
    }
    if let Some(account) = account_by_email(connection, email).await? {
        let token = new_email_token(connection, PURPOSE_PASSWORD_RESET, email, RESET_TOKEN_LIFETIME, Some(account.id), None, None).await?;
        return Ok(Some(EmailToSend {
            kind: EmailKind::AlreadyRegistered,
            to: email.to_owned(),
            link: reset_password_link(config, &token),
        }));
    }
    let token =
        new_email_token(connection, PURPOSE_REGISTER, email, REGISTER_TOKEN_LIFETIME, None, Some(&password_hash), display_name).await?;
    Ok(Some(EmailToSend { kind: EmailKind::Verification, to: email.to_owned(), link: verify_email_link(config, &token) }))
}

/// Always 202, whether or not the address has an account; the email says which.
pub async fn register(State(state): State<AppState>, ValidJson(body): ValidJson<Register>) -> Result<StatusCode, ApiError> {
    let email = normalized_email(&body.email)?;
    let password = password_field(body.password)?;
    let display_name = match body.display_name.map(|name| name.trim().to_owned()) {
        Some(name) if name.chars().count() > 200 => {
            return Err(ApiError::Validation(vec![FieldIssue::body_field("display_name", "String should have at most 200 characters")]));
        }
        Some(name) if !name.is_empty() => Some(name),
        _ => None,
    };
    let mut transaction = state.pool.begin().await?;
    let to_send = start_registration(&mut transaction, &state.config.auth, &email, &password, display_name.as_deref()).await?;
    transaction.commit().await?;
    send_account_email(&state.pool, &state.config.mail, to_send).await.map_err(send_failure)?;
    Ok(StatusCode::ACCEPTED)
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// Follows a verification link: creates the user and their password. If the address got an
/// account in the meantime (e.g. through Google), the password is added to it only when it
/// has none. `Ok(None)`: the token is unknown, used, expired, or no longer usable.
async fn complete_registration(connection: &mut PgConnection, token: &str) -> Result<Option<i32>, sqlx::Error> {
    let Some(row) = consume_token(&mut *connection, token, PURPOSE_REGISTER).await? else {
        return Ok(None);
    };
    let Some(password_hash) = row.password_hash else {
        return Ok(None);
    };
    let mut savepoint = connection.begin().await?;
    let inserted = sqlx::query_scalar(
        "INSERT INTO users (email, display_name, created_at, email_verified_at) \
         VALUES ($1, $2, now() AT TIME ZONE 'UTC', now()) RETURNING id",
    )
    .bind(&row.email)
    .bind(&row.display_name)
    .fetch_one(&mut *savepoint)
    .await;
    let user_id: i32 = match inserted {
        Ok(user_id) => {
            savepoint.commit().await?;
            user_id
        }
        Err(error) if is_unique_violation(&error) => {
            savepoint.rollback().await?;
            let existing: Option<i32> = sqlx::query_scalar("SELECT id FROM users WHERE email = $1 FOR UPDATE")
                .bind(&row.email)
                .fetch_optional(&mut *connection)
                .await?;
            let Some(existing) = existing else {
                return Ok(None);
            };
            let has_password: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM password_credentials WHERE user_id = $1)")
                .bind(existing)
                .fetch_one(&mut *connection)
                .await?;
            if has_password {
                return Ok(None);
            }
            sqlx::query("UPDATE users SET email_verified_at = now() WHERE id = $1 AND email_verified_at IS NULL")
                .bind(existing)
                .execute(&mut *connection)
                .await?;
            existing
        }
        Err(error) => return Err(error),
    };
    sqlx::query("INSERT INTO password_credentials (user_id, password_hash, created_at, updated_at) VALUES ($1, $2, now(), now())")
        .bind(user_id)
        .bind(password_hash)
        .execute(connection)
        .await?;
    tracing::info!("User {user_id} completed password registration.");
    Ok(Some(user_id))
}

/// Follows the verification link: creates the account and signs in.
pub async fn verify_email(State(state): State<AppState>, ValidJson(body): ValidJson<TokenBody>) -> Result<Response, ApiError> {
    let token = token_field(body.token)?;
    let mut transaction = state.pool.begin().await?;
    match complete_registration(&mut transaction, &token).await? {
        Some(user_id) => finish_sign_in(&state, transaction, user_id, AUTH_METHOD_PASSWORD).await,
        None => {
            transaction.rollback().await?;
            Err(ApiError::bad_request("invalid_token"))
        }
    }
}

pub async fn forgot_password(State(state): State<AppState>, ValidJson(body): ValidJson<Forgot>) -> Result<StatusCode, ApiError> {
    let email = normalized_email(&body.email)?;
    let mut transaction = state.pool.begin().await?;
    // An unknown address, or one over its hourly quota, gets the same 202 as a known one.
    let to_send = match account_by_email(&mut transaction, &email).await? {
        Some(account) if email_quota_left(&mut transaction, &email).await? => {
            let token =
                new_email_token(&mut transaction, PURPOSE_PASSWORD_RESET, &email, RESET_TOKEN_LIFETIME, Some(account.id), None, None)
                    .await?;
            Some(EmailToSend { kind: EmailKind::PasswordReset, to: email.clone(), link: reset_password_link(&state.config.auth, &token) })
        }
        _ => None,
    };
    transaction.commit().await?;
    send_account_email(&state.pool, &state.config.mail, to_send).await.map_err(send_failure)?;
    Ok(StatusCode::ACCEPTED)
}

async fn store_password(connection: &mut PgConnection, user_id: i32, password: &str) -> Result<(), ApiError> {
    let password_hash = passwords::hash(password).await.map_err(|error| {
        tracing::error!("could not hash a password: {error}");
        ApiError::Database(sqlx::Error::RowNotFound)
    })?;
    sqlx::query(
        "INSERT INTO password_credentials (user_id, password_hash, created_at, updated_at) VALUES ($1, $2, now(), now()) \
         ON CONFLICT (user_id) DO UPDATE SET password_hash = EXCLUDED.password_hash, updated_at = now()",
    )
    .bind(user_id)
    .bind(password_hash)
    .execute(connection)
    .await?;
    Ok(())
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// Sets a new password from a reset link and signs the user out everywhere. The caller rolls
/// back on any `Err`, so a weak password doesn't use up the link.
async fn complete_reset(connection: &mut PgConnection, token: &str, new_password: &str) -> Result<(), ApiError> {
    let Some(row) = consume_token(&mut *connection, token, PURPOSE_PASSWORD_RESET).await? else {
        return Err(ApiError::bad_request("invalid_token"));
    };
    let user: Option<(i32, String)> = match row.user_id {
        Some(user_id) => sqlx::query_as("SELECT id, email FROM users WHERE id = $1").bind(user_id).fetch_optional(&mut *connection).await?,
        None => None,
    };
    let Some((user_id, email)) = user else {
        return Err(ApiError::bad_request("invalid_token"));
    };
    passwords::validate_new(new_password, &email).map_err(weak)?;
    store_password(&mut *connection, user_id, new_password).await?;
    // Following the link proved they read this inbox.
    sqlx::query("UPDATE users SET email_verified_at = now() WHERE id = $1 AND email_verified_at IS NULL")
        .bind(user_id)
        .execute(&mut *connection)
        .await?;
    // Any other reset link still in that inbox is now stale.
    sqlx::query("UPDATE email_tokens SET used_at = now() WHERE user_id = $1 AND purpose = $2 AND used_at IS NULL")
        .bind(user_id)
        .bind(PURPOSE_PASSWORD_RESET)
        .execute(&mut *connection)
        .await?;
    delete_all_sessions(connection, user_id, None).await?;
    tracing::info!("User {user_id} reset their password; all sessions ended.");
    Ok(())
}

/// Sets a new password from a reset link. Ends every session; the user signs in again.
pub async fn reset_password(State(state): State<AppState>, ValidJson(body): ValidJson<Reset>) -> Result<StatusCode, ApiError> {
    let token = token_field(body.token)?;
    let password = password_field(body.password)?;
    let mut transaction = state.pool.begin().await?;
    // Dropped without commit on any error, which rolls back: the link stays usable for a better password.
    complete_reset(&mut transaction, &token, &password).await?;
    transaction.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

// ── signed in ─────────────────────────────────────────────────────────────────

/// Re-confirms the signed-in user's own password. Throttled like sign-in.
pub async fn reauth_password(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidJson(body): ValidJson<PasswordBody>,
) -> Result<StatusCode, ApiError> {
    let password = password_field(body.password)?;
    let mut transaction = state.pool.begin().await?;
    let account: Option<Account> = sqlx::query_as("SELECT id, email, email_verified_at FROM users WHERE id = $1")
        .bind(auth.user_id)
        .fetch_optional(&mut *transaction)
        .await?;
    let Some(account) = account else {
        return Err(ApiError::Detail(StatusCode::UNAUTHORIZED, INVALID_CREDENTIALS.to_owned()));
    };
    let email = account.email.clone();
    match check(&mut transaction, &email, Some(account), &password).await {
        Ok(_) => {
            mark_reauthenticated(&mut transaction, auth.session_id).await?;
            transaction.commit().await?;
            Ok(StatusCode::NO_CONTENT)
        }
        Err(CheckError::Throttled(seconds)) => Err(too_many(seconds)),
        Err(CheckError::Invalid | CheckError::Unverified) => {
            transaction.commit().await?;
            Err(ApiError::Detail(StatusCode::UNAUTHORIZED, INVALID_CREDENTIALS.to_owned()))
        }
        Err(CheckError::Database(error)) => Err(error.into()),
    }
}

/// Sets or changes the password. Signs out every other browser.
pub async fn set_password(
    State(state): State<AppState>,
    headers: HeaderMap,
    auth: AuthContext,
    ValidJson(body): ValidJson<PasswordBody>,
) -> Result<StatusCode, ApiError> {
    require_app_origin(&headers, &state.config.auth)?;
    require_recent_auth(&auth, &state.config.auth)?;
    let password = password_field(body.password)?;
    let mut transaction = state.pool.begin().await?;
    let email: String = sqlx::query_scalar("SELECT email FROM users WHERE id = $1").bind(auth.user_id).fetch_one(&mut *transaction).await?;
    passwords::validate_new(&password, &email).map_err(weak)?;
    store_password(&mut transaction, auth.user_id, &password).await?;
    delete_all_sessions(&mut transaction, auth.user_id, Some(auth.session_id)).await?;
    transaction.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn remove_password(State(state): State<AppState>, headers: HeaderMap, auth: AuthContext) -> Result<StatusCode, ApiError> {
    require_app_origin(&headers, &state.config.auth)?;
    require_recent_auth(&auth, &state.config.auth)?;
    let mut transaction = state.pool.begin().await?;
    let has_password: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM password_credentials WHERE user_id = $1)")
        .bind(auth.user_id)
        .fetch_one(&mut *transaction)
        .await?;
    if !has_password {
        return Err(ApiError::not_found("not_found"));
    }
    if !sign_in::has_another_method(&mut transaction, auth.user_id).await? {
        return Err(ApiError::conflict("last_method"));
    }
    sqlx::query("DELETE FROM password_credentials WHERE user_id = $1").bind(auth.user_id).execute(&mut *transaction).await?;
    transaction.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

pub fn routes() -> axum::Router<AppState> {
    use axum::routing::{post, put};
    axum::Router::new()
        .route("/auth/password/login", post(password_login))
        .route("/auth/password/register", post(register))
        .route("/auth/password/verify", post(verify_email))
        .route("/auth/password/forgot", post(forgot_password))
        .route("/auth/password/reset", post(reset_password))
        .route("/auth/reauth/password", post(reauth_password))
        .route("/auth/password", put(set_password).delete(remove_password))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::Router;
    use axum::http::Method;
    use serde_json::{Value, json};

    use super::*;
    use crate::config::{RuntimeConfig, test_auth, test_mail};
    use crate::mail::fake::{Inbox, relay};
    use crate::test_support::{TestDatabase, get, send, send_raw};

    const APP: &str = "http://recipe-box.localhost";
    const GOOD: &str = "correct horse battery";

    struct World {
        db: TestDatabase,
        app: Router,
        inbox: Inbox,
    }

    async fn world(allowed: &[&str], relay_port: Option<u16>) -> World {
        let db = TestDatabase::fresh().await;
        let (port, inbox) = relay(None).await;
        let mut state = db.state();
        let mut auth = test_auth();
        auth.allowed_emails = allowed.iter().map(|email| (*email).to_owned()).collect();
        let mut mail = test_mail();
        mail.smtp_defaults.port = relay_port.unwrap_or(port);
        state.config = Arc::new(RuntimeConfig { auth, mail, ..(*state.config).clone() });
        World { app: crate::app::router(state), db, inbox }
    }

    async fn post(world: &World, path: &str, body: Value) -> (StatusCode, Value) {
        send(&world.app, Method::POST, path, None, None, Some(body)).await
    }

    /// The `token=` value in the one email the relay got, undoing quoted-printable line wraps.
    fn emailed_token(world: &World, which: usize) -> String {
        let inbox = world.inbox.lock().unwrap();
        let text = inbox[which].replace("=\n", "").replace("=3D", "=");
        let after = text.split("token=").nth(1).unwrap_or_else(|| panic!("no token in {text}"));
        after.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect()
    }

    fn cookie(headers: &axum::http::HeaderMap) -> Option<String> {
        let value = headers.get(SET_COOKIE)?.to_str().ok()?;
        value.split(';').next()?.strip_prefix("recipe_session=").map(str::to_owned)
    }

    /// A verified user with a password, in a household.
    async fn account(world: &World, email: &str, password: &str) -> (i32, i32) {
        let household = world.db.household(&format!("h-{email}")).await;
        let user_id = world.db.member(household, email).await;
        sqlx::query("UPDATE users SET email_verified_at = now() WHERE id = $1").bind(user_id).execute(&world.db.pool).await.unwrap();
        sqlx::query("INSERT INTO password_credentials (user_id, password_hash, created_at, updated_at) VALUES ($1, $2, now(), now())")
            .bind(user_id)
            .bind(passwords::hash_blocking(password).unwrap())
            .execute(&world.db.pool)
            .await
            .unwrap();
        (user_id, household)
    }

    async fn login(world: &World, email: &str, password: &str) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        send_raw(&world.app, Method::POST, "/auth/password/login", None, None, Some(json!({"email": email, "password": password}))).await
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn registering_by_email_creates_the_account_only_after_the_link_is_followed() {
        let world = world(&["new@example.com"], None).await;

        let (status, _) =
            post(&world, "/auth/password/register", json!({"email": " New@Example.com ", "password": GOOD, "display_name": "  Newbie  "}))
                .await;

        assert_eq!(status, StatusCode::ACCEPTED);
        let users: i64 = sqlx::query_scalar("SELECT count(*) FROM users").fetch_one(&world.db.pool).await.unwrap();
        assert_eq!(users, 0, "nothing exists until the address is proven");
        assert_eq!(world.inbox.lock().unwrap().len(), 1);
        assert!(world.inbox.lock().unwrap()[0].contains("within 24 hours"));
        let token = emailed_token(&world, 0);
        // The raw token is never stored.
        let stored: Vec<String> = sqlx::query_scalar("SELECT token_hash FROM email_tokens").fetch_all(&world.db.pool).await.unwrap();
        assert_eq!(stored, [hash_session_token(&token)]);

        let (status, headers, _) =
            send_raw(&world.app, Method::POST, "/auth/password/verify", None, None, Some(json!({"token": token}))).await;

        assert_eq!(status, StatusCode::NO_CONTENT);
        let session = cookie(&headers).expect("signed in");
        let (_, me) = get(&world.app, "/auth/me", Some(&session)).await;
        assert_eq!(
            (me["user"]["email"].as_str(), me["user"]["display_name"].as_str(), me["role"].as_str()),
            (Some("new@example.com"), Some("Newbie"), Some("owner"))
        );
        let verified: bool = sqlx::query_scalar("SELECT email_verified_at IS NOT NULL FROM users").fetch_one(&world.db.pool).await.unwrap();
        assert!(verified);
        let method: String = sqlx::query_scalar("SELECT auth_method FROM user_sessions").fetch_one(&world.db.pool).await.unwrap();
        assert_eq!(method, "password");
        // The link is single-use.
        let (status, body) = post(&world, "/auth/password/verify", json!({"token": emailed_token(&world, 0)})).await;
        assert_eq!((status, body), (StatusCode::BAD_REQUEST, json!({"detail": "invalid_token"})));
        // And the password works.
        assert_eq!(login(&world, "new@example.com", GOOD).await.0, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn registering_an_existing_address_sends_a_reset_link_and_still_says_202() {
        let world = world(&[], None).await;
        account(&world, "cook@example.com", GOOD).await;

        let (status, _) =
            post(&world, "/auth/password/register", json!({"email": "cook@example.com", "password": "another long password"})).await;

        assert_eq!(status, StatusCode::ACCEPTED);
        assert!(world.inbox.lock().unwrap()[0].contains("already has an account"));
        let users: i64 = sqlx::query_scalar("SELECT count(*) FROM users").fetch_one(&world.db.pool).await.unwrap();
        assert_eq!(users, 1);
        // The emailed link resets the password rather than creating anything.
        let (status, _) =
            post(&world, "/auth/password/reset", json!({"token": emailed_token(&world, 0), "password": "a brand new password"})).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(login(&world, "cook@example.com", "a brand new password").await.0, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn an_address_gets_three_account_emails_an_hour_and_the_fourth_request_still_says_202() {
        let world = world(&[], None).await;

        for _ in 0..4 {
            let (status, _) = post(&world, "/auth/password/register", json!({"email": "spam@example.com", "password": GOOD})).await;
            assert_eq!(status, StatusCode::ACCEPTED);
        }

        assert_eq!(world.inbox.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn a_weak_or_malformed_registration_is_refused_before_anything_is_stored() {
        let world = world(&[], None).await;

        let short = post(&world, "/auth/password/register", json!({"email": "a@example.com", "password": "short"})).await;
        let same = post(&world, "/auth/password/register", json!({"email": "a@example.com", "password": "A@Example.com"})).await;
        let long = post(&world, "/auth/password/register", json!({"email": "a@example.com", "password": "x".repeat(257)})).await;
        let bad_email = post(&world, "/auth/password/register", json!({"email": "nope", "password": GOOD})).await;
        let empty = post(&world, "/auth/password/register", json!({"email": "a@example.com", "password": ""})).await;
        let missing = post(&world, "/auth/password/register", json!({"email": "a@example.com"})).await;

        assert_eq!(short, (StatusCode::UNPROCESSABLE_ENTITY, json!({"detail": "weak_password:too_short"})));
        assert_eq!(same.1, json!({"detail": "weak_password:same_as_email"}));
        assert_eq!(long.1, json!({"detail": "weak_password:too_long"}));
        for (status, body) in [bad_email, empty, missing] {
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            assert!(body["detail"].is_array(), "{body}");
        }
        let tokens: i64 = sqlx::query_scalar("SELECT count(*) FROM email_tokens").fetch_one(&world.db.pool).await.unwrap();
        assert_eq!((tokens, world.inbox.lock().unwrap().len()), (0, 0));
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn when_the_relay_is_down_registration_reports_email_failed() {
        let world = world(&[], Some(1)).await;

        let (status, body) = post(&world, "/auth/password/register", json!({"email": "a@example.com", "password": GOOD})).await;

        assert_eq!((status, body), (StatusCode::BAD_GATEWAY, json!({"detail": "email_failed"})));
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn an_expired_or_made_up_verification_token_is_refused() {
        let world = world(&["new@example.com"], None).await;
        post(&world, "/auth/password/register", json!({"email": "new@example.com", "password": GOOD})).await;
        let token = emailed_token(&world, 0);
        sqlx::query("UPDATE email_tokens SET expires_at = now() - interval '1 second'").execute(&world.db.pool).await.unwrap();

        let expired = post(&world, "/auth/password/verify", json!({"token": token})).await;
        let made_up = post(&world, "/auth/password/verify", json!({"token": "nonsense"})).await;
        let wrong_purpose = post(&world, "/auth/password/reset", json!({"token": emailed_token(&world, 0), "password": GOOD})).await;

        for (status, body) in [expired, made_up, wrong_purpose] {
            assert_eq!((status, body), (StatusCode::BAD_REQUEST, json!({"detail": "invalid_token"})));
        }
        let users: i64 = sqlx::query_scalar("SELECT count(*) FROM users").fetch_one(&world.db.pool).await.unwrap();
        assert_eq!(users, 0);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn logging_in_needs_the_right_password_and_a_verified_address_and_says_nothing_more() {
        let world = world(&[], None).await;
        let (user_id, _) = account(&world, "cook@example.com", GOOD).await;

        let (status, headers, _) = login(&world, "Cook@Example.com", GOOD).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let session = cookie(&headers).unwrap();
        assert!(headers.get(SET_COOKIE).unwrap().to_str().unwrap().contains("HttpOnly"));
        assert_eq!(get(&world.app, "/auth/me", Some(&session)).await.1["user"]["id"], user_id);

        let wrong = login(&world, "cook@example.com", "wrong password here").await;
        let unknown = login(&world, "nobody@example.com", GOOD).await;
        assert_eq!(wrong.0, StatusCode::UNAUTHORIZED);
        assert_eq!(wrong.2, unknown.2, "an unknown address looks exactly like a wrong password");
        assert_eq!(serde_json::from_slice::<Value>(&wrong.2).unwrap(), json!({"detail": "invalid_credentials"}));
        assert!(cookie(&wrong.1).is_none());

        sqlx::query("UPDATE users SET email_verified_at = NULL").execute(&world.db.pool).await.unwrap();
        let unverified = login(&world, "cook@example.com", GOOD).await;
        assert_eq!(unverified.0, StatusCode::FORBIDDEN);
        assert_eq!(serde_json::from_slice::<Value>(&unverified.2).unwrap(), json!({"detail": "unverified_email"}));
        let unverified_wrong = login(&world, "cook@example.com", "wrong password here").await;
        assert_eq!(unverified_wrong.0, StatusCode::UNAUTHORIZED, "a wrong password never reveals the address is unverified");
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn five_failures_in_fifteen_minutes_lock_the_address_even_for_the_right_password() {
        let world = world(&[], None).await;
        account(&world, "cook@example.com", GOOD).await;

        for _ in 0..5 {
            assert_eq!(login(&world, "cook@example.com", "wrong password here").await.0, StatusCode::UNAUTHORIZED);
        }
        let (status, headers, body) = login(&world, "cook@example.com", GOOD).await;

        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), json!({"detail": "too_many_attempts"}));
        let retry: i64 = headers.get("retry-after").unwrap().to_str().unwrap().parse().unwrap();
        assert!((1..=900 + 1).contains(&retry), "{retry}");
        // Unknown addresses are throttled too, so the lock reveals nothing about accounts.
        for _ in 0..5 {
            login(&world, "ghost@example.com", "wrong password here").await;
        }
        assert_eq!(login(&world, "ghost@example.com", GOOD).await.0, StatusCode::TOO_MANY_REQUESTS);
        // Failures older than the window don't count.
        sqlx::query("UPDATE login_attempts SET created_at = now() - interval '16 minutes'").execute(&world.db.pool).await.unwrap();
        assert_eq!(login(&world, "cook@example.com", GOOD).await.0, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn a_user_in_no_household_who_is_not_allowlisted_is_refused_and_gets_no_session() {
        let world = world(&[], None).await;
        let user_id: i32 = sqlx::query_scalar(
            "INSERT INTO users (email, created_at, email_verified_at) VALUES ('lone@example.com', now(), now()) RETURNING id",
        )
        .fetch_one(&world.db.pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO password_credentials (user_id, password_hash, created_at, updated_at) VALUES ($1, $2, now(), now())")
            .bind(user_id)
            .bind(passwords::hash_blocking(GOOD).unwrap())
            .execute(&world.db.pool)
            .await
            .unwrap();

        let (status, headers, body) = login(&world, "lone@example.com", GOOD).await;

        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), json!({"detail": "not_invited"}));
        assert!(cookie(&headers).is_none());
        let sessions: i64 = sqlx::query_scalar("SELECT count(*) FROM user_sessions").fetch_one(&world.db.pool).await.unwrap();
        assert_eq!(sessions, 0);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn signing_in_upgrades_a_hash_made_with_weaker_parameters() {
        let world = world(&[], None).await;
        let (user_id, _) = account(&world, "cook@example.com", GOOD).await;
        let weak =
            argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, argon2::Params::new(8, 1, 1, Some(32)).unwrap());
        let old = argon2::password_hash::PasswordHasher::hash_password(&weak, GOOD.as_bytes()).unwrap().to_string();
        sqlx::query("UPDATE password_credentials SET password_hash = $1").bind(&old).execute(&world.db.pool).await.unwrap();

        assert_eq!(login(&world, "cook@example.com", GOOD).await.0, StatusCode::NO_CONTENT);

        let now: String = sqlx::query_scalar("SELECT password_hash FROM password_credentials WHERE user_id = $1")
            .bind(user_id)
            .fetch_one(&world.db.pool)
            .await
            .unwrap();
        assert_ne!(now, old);
        assert!(!passwords::needs_rehash(&now));
        assert_eq!(login(&world, "cook@example.com", GOOD).await.0, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn a_reset_link_sets_a_new_password_once_and_signs_out_everywhere() {
        let world = world(&[], None).await;
        let (user_id, household) = account(&world, "cook@example.com", GOOD).await;
        world.db.session("browser-1", user_id, household, 3600).await;
        world.db.session("browser-2", user_id, household, 3600).await;

        // An unknown address is told the same thing and gets no email.
        assert_eq!(post(&world, "/auth/password/forgot", json!({"email": "ghost@example.com"})).await.0, StatusCode::ACCEPTED);
        assert_eq!(world.inbox.lock().unwrap().len(), 0);
        assert_eq!(post(&world, "/auth/password/forgot", json!({"email": "COOK@example.com"})).await.0, StatusCode::ACCEPTED);
        let token = emailed_token(&world, 0);
        assert!(world.inbox.lock().unwrap()[0].contains("signs you out everywhere else"));

        // A weak password doesn't burn the link.
        let weak = post(&world, "/auth/password/reset", json!({"token": token, "password": "short"})).await;
        assert_eq!(weak, (StatusCode::UNPROCESSABLE_ENTITY, json!({"detail": "weak_password:too_short"})));
        let (status, _) = post(&world, "/auth/password/reset", json!({"token": token, "password": "a brand new password"})).await;

        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(get(&world.app, "/auth/me", Some("browser-1")).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(get(&world.app, "/auth/me", Some("browser-2")).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(login(&world, "cook@example.com", GOOD).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(login(&world, "cook@example.com", "a brand new password").await.0, StatusCode::NO_CONTENT);
        let again = post(&world, "/auth/password/reset", json!({"token": token, "password": "yet another password"})).await;
        assert_eq!(again, (StatusCode::BAD_REQUEST, json!({"detail": "invalid_token"})));
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn a_newer_reset_link_makes_an_older_one_stale() {
        let world = world(&[], None).await;
        account(&world, "cook@example.com", GOOD).await;
        post(&world, "/auth/password/forgot", json!({"email": "cook@example.com"})).await;
        post(&world, "/auth/password/forgot", json!({"email": "cook@example.com"})).await;
        let (first, second) = (emailed_token(&world, 0), emailed_token(&world, 1));

        let (status, _) = post(&world, "/auth/password/reset", json!({"token": second, "password": "a brand new password"})).await;
        let stale = post(&world, "/auth/password/reset", json!({"token": first, "password": "yet another password"})).await;

        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(stale.0, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn confirming_the_password_again_restarts_the_reauth_window_and_failures_are_counted() {
        let world = world(&[], None).await;
        let (user_id, household) = account(&world, "cook@example.com", GOOD).await;
        world.db.session("browser", user_id, household, 3600).await;
        sqlx::query("UPDATE user_sessions SET authenticated_at = now() - interval '1 hour'").execute(&world.db.pool).await.unwrap();
        let reauth = |password: &'static str| {
            let app = world.app.clone();
            async move { send(&app, Method::POST, "/auth/reauth/password", Some("browser"), None, Some(json!({"password": password}))).await }
        };

        assert_eq!(
            send(&world.app, Method::POST, "/auth/reauth/password", None, None, Some(json!({"password": GOOD}))).await.0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(reauth("wrong password here").await, (StatusCode::UNAUTHORIZED, json!({"detail": "invalid_credentials"})));
        let stale: bool = sqlx::query_scalar("SELECT authenticated_at < now() - interval '30 minutes' FROM user_sessions")
            .fetch_one(&world.db.pool)
            .await
            .unwrap();
        assert!(stale, "a failed re-auth doesn't refresh the proof");
        let failures: i64 =
            sqlx::query_scalar("SELECT count(*) FROM login_attempts WHERE NOT succeeded").fetch_one(&world.db.pool).await.unwrap();
        assert_eq!(failures, 1);

        assert_eq!(reauth(GOOD).await.0, StatusCode::NO_CONTENT);

        let fresh: bool = sqlx::query_scalar("SELECT authenticated_at > now() - interval '1 minute' FROM user_sessions")
            .fetch_one(&world.db.pool)
            .await
            .unwrap();
        assert!(fresh);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn changing_the_password_needs_the_app_origin_and_a_recent_proof_and_signs_out_other_browsers() {
        let world = world(&[], None).await;
        let (user_id, household) = account(&world, "cook@example.com", GOOD).await;
        world.db.session("this", user_id, household, 3600).await;
        world.db.session("other", user_id, household, 3600).await;
        let put = |token: Option<&'static str>, origin: Option<&'static str>, password: &'static str| {
            let app = world.app.clone();
            async move { send(&app, Method::PUT, "/auth/password", token, origin, Some(json!({"password": password}))).await }
        };

        assert_eq!(put(None, Some(APP), "a brand new password").await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(put(Some("this"), None, "a brand new password").await, (StatusCode::FORBIDDEN, json!({"detail": "untrusted_origin"})));
        assert_eq!(
            put(Some("this"), Some(APP), "short").await,
            (StatusCode::UNPROCESSABLE_ENTITY, json!({"detail": "weak_password:too_short"}))
        );
        sqlx::query("UPDATE user_sessions SET authenticated_at = now() - interval '11 minutes'").execute(&world.db.pool).await.unwrap();
        assert_eq!(
            put(Some("this"), Some(APP), "a brand new password").await,
            (StatusCode::FORBIDDEN, json!({"detail": "reauth_required"}))
        );
        sqlx::query("UPDATE user_sessions SET authenticated_at = now()").execute(&world.db.pool).await.unwrap();

        assert_eq!(put(Some("this"), Some(APP), "a brand new password").await.0, StatusCode::NO_CONTENT);

        assert_eq!(get(&world.app, "/auth/me", Some("this")).await.0, StatusCode::OK);
        assert_eq!(get(&world.app, "/auth/me", Some("other")).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(login(&world, "cook@example.com", "a brand new password").await.0, StatusCode::NO_CONTENT);
        assert_eq!(login(&world, "cook@example.com", GOOD).await.0, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn a_google_only_user_can_add_a_password_and_the_last_method_cannot_be_removed() {
        let world = world(&[], None).await;
        let me = world.db.signed_in("smiths", true).await;
        sqlx::query("INSERT INTO user_identities (user_id, provider, subject, email, created_at) VALUES ($1, 'google', 's', 'x@example.com', now())")
            .bind(me.user_id)
            .execute(&world.db.pool)
            .await
            .unwrap();
        let delete = || {
            let app = world.app.clone();
            let token = me.token.clone();
            async move { send(&app, Method::DELETE, "/auth/password", Some(&token), Some(APP), None).await }
        };

        assert_eq!(delete().await, (StatusCode::NOT_FOUND, json!({"detail": "not_found"})));
        let put = send(&world.app, Method::PUT, "/auth/password", Some(&me.token), Some(APP), Some(json!({"password": GOOD}))).await;
        assert_eq!(put.0, StatusCode::NO_CONTENT);
        assert_eq!(delete().await.0, StatusCode::NO_CONTENT, "Google remains");

        sqlx::query("DELETE FROM user_identities").execute(&world.db.pool).await.unwrap();
        send(&world.app, Method::PUT, "/auth/password", Some(&me.token), Some(APP), Some(json!({"password": GOOD}))).await;
        assert_eq!(delete().await, (StatusCode::CONFLICT, json!({"detail": "last_method"})));
        let (_, methods) = get(&world.app, "/auth/methods", Some(&me.token)).await;
        assert_eq!(methods["has_password"], true);
    }
}
