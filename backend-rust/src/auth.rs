use axum::extract::FromRequestParts;
use axum::http::header::COOKIE;
use axum::http::request::Parts;
use axum::http::HeaderMap;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Duration, Utc};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use std::collections::HashSet;

use crate::app::AppState;
use crate::config::AuthConfig;
use crate::error::ApiError;

/// How a session was started: `user_sessions.auth_method` (`AUTH_METHOD_*` in Python).
pub const AUTH_METHOD_GOOGLE: &str = "google";
pub const AUTH_METHOD_PASSWORD: &str = "password";
pub const AUTH_METHOD_PASSKEY: &str = "passkey";

/// Must match `SESSION_COOKIE_NAME` in backend/app/database/tenancy.py: the Python backend
/// sets this cookie at sign-in and the Rust API only reads it.
pub const SESSION_COOKIE_NAME: &str = "recipe_session";

// ai: claude-sonnet-5-5 | 2026-12-17
/// A household. Repositories take this, never a bare integer, so a household-owned table
/// can't be queried without one. The database doesn't enforce the scoping (the Python
/// backend adds `tenant_id = ...` to its ORM queries); the signature is what keeps it honest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TenantId(pub i32);

/// The household owner's role, as `tenant_memberships.role` stores it (`ROLE_OWNER` in Python).
const ROLE_OWNER: &str = "owner";

// ai: claude-sonnet-5-5 | 2026-12-17
/// Who is signed in, and the household they act for. Taking it as a handler argument is
/// what makes a route require sign-in.
#[derive(Clone, Debug)]
pub struct AuthContext {
    pub user_id: i32,
    pub tenant_id: TenantId,
    pub role: String,
    pub session_id: i32,
    /// When this session last proved who the user is (sign-in, or a re-auth).
    pub authenticated_at: DateTime<Utc>,
    /// Whether the user's email is in `AUTH_ADMIN_EMAILS`.
    pub is_admin: bool,
}

impl AuthContext {
    /// Until when sign-in methods can be changed without proving it's you again.
    pub fn reauth_valid_until(&self, window_minutes: i64) -> DateTime<Utc> {
        self.authenticated_at + Duration::minutes(window_minutes)
    }
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// A signed-in household owner. Taking it instead of `AuthContext` is what makes a route
/// owner-only (`require_owner` in backend/app/routes/households.py).
#[derive(Clone, Debug)]
pub struct OwnerContext(pub AuthContext);

impl FromRequestParts<AppState> for OwnerContext {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        let auth = AuthContext::from_request_parts(parts, state).await?;
        if auth.role == ROLE_OWNER {
            Ok(Self(auth))
        } else {
            Err(ApiError::forbidden("Only the household owner can do that."))
        }
    }
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// SHA-256 hex of the cookie token, as sessions are stored (`hash_session_token` in
/// backend/app/database/tenancy.py). The token is 256 random bits, so a fast hash is enough.
pub fn hash_session_token(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// The session token from the request's `Cookie` header(s), if present.
pub fn session_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|header| header.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find_map(|(name, value)| (name == SESSION_COOKIE_NAME).then_some(value))
        .filter(|value| !value.is_empty())
}

// ai: claude-sonnet-5-5 | 2026-12-17
pub struct SessionRepository<'a> {
    pool: &'a PgPool,
}

impl<'a> SessionRepository<'a> {
    pub fn new(pool: &'a PgPool) -> Self {
        Self { pool }
    }

