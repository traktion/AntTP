use std::io;
use thiserror::Error;
use serde::Serialize;
use actix_http::StatusCode;
use actix_web::HttpResponse;
use actix_web::http::header::ContentType;
use hex::FromHexError;
use crate::error::{CreateError, GetError, UpdateError};
use crate::error::chunk_error::ChunkError;
use crate::error::identity_error::IdentityError;
use crate::error::public_data_error::PublicDataError;

#[derive(Error, Debug, Serialize)]
pub enum ArchiveError {
    #[error("create error: {0}")]
    CreateError(CreateError),
    #[error("update error: {0}")]
    UpdateError(UpdateError),
    #[error("get error: {0}")]
    GetError(GetError),
    #[error("chunk error: {0}")]
    ChunkError(ChunkError),
    /// The identity of the app key can't sign the files
    #[error("identity error: {0}")]
    IdentityError(Box<IdentityError>),
}

impl From<IdentityError> for ArchiveError {
    fn from(value: IdentityError) -> Self {
        Self::IdentityError(Box::new(value))
    }
}

impl From<CreateError> for ArchiveError {
    fn from(value: CreateError) -> Self {
        Self::CreateError(value)
    }
}

impl From<GetError> for ArchiveError {
    fn from(value: GetError) -> Self {
        Self::GetError(value)
    }
}

impl From<UpdateError> for ArchiveError {
    fn from(value: UpdateError) -> Self {
        Self::UpdateError(value)
    }
}

impl From<ChunkError> for ArchiveError {
    fn from(value: ChunkError) -> Self {
        Self::ChunkError(value)
    }
}

impl From<PublicDataError> for ArchiveError {
    fn from(value: PublicDataError) -> Self {
        match value {
            PublicDataError::CreateError(e) => Self::CreateError(e),
            PublicDataError::GetError(e) => Self::GetError(e),
        }
    }
}

impl From<io::Error> for ArchiveError {
    fn from(value: io::Error) -> Self {
        Self::UpdateError(value.into())
    }
}

impl From<rmp_serde::decode::Error> for ArchiveError {
    fn from(value: rmp_serde::decode::Error) -> Self {
         Self::GetError(value.into())
    }
}

impl From<foyer::Error> for ArchiveError {
    fn from(value: foyer::Error) -> Self {
        Self::GetError(value.into())
    }
}

impl From<FromHexError> for ArchiveError {
    fn from(value: FromHexError) -> Self {
        Self::GetError(value.into())
    }
}

impl actix_web::ResponseError for ArchiveError {
    fn status_code(&self) -> StatusCode {
        match self {
            ArchiveError::GetError(v) => v.status_code(),
            ArchiveError::CreateError(v) => v.status_code(),
            ArchiveError::UpdateError(v) => v.status_code(),
            ArchiveError::ChunkError(v) => v.status_code(),
            ArchiveError::IdentityError(v) => v.status_code(),
        }
    }

    fn error_response(&self) -> HttpResponse {
        let mut builder = HttpResponse::build(self.status_code());
        builder.insert_header(ContentType::json());
        if let ArchiveError::GetError(e) | ArchiveError::ChunkError(ChunkError::GetError(e)) = self {
            e.add_headers(&mut builder);
        }
        builder.json(self)
    }
}
