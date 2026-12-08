use actix_http::StatusCode;
use actix_web::HttpResponse;
use actix_web::http::header::{self, ContentRange, ContentRangeSpec, ContentType};
use thiserror::Error;
use serde::Serialize;
use tonic::ConnectError;
use crate::error::{CreateError, GetError, GetStreamError};

#[derive(Error, Debug, Serialize)]
pub enum ChunkError {
    #[error("create error: {0}")]
    CreateError(CreateError),
    #[error("get error: {0}")]
    GetError(GetError),
    #[error("get stream error: {0}")]
    GetStreamError(GetStreamError),
}

impl From<CreateError> for ChunkError {
    fn from(value: CreateError) -> Self {
        Self::CreateError(value)
    }
}

impl From<GetError> for ChunkError {
    fn from(value: GetError) -> Self {
        Self::GetError(value)
    }
}

impl From<foyer::Error> for ChunkError {
    fn from(value: foyer::Error) -> Self {
        Self::GetError(value.into())
    }
}

impl actix_web::ResponseError for ChunkError {
    fn status_code(&self) -> StatusCode {
        match self {
            ChunkError::GetError(v) => v.status_code(),
            ChunkError::CreateError(v) => v.status_code(),
            ChunkError::GetStreamError(v) => v.status_code(),
        }
    }

    fn error_response(&self) -> HttpResponse {
        let mut builder = HttpResponse::build(self.status_code());
        builder.insert_header(ContentType::json());
        if let ChunkError::GetStreamError(GetStreamError::RangeNotSatisfiable(content_length)) = self {
            // a 416 skips the controller's response building, so add the range and CORS headers here
            // todo: remove the CORS header once it is added globally: https://github.com/traktion/AntTP/issues/266
            builder
                .insert_header(ContentRange(ContentRangeSpec::Bytes { range: None, instance_length: Some(*content_length) }))
                .insert_header((header::ACCEPT_RANGES, "bytes"))
                .insert_header((header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"));
        }
        builder.json(self)
    }
}

impl From<GetStreamError> for ChunkError {
    fn from(value: GetStreamError) -> Self {
        Self::GetStreamError(value)
    }
}

impl From<ConnectError> for ChunkError {
    fn from(value: ConnectError) -> Self {
        Self::GetError(GetError::NetworkOffline(value.to_string()))
    }
}

impl From<ant_core::data::Error> for ChunkError {
    fn from(value: ant_core::data::Error) -> Self {
        Self::GetError(GetError::NetworkOffline(value.to_string()))
    }
}