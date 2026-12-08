//! The one error answer of the API.
//!
//! Every refusal is `{"error": {"code": "...", "message": "..."}}` with an HTTP status. `code` is
//! stable and meant for programs; `message` is for people and may change. A server-side failure is
//! logged with its full detail here and answered with a generic message, so internals (SQL, hosts,
//! file paths) never reach a client.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;

/// An error answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError {
    /// The HTTP status.
    pub status: StatusCode,
    /// The stable, machine-readable code.
    pub code: &'static str,
    /// The human-readable message.
    pub message: String,
}

impl ApiError {
    /// An error with this status, code and message.
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }

    /// The database could not be reached or failed: `503`, worth retrying.
    pub fn database_unavailable(error: &siphon_sbc_core::error::Error) -> Self {
        tracing::error!(%error, "database unavailable");
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "database_unavailable",
            "the database is not available",
        )
    }
}

#[derive(Serialize)]
struct Body<'a> {
    error: Detail<'a>,
}

#[derive(Serialize)]
struct Detail<'a> {
    code: &'a str,
    message: &'a str,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = Body {
            error: Detail {
                code: self.code,
                message: &self.message,
            },
        };
        (self.status, Json(body)).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_error_renders_its_code_and_message_under_error() {
        let response =
            ApiError::new(StatusCode::CONFLICT, "taken", "the name is taken").into_response();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let bytes = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            body,
            serde_json::json!({"error": {"code": "taken", "message": "the name is taken"}})
        );
    }

    #[test]
    fn a_database_failure_hides_its_detail() {
        let error =
            siphon_sbc_core::error::Error::ConfigInvalid("password=secret host=db.internal".into());
        let answer = ApiError::database_unavailable(&error);
        assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(answer.code, "database_unavailable");
        assert!(!answer.message.contains("secret"));
        assert!(!answer.message.contains("db.internal"));
    }
}
