use axum::extract::FromRequestParts;
use axum::http::header::COOKIE;
use axum::http::request::Parts;
use axum::http::HeaderMap;
use sha2::{Digest, Sha256};
use sqlx::PgPool;

use crate::app::AppState;
use crate::error::ApiError;

/// Must match `SESSION_COOKIE_NAME` in backend/app/database/tenancy.py: the Python backend
/// sets this cookie at sign-in and the Rust API only reads it.
const SESSION_COOKIE_NAME: &str = "recipe_session";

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
fn session_token(headers: &HeaderMap) -> Option<&str> {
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
    pub async fn find_active(&self, token_hash: &str) -> Result<Option<AuthContext>, sqlx::Error> {
        let row: Option<(i32, i32, String)> = sqlx::query_as(
            "SELECT s.tenant_id, s.user_id, m.role \
             FROM user_sessions s \
             JOIN tenant_memberships m \
               ON m.user_id = s.user_id AND m.tenant_id = s.tenant_id \
             WHERE s.token_hash = $1 AND s.expires_at > now()",
        )
        .bind(token_hash)
        .fetch_optional(self.pool)
        .await?;
        Ok(row.map(|(tenant_id, user_id, role)| AuthContext {
            user_id,
            tenant_id: TenantId(tenant_id),
            role,
        }))
    }
}

impl FromRequestParts<AppState> for AuthContext {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let token = session_token(&parts.headers).ok_or(ApiError::NotSignedIn)?;
        SessionRepository::new(&state.pool)
            .find_active(&hash_session_token(token))
            .await?
            .ok_or(ApiError::NotSignedIn)
    }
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
