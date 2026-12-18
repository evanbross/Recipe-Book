use axum::Json;
use axum::extract::{FromRequest, FromRequestParts, Path, Query, Request};
use axum::http::request::Parts;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};

use crate::error::{ApiError, FieldIssue};

// ai: claude-sonnet-5-5 | 2026-12-17
/// A JSON request body. A malformed or ill-typed one is a 422 with FastAPI's
/// `{"detail": [{"loc", "msg", "type"}]}` shape (axum's own rejection is plain text).
pub struct ValidJson<T>(pub T);

impl<S, T> FromRequest<S> for ValidJson<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        Json::<T>::from_request(request, state)
            .await
            .map(|Json(value)| Self(value))
            .map_err(|rejection| ApiError::Validation(vec![FieldIssue::new("body", rejection.body_text())]))
    }
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// Query-string parameters, with the same 422 shape on a bad value.
pub struct ValidQuery<T>(pub T);

impl<S, T> FromRequestParts<S> for ValidQuery<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        Query::<T>::from_request_parts(parts, state)
            .await
            .map(|Query(value)| Self(value))
            .map_err(|rejection| ApiError::Validation(vec![FieldIssue::new("query", rejection.body_text())]))
    }
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// A path parameter (an id), with the same 422 shape when it isn't a valid one.
pub struct ValidPath<T>(pub T);

impl<S, T> FromRequestParts<S> for ValidPath<T>
where
    S: Send + Sync,
    T: DeserializeOwned + Send,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        Path::<T>::from_request_parts(parts, state)
            .await
            .map(|Path(value)| Self(value))
            .map_err(|rejection| ApiError::Validation(vec![FieldIssue::new("path", rejection.body_text())]))
    }
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// For PATCH bodies: tells "field absent" (`None`, leave it alone) from "field sent,
/// possibly as null" (`Some(..)`), like pydantic's `exclude_unset`. Use with
/// `#[serde(default, deserialize_with = "present")]`.
pub fn present<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}
