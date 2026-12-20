use actix_http::StatusCode;
use actix_web::http::header::ContentType;
use actix_web::HttpResponse;
use serde::Serialize;
use thiserror::Error;
use crate::error::chunk_error::ChunkError;
use crate::error::pointer_error::PointerError;

#[derive(Error, Debug, Serialize)]
pub enum IdentityError {
    #[error("identity document not found: {0}")]
    NotFound(String),
    #[error("not an identity document: {0}")]
    InvalidDocument(String),
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    #[error("app key missing: {0}")]
    AppKeyMissing(String),
    #[error("not the next key: {0}")]
    KeyMismatch(String),
    #[error("already rotated: {0}")]
    AlreadyRotated(String),
    #[error("invalid chain: {0}")]
    InvalidChain(String),
    #[error("unresolved: {0}")]
    Unresolved(String),
    #[error("network is offline: {0}")]
    NetworkOffline(String),
    #[error("no app identity: {0}")]
    NoAppIdentity(String),
    #[error("app identity does not hold the app key: {0}")]
    AppIdentityMismatch(String),
    #[error("chunk error: {0}")]
    ChunkError(ChunkError),
    #[error("pointer error: {0}")]
    PointerError(PointerError),
}

impl From<ChunkError> for IdentityError {
    fn from(value: ChunkError) -> Self {
        Self::ChunkError(value)
    }
}

impl From<PointerError> for IdentityError {
    fn from(value: PointerError) -> Self {
        Self::PointerError(value)
    }
}

impl actix_web::ResponseError for IdentityError {
    fn status_code(&self) -> StatusCode {
        match self {
            IdentityError::NotFound(_) => StatusCode::NOT_FOUND,
            IdentityError::InvalidDocument(_) => StatusCode::BAD_REQUEST,
            IdentityError::InvalidRequest(_) => StatusCode::BAD_REQUEST,
            IdentityError::AppKeyMissing(_) => StatusCode::PRECONDITION_FAILED,
            IdentityError::KeyMismatch(_) => StatusCode::FORBIDDEN,
            IdentityError::AlreadyRotated(_) => StatusCode::CONFLICT,
            IdentityError::InvalidChain(_) => StatusCode::CONFLICT,
            IdentityError::Unresolved(_) => StatusCode::SERVICE_UNAVAILABLE,
            IdentityError::NetworkOffline(_) => StatusCode::BAD_GATEWAY,
            IdentityError::NoAppIdentity(_) => StatusCode::NOT_FOUND,
            IdentityError::AppIdentityMismatch(_) => StatusCode::PRECONDITION_FAILED,
            IdentityError::ChunkError(e) => e.status_code(),
            IdentityError::PointerError(e) => e.status_code(),
        }
    }

    fn error_response(&self) -> HttpResponse {
        HttpResponse::build(self.status_code())
            .insert_header(ContentType::json())
            .json(self)
    }
}
