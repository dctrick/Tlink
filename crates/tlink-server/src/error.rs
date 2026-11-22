use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use tlink_protocol::ErrorResponse;

use crate::now_millis;

#[derive(Debug)]
pub struct ApiError {
    pub status:  StatusCode,
    pub message: String,
    pub path:    String,
    pub trace:   bool,
}

impl ApiError {
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self { status, message: message.into(), path: String::new(), trace: false }
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, message)
    }

    pub fn at(mut self, path: &str, trace: bool) -> Self {
        self.path  = path.to_owned();
        self.trace = trace;
        self
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = ErrorResponse {
            timestamp: now_millis(),
            status:    self.status.as_u16(),
            error:     self.status.canonical_reason().unwrap_or("Error").to_owned(),
            trace:     self.trace.then(|| self.message.clone()),
            message:   self.message,
            path:      self.path,
        };

        (self.status, Json(body)).into_response()
    }
}

pub type ApiResult<T> = Result<T, ApiError>;
