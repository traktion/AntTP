#![cfg_attr(test, warn(unused_imports, unused_variables, dead_code))]
use crate::client::command::Command;
use actix_http::StatusCode;
use actix_web::http::header::{CacheControl, CacheDirective, ContentType};
use actix_web::{error, HttpResponse, HttpResponseBuilder};
use hex::FromHexError;
use serde::Serialize;
use std::fmt::Debug;
use std::io;
use thiserror::Error;
use crate::service::identity_filter_service::{Refusal, REFUSED_HEADER};
use tokio::sync::mpsc::error::SendError;

pub mod chunk_error;
pub mod command_query_error;
pub mod crypto_error;
pub mod identity_error;
pub mod pointer_error;
pub mod public_data_error;
pub mod archive_error;
// todo: split into a crate + separate files

#[derive(Error, Debug, Serialize, Clone)]
pub enum CreateError {
    #[error("command creation failed: {0}")]
    Command(String),
    #[error("encryption failed: {0}")]
    Encryption(String),
    #[error("serialization failed: {0}")]
    Serialization(String),
    #[error("local storage failed: {0}")]
    TemporaryStorage(String),
    #[error("write queue is full: {0}")]
    QueueFull(String),
    #[error("too large: {0}")]
    TooLarge(String),
    #[error("invalid data: {0}")]
    InvalidData(String),
    #[error("data key missing: {0}")]
    DataKeyMissing(String),
    #[error("network is offline: {0}")]
    NetworkOffline(String),
}

impl From<SendError<Box<dyn Command>>> for CreateError {
    fn from(value: SendError<Box<dyn Command>>) -> Self {
        Self::Command(value.to_string())
    }
}

impl From<io::Error> for CreateError {
    fn from(value: io::Error) -> Self {
        Self::TemporaryStorage(value.to_string())
    }
}

impl error::ResponseError for CreateError {
    fn status_code(&self) -> StatusCode {
        match self {
            CreateError::Command(_) => StatusCode::BAD_GATEWAY,
            CreateError::Encryption(_) => StatusCode::INTERNAL_SERVER_ERROR,
            CreateError::Serialization(_) => StatusCode::INTERNAL_SERVER_ERROR,
            CreateError::TemporaryStorage(_) => StatusCode::INSUFFICIENT_STORAGE,
            CreateError::QueueFull(_) => StatusCode::SERVICE_UNAVAILABLE,
            CreateError::TooLarge(_) => StatusCode::PAYLOAD_TOO_LARGE,
            CreateError::InvalidData(_) => StatusCode::BAD_REQUEST,
            CreateError::DataKeyMissing(_) => StatusCode::PRECONDITION_FAILED,
            CreateError::NetworkOffline(_) => StatusCode::BAD_GATEWAY
        }
    }

    fn error_response(&self) -> HttpResponse {
        HttpResponse::build(self.status_code())
            .insert_header(ContentType::json())
            .json(self)
    }
}

#[derive(Error, Debug, Serialize)]
pub enum UpdateError {
    #[error("address not derived from: {0}")]
    NotDerivedAddress(String),
    #[error("app key missing: {0}")]
    AppKeyMissing(String),
    #[error("local storage failed: {0}")]
    TemporaryStorage(String),
    #[error("write queue is full: {0}")]
    QueueFull(String),
    #[error("invalid data: {0}")]
    InvalidData(String),
    #[error("command creation failed: {0}")]
    Command(String),
    #[error("network is offline: {0}")]
    NetworkOffline(String),
}

impl From<SendError<Box<dyn Command>>> for UpdateError {
    fn from(value: SendError<Box<dyn Command>>) -> Self {
        Self::Command(value.to_string())
    }
}

impl From<io::Error> for UpdateError {
    fn from(value: io::Error) -> Self {
        Self::TemporaryStorage(value.to_string())
    }
}

impl error::ResponseError for UpdateError {
    fn status_code(&self) -> StatusCode {
        match self {
            UpdateError::NotDerivedAddress(_) => StatusCode::BAD_REQUEST,
            UpdateError::AppKeyMissing(_) => StatusCode::PRECONDITION_FAILED,
            UpdateError::Command(_) => StatusCode::BAD_GATEWAY,
            UpdateError::NetworkOffline(_) => StatusCode::BAD_GATEWAY,
            UpdateError::TemporaryStorage(_) => StatusCode::INSUFFICIENT_STORAGE,
            UpdateError::QueueFull(_) => StatusCode::SERVICE_UNAVAILABLE,
            UpdateError::InvalidData(_) => StatusCode::BAD_REQUEST
        }
    }

    fn error_response(&self) -> HttpResponse {
        HttpResponse::build(self.status_code())
            .insert_header(ContentType::json())
            .json(self)
    }
}

