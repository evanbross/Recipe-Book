use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

use crate::app::AppState;

// ai: claude-sonnet-5-5 | 2026-12-17
/// Whether a write with this `Origin` header must be refused. Mirrors `_refuse_foreign_writes`
/// in backend/app/main.py: the session cookie is SameSite=Lax, but every `*.localhost` dev
/// app counts as the same site, so another local app could otherwise post with this one's
/// cookie. A request with no Origin header (not a browser cross-origin one) passes, and so
/// does the capture browser extension.
fn is_foreign_write(method: &Method, origin: Option<&str>, trusted_origins: &[String]) -> bool {
    let writes = matches!(*method, Method::POST | Method::PUT | Method::PATCH | Method::DELETE);
    let Some(origin) = origin else { return false };
    writes
        && !trusted_origins.iter().any(|trusted| trusted == origin)
        && !origin.starts_with("chrome-extension://")
}

// ai: claude-sonnet-5-5 | 2026-12-17
pub async fn refuse_foreign_writes(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let origin = request.headers().get("origin").and_then(|value| value.to_str().ok());
    if is_foreign_write(request.method(), origin, &state.config.trusted_origins) {
        tracing::warn!("refused {} {} from origin {origin:?}", request.method(), request.uri().path());
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"detail": "Request from an untrusted origin."})),
        )
            .into_response();
    }
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trusted() -> Vec<String> {
        vec!["http://recipe-box.localhost".to_owned()]
    }

    #[test]
    fn refuses_a_write_from_another_origin() {
        assert!(is_foreign_write(&Method::POST, Some("http://evil.localhost"), &trusted()));
        assert!(is_foreign_write(&Method::DELETE, Some("http://evil.localhost"), &trusted()));
    }

    #[test]
    fn allows_the_app_its_extension_reads_and_requests_without_an_origin() {
        assert!(!is_foreign_write(&Method::POST, Some("http://recipe-box.localhost"), &trusted()));
        assert!(!is_foreign_write(&Method::POST, Some("chrome-extension://abcdef"), &trusted()));
        assert!(!is_foreign_write(&Method::GET, Some("http://evil.localhost"), &trusted()));
        assert!(!is_foreign_write(&Method::POST, None, &trusted()));
    }
}
