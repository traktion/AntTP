use actix_http::StatusCode;
use actix_web::http::header::ContentType;
use actix_web::HttpResponse;
use serde::Serialize;
use thiserror::Error;

#[derive(Error, Debug, Serialize, PartialEq)]
pub enum CommandQueryError {
    #[error("bad request: {0}")]
    BadRequest(String),
    #[error("command not found: {0}")]
    NotFound(String),
}

impl actix_web::ResponseError for CommandQueryError {
    fn status_code(&self) -> StatusCode {
        match self {
            CommandQueryError::BadRequest(_) => StatusCode::BAD_REQUEST,
            CommandQueryError::NotFound(_) => StatusCode::NOT_FOUND,
        }
    }

    fn error_response(&self) -> HttpResponse {
        HttpResponse::build(self.status_code())
            .insert_header(ContentType::json())
            .json(self)
    }
}
