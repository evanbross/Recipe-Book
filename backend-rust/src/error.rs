use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;

// ai: claude-sonnet-5-5 | 2026-12-17
/// What a handler can fail with. Bodies use FastAPI's `{"detail": ...}` shape, because
/// the frontend reads `response.data.detail`.
#[derive(Debug)]
pub enum ApiError {
    NotSignedIn,
    Database(sqlx::Error),
}

impl From<sqlx::Error> for ApiError {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        match self {
            // Same message as the Python backend's NotSignedInError handler.
            Self::NotSignedIn => (
                StatusCode::UNAUTHORIZED,
                Json(json!({"detail": "Not signed in."})),
            )
                .into_response(),
            Self::Database(error) => {
                // Logged here, never returned: a database error can name tables or hosts.
                tracing::error!("database error: {error}");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"detail": "Internal server error."})),
                )
                    .into_response()
            }
        }
    }
}