#[derive(Error, Debug, Serialize, Clone)]
pub enum GetError {
    #[error("record not found: {0}")]
    RecordNotFound(String),
    #[error("bad address: {0}")]
    BadAddress(String),
    #[error("address not derived from: {0}")]
    NotDerivedAddress(String),
    #[error("derivation name missing: {0}")]
    DerivationNameMissing(String),
    #[error("derivation key missing: {0}")]
    DerivationKeyMissing(String),
    #[error("decryption failed: {0}")]
    Decryption(String),
    #[error("command creation failed: {0}")]
    Command(String),
    #[error("decode error: {0}")]
    Decode(String),
    #[error("access not allowed: {0}")]
    AccessNotAllowed(String),
    #[error("network is offline: {0}")]
    NetworkOffline(String),
    #[error("archive index can't be read: {0}")]
    ArchiveIndexUnreadable(String),
    /// There is no data at the address, as opposed to data that isn't an archive
    #[error("data not found: {0}")]
    DataNotFound(String),
    /// By the identity filter of the request, so not an error of AntTP or the network
    #[error("refused by the identity filter: {0}")]
    IdentityRefused(Refusal),
    #[error("invalid identity filter: {0}")]
    InvalidIdentityFilter(String),
}

impl GetError {
    /// Says why content was refused in a header, and that the refusal must not be cached, as the user
    /// may stop blocking the signer.
    pub(crate) fn add_headers(&self, builder: &mut HttpResponseBuilder) {
        if let GetError::IdentityRefused(refusal) = self {
            builder
                .insert_header((REFUSED_HEADER, refusal.as_str()))
                .insert_header(CacheControl(vec![CacheDirective::NoStore]));
        }
    }
}

impl error::ResponseError for GetError {
    fn status_code(&self) -> StatusCode {
        match self {
            GetError::RecordNotFound(_) => StatusCode::NOT_FOUND,
            GetError::BadAddress(_) => StatusCode::BAD_REQUEST,
            GetError::NotDerivedAddress(_) => StatusCode::PRECONDITION_FAILED,
            GetError::DerivationNameMissing(_) => StatusCode::BAD_REQUEST,
            GetError::DerivationKeyMissing(_) => StatusCode::BAD_REQUEST,
            GetError::Decryption(_) => StatusCode::BAD_REQUEST,
            GetError::Command(_) => StatusCode::BAD_GATEWAY,
            GetError::Decode(_) => StatusCode::BAD_REQUEST,
            GetError::AccessNotAllowed(_) => StatusCode::FORBIDDEN,
            GetError::NetworkOffline(_) => StatusCode::BAD_GATEWAY,
            GetError::ArchiveIndexUnreadable(_) => StatusCode::BAD_GATEWAY,
            GetError::DataNotFound(_) => StatusCode::NOT_FOUND,
            GetError::IdentityRefused(_) => StatusCode::FORBIDDEN,
            GetError::InvalidIdentityFilter(_) => StatusCode::BAD_REQUEST,
        }
    }

    fn error_response(&self) -> HttpResponse {
        let mut builder = HttpResponse::build(self.status_code());
        builder.insert_header(ContentType::json());
        self.add_headers(&mut builder);
        builder.json(self)
    }
}

impl From<SendError<Box<dyn Command>>> for GetError {
    fn from(value: SendError<Box<dyn Command>>) -> Self {
        Self::Command(value.to_string())
    }
}

/// The cache returns the error of a fetch as the source of its own error. An unreadable archive index,
/// or no data at all, is kept, so that it isn't taken for a missing index. Anything else is not found.
impl From<foyer::Error> for GetError {
    fn from(value: foyer::Error) -> Self {
        match value.downcast_ref::<GetError>() {
            Some(unread @ (GetError::ArchiveIndexUnreadable(_) | GetError::DataNotFound(_))) => unread.clone(),
            _ => Self::RecordNotFound(value.to_string()),
        }
    }
}

impl From<rmp_serde::decode::Error> for GetError {
    fn from(value: rmp_serde::decode::Error) -> Self {
        Self::Decode(value.to_string())
    }
}

impl From<FromHexError> for GetError {
    fn from(value: FromHexError) -> Self {
        Self::BadAddress(value.to_string())
    }
}

#[derive(Error, Debug, Serialize, Clone)]
pub enum GetStreamError {
    /// The requested range does not overlap the content. Holds the content length, for the
    /// `Content-Range: bytes */<length>` header that RFC 9110 asks for on a 416 response.
    #[error("range not satisfiable for content length: {0}")]
    RangeNotSatisfiable(u64),
    #[error("bad receiver: {0}")]
    BadReceiver(String),
}

impl error::ResponseError for GetStreamError {
    fn status_code(&self) -> StatusCode {
        match self {
            GetStreamError::RangeNotSatisfiable(_) => StatusCode::RANGE_NOT_SATISFIABLE,
            GetStreamError::BadReceiver(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

#[derive(Error, Debug, Serialize)]
pub enum CheckError {
    #[error("record not found: {0}")]
    RecordNotFound(String),
    #[error("command creation failed: {0}")]
    Command(String),
}

impl error::ResponseError for CheckError {}

impl From<SendError<Box<dyn Command>>> for CheckError {
    fn from(value: SendError<Box<dyn Command>>) -> Self {
        Self::Command(value.to_string())
    }
}

impl From<foyer::Error> for CheckError {
    fn from(value: foyer::Error) -> Self {
        Self::RecordNotFound(value.to_string())
    }
}