    /// The live session with this token hash, if its user is still a member of the household
    /// it acts for. Mirrors `get_current_auth` in backend/app/database/tenancy.py.
    pub async fn find_active(
        &self,
        token_hash: &str,
        admin_emails: &HashSet<String>,
    ) -> Result<Option<AuthContext>, sqlx::Error> {
        let row: Option<(i32, i32, String, i32, DateTime<Utc>, String)> = sqlx::query_as(
            "SELECT s.tenant_id, s.user_id, m.role, s.id, s.authenticated_at, u.email \
             FROM user_sessions s \
             JOIN users u ON u.id = s.user_id \
             JOIN tenant_memberships m \
               ON m.user_id = s.user_id AND m.tenant_id = s.tenant_id \
             WHERE s.token_hash = $1 AND s.expires_at > now()",
        )
        .bind(token_hash)
        .fetch_optional(self.pool)
        .await?;
        Ok(row.map(|(tenant_id, user_id, role, session_id, authenticated_at, email)| AuthContext {
            user_id,
            tenant_id: TenantId(tenant_id),
            role,
            session_id,
            authenticated_at,
            is_admin: admin_emails.contains(&email.to_lowercase()),
        }))
    }
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// Who the request's session cookie says is signed in, if anyone. For handlers that take
/// the session as optional (the end of a Google link flow); the extractor is for the rest.
pub async fn authenticate(state: &AppState, headers: &HeaderMap) -> Result<Option<AuthContext>, sqlx::Error> {
    let Some(token) = session_token(headers) else {
        return Ok(None);
    };
    SessionRepository::new(&state.pool)
        .find_active(&hash_session_token(token), &state.config.auth.admin_emails)
        .await
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// The `Set-Cookie` value that signs the browser in: `set_session_cookie` in
/// backend/app/routes/auth_common.py. `Secure` only when the app is served over https.
pub fn session_cookie(token: &str, config: &AuthConfig) -> String {
    let secure = if config.public_url.starts_with("https://") { "; Secure" } else { "" };
    format!(
        "{SESSION_COOKIE_NAME}={token}; Max-Age={}; Path=/; HttpOnly; SameSite=Lax{secure}",
        config.session_lifetime_days * 86_400
    )
}

/// The `Set-Cookie` value that removes the session cookie from the browser.
pub fn clearing_cookie() -> String {
    format!("{SESSION_COOKIE_NAME}=\"\"; Max-Age=0; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Path=/; HttpOnly; SameSite=Lax")
}

// ai: claude-sonnet-5-6 | 2026-12-27
/// Holds the OAuth state in the browser that started a Web-client flow.
const OAUTH_COOKIE_NAME: &str = "recipe_oauth_state";

// ai: claude-sonnet-5-6 | 2026-12-27
/// The `Set-Cookie` value that ties an OAuth flow to this browser, for as long as the flow
/// lasts. `SameSite=Lax` still sends it on Google's redirect back.
pub fn oauth_cookie(oauth_state: &str, config: &AuthConfig) -> String {
    let secure = if config.public_url.starts_with("https://") { "; Secure" } else { "" };
    format!("{OAUTH_COOKIE_NAME}={oauth_state}; Max-Age=600; Path=/; HttpOnly; SameSite=Lax{secure}")
}

// ai: claude-sonnet-5-6 | 2026-12-27
/// Whether this browser is the one that started the flow with `oauth_state`.
pub fn started_oauth_flow(headers: &HeaderMap, oauth_state: &str) -> bool {
    headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .any(|(name, value)| name == OAUTH_COOKIE_NAME && !value.is_empty() && value == oauth_state)
}

/// The detail the frontend keys on to ask for a fresh proof of identity.
pub const REAUTH_REQUIRED: &str = "reauth_required";

/// `require_recent_auth`: the user proved who they are within the re-auth window. Guards
/// every change to how someone signs in, so a session left open on a shared computer can't
/// add the attacker's passkey.
pub fn require_recent_auth(auth: &AuthContext, config: &AuthConfig) -> Result<(), ApiError> {
    if Utc::now() > auth.reauth_valid_until(config.reauth_window_minutes) {
        return Err(ApiError::forbidden(REAUTH_REQUIRED));
    }
    Ok(())
}

/// `require_app_origin`: the request comes from the app's own pages. The global origin
/// check lets `chrome-extension://` origins write, which recipe capture needs; changing
/// sign-in methods must not be reachable that way. Browsers send `Origin` on every
/// cross-origin and every same-origin non-GET fetch, so a missing one is refused too.
/// Call it after the `AuthContext` extractor, so a signed-out request gets 401, not this 403.
pub fn require_app_origin(headers: &HeaderMap, config: &AuthConfig) -> Result<(), ApiError> {
    let origin = headers.get(axum::http::header::ORIGIN).and_then(|value| value.to_str().ok());
    if origin != Some(config.public_url.as_str()) {
        return Err(ApiError::forbidden("untrusted_origin"));
    }
    Ok(())
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// A new random token for a session cookie or an emailed link: 32 random bytes, URL-safe, as `secrets.token_urlsafe(32)`.
pub fn new_token() -> String {
    URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>())
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// Adds a session and returns the raw token for the cookie; only its hash is stored.
/// Runs on the caller's connection or transaction, which commits.
pub async fn create_session(
    connection: &mut PgConnection,
    user_id: i32,
    tenant_id: i32,
    auth_method: &str,
    lifetime_days: i64,
) -> Result<String, sqlx::Error> {
    let token = new_token();
    sqlx::query(
        "INSERT INTO user_sessions (token_hash, user_id, tenant_id, auth_method, created_at, authenticated_at, expires_at) \
         VALUES ($1, $2, $3, $4, now(), now(), now() + ($5::bigint * interval '1 day'))",
    )
    .bind(hash_session_token(&token))
    .bind(user_id)
    .bind(tenant_id)
    .bind(auth_method)
    .bind(lifetime_days)
    .execute(connection)
    .await?;
    Ok(token)
}

/// The user just proved who they are again: restart the re-auth window.
pub async fn mark_reauthenticated(connection: &mut PgConnection, session_id: i32) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE user_sessions SET authenticated_at = now() WHERE id = $1")
        .bind(session_id)
        .execute(connection)
        .await?;
    Ok(())
}

pub async fn delete_session(connection: &mut PgConnection, token: &str) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM user_sessions WHERE token_hash = $1")
        .bind(hash_session_token(token))
        .execute(connection)
        .await?;
    Ok(())
}

impl FromRequestParts<AppState> for AuthContext {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let token = session_token(&parts.headers).ok_or(ApiError::NotSignedIn)?;
        SessionRepository::new(&state.pool)
            .find_active(&hash_session_token(token), &state.config.auth.admin_emails)
            .await?
            .ok_or(ApiError::NotSignedIn)
    }
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// Signs the user out of every browser, or every one but `except_session_id` (after a
/// password change, the one that made it).
pub async fn delete_all_sessions(
    connection: &mut PgConnection,
    user_id: i32,
    except_session_id: Option<i32>,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM user_sessions WHERE user_id = $1 AND ($2::int IS NULL OR id <> $2)")
        .bind(user_id)
        .bind(except_session_id)
        .execute(connection)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(cookies: &[&str]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for cookie in cookies {
            map.append(COOKIE, HeaderValue::from_str(cookie).unwrap());
        }
        map
    }

    #[test]
    fn hash_matches_the_value_python_stores() {
        // Output of the Python backend's own hash_session_token("recipe-token").
        assert_eq!(
            hash_session_token("recipe-token"),
            "e96a9b820189a5b9b67f3d9a0a834290ee6a8cd4d3a7918e1c95c84e8268e64d"
        );
    }

    #[test]
    fn an_oauth_flow_belongs_only_to_the_browser_holding_its_state() {
        let map = headers(&["theme=dark; recipe_oauth_state=abc"]);

        assert!(started_oauth_flow(&map, "abc"));
        assert!(!started_oauth_flow(&map, "other"));
        assert!(!started_oauth_flow(&headers(&[]), "abc"));
        assert!(!started_oauth_flow(&headers(&["recipe_oauth_state="]), ""));
    }

    #[test]
    fn finds_the_token_among_other_cookies() {
        let map = headers(&["theme=dark; recipe_session=abc123; other=x"]);

        assert_eq!(session_token(&map), Some("abc123"));
    }

    #[test]
    fn finds_the_token_in_a_second_cookie_header() {
        let map = headers(&["theme=dark", "recipe_session=abc123"]);

        assert_eq!(session_token(&map), Some("abc123"));
    }

    #[test]
    fn ignores_missing_empty_and_similarly_named_cookies() {
        assert_eq!(session_token(&headers(&[])), None);
        assert_eq!(session_token(&headers(&["recipe_session="])), None);
        assert_eq!(session_token(&headers(&["xrecipe_session=abc; recipe_sessions=abc"])), None);
    }
}
