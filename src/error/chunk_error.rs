use actix_http::StatusCode;
use actix_web::HttpResponse;
use actix_web::http::header::{self, ContentRange, ContentRangeSpec, ContentType};
use thiserror::Error;
use serde::Serialize;
use crate::error::{CreateError, GetError, GetStreamError};

#[derive(Error, Debug, Serialize, Clone)]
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
            // a 416 skips the controller's response building, so add the range headers here
            builder
                .insert_header(ContentRange(ContentRangeSpec::Bytes { range: None, instance_length: Some(*content_length) }))
                .insert_header((header::ACCEPT_RANGES, "bytes"));
        }
        if let ChunkError::GetError(e) = self {
            e.add_headers(&mut builder);
        }
        builder.json(self)
    }
}

impl From<GetStreamError> for ChunkError {
    fn from(value: GetStreamError) -> Self {
        Self::GetStreamError(value)
    }
}

/// A missing chunk is not found (404), a chunk that couldn't be fetched is a network error (502),
/// and anything else, such as data that can't be decrypted, is an internal error (500).
impl From<chunk_streamer::Error> for ChunkError {
    fn from(value: chunk_streamer::Error) -> Self {
        match value {
            chunk_streamer::Error::ChunkNotFound { .. } => GetError::RecordNotFound(value.to_string()).into(),
            chunk_streamer::Error::ChunkFetch { .. } => GetError::NetworkOffline(value.to_string()).into(),
            _ => GetStreamError::BadReceiver(value.to_string()).into(),
        }
    }
}

impl From<ant_core::data::Error> for ChunkError {
    fn from(value: ant_core::data::Error) -> Self {
        Self::GetError(GetError::NetworkOffline(value.to_string()))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::ResponseError;

    #[test]
    fn test_chunk_streamer_errors_map_to_status_codes() {
        let not_found = ChunkError::from(chunk_streamer::Error::ChunkNotFound { address: [1; 32] });
        assert_eq!(not_found.status_code(), StatusCode::NOT_FOUND);

        let fetch_failed = ChunkError::from(chunk_streamer::Error::ChunkFetch {
            address: [1; 32],
            source: ant_core::data::Error::Network("connection reset".to_string()),
        });
        assert_eq!(fetch_failed.status_code(), StatusCode::BAD_GATEWAY);

        let bad_data_map = ChunkError::from(chunk_streamer::Error::DataMap("bad data map".to_string()));
        assert_eq!(bad_data_map.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    }
}
