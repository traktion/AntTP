use actix_http::StatusCode;
use actix_web::http::header::ContentType;
use actix_web::HttpResponse;
use serde::Serialize;
use thiserror::Error;

#[derive(Error, Debug, Serialize, PartialEq)]
pub enum CryptoError {
    #[error("public key not found: {0}")]
    PublicKeyNotFound(String),
}

impl actix_web::ResponseError for CryptoError {
    fn status_code(&self) -> StatusCode {
        match self {
            CryptoError::PublicKeyNotFound(_) => StatusCode::NOT_FOUND,
        }
    }

    fn error_response(&self) -> HttpResponse {
        HttpResponse::build(self.status_code())
            .insert_header(ContentType::json())
            .json(self)
    }
}
