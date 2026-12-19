use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use serde_json::json;

// ai: claude-sonnet-5-5 | 2026-12-17
/// One entry of a 422 body, FastAPI's `{"loc": [...], "msg": ..., "type": ...}`.
#[derive(Debug, Serialize)]
pub struct FieldIssue {
    loc: Vec<String>,
    msg: String,
    #[serde(rename = "type")]
    kind: &'static str,
}

impl FieldIssue {
    /// `place` is where FastAPI says the problem is: "body", "query" or "path".
    pub fn new(place: &str, msg: impl Into<String>) -> Self {
        Self { loc: vec![place.to_owned()], msg: msg.into(), kind: "value_error" }
    }

    /// A problem with one named field of the JSON body.
    pub fn body_field(field: &str, msg: impl Into<String>) -> Self {
        Self { loc: vec!["body".to_owned(), field.to_owned()], msg: msg.into(), kind: "value_error" }
    }
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// What a handler can fail with. Bodies use FastAPI's shapes, because the frontend
/// reads `response.data.detail`: a string for the app's own errors, a list for a 422.
#[derive(Debug)]
pub enum ApiError {
    NotSignedIn,
    /// `{"detail": "<message>"}` with this status.
    Detail(StatusCode, String),
    Validation(Vec<FieldIssue>),
    /// 429 `too_many_attempts` with a `Retry-After` of this many seconds.
    TooManyAttempts { retry_after_seconds: i64 },
    Database(sqlx::Error),
}

impl ApiError {
    pub fn not_found(message: &str) -> Self {
        Self::Detail(StatusCode::NOT_FOUND, message.to_owned())
    }

    pub fn conflict(message: &str) -> Self {
        Self::Detail(StatusCode::CONFLICT, message.to_owned())
    }

    pub fn forbidden(message: &str) -> Self {
        Self::Detail(StatusCode::FORBIDDEN, message.to_owned())
    }

    pub fn bad_request(message: &str) -> Self {
        Self::Detail(StatusCode::BAD_REQUEST, message.to_owned())
    }

    /// A 422 about one body field.
    pub fn invalid_field(field: &str, message: &str) -> Self {
        Self::Validation(vec![FieldIssue::body_field(field, message)])
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

/// True when Postgres refused the statement for a unique-constraint violation. The
/// constraint (not a pre-check) is the arbiter, so two concurrent requests can't both win.
pub fn is_unique_violation(error: &sqlx::Error) -> bool {
    error.as_database_error().is_some_and(|database| database.is_unique_violation())
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        match self {
            // Same message as the Python backend's NotSignedInError handler.
            Self::NotSignedIn => {
                (StatusCode::UNAUTHORIZED, Json(json!({"detail": "Not signed in."}))).into_response()
            }
            Self::Detail(status, message) => (status, Json(json!({"detail": message}))).into_response(),
            Self::Validation(issues) => {
                (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({"detail": issues}))).into_response()
            }
            Self::TooManyAttempts { retry_after_seconds } => (
                StatusCode::TOO_MANY_REQUESTS,
                [(axum::http::header::RETRY_AFTER, retry_after_seconds.to_string())],
                Json(json!({"detail": "too_many_attempts"})),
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
