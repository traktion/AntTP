use crate::error::{CheckError, CreateError, GetError, UpdateError};
use crate::error::identity_error::IdentityError;
use actix_http::StatusCode;
use actix_web::http::header::ContentType;
use actix_web::HttpResponse;
use serde::Serialize;
use thiserror::Error;

#[derive(Error, Debug, Serialize)]
pub enum PointerError {
    #[error("create error: {0}")]
    CreateError(CreateError),
    #[error("update error: {0}")]
    UpdateError(UpdateError),
    #[error("get error: {0}")]
    GetError(GetError),
    #[error("check error: {0}")]
    CheckError(CheckError),
    /// The identity of the app key can't sign, e.g. for a PNR zone
    #[error("identity error: {0}")]
    IdentityError(Box<IdentityError>),
}

impl From<IdentityError> for PointerError {
    fn from(value: IdentityError) -> Self {
        Self::IdentityError(Box::new(value))
    }
}

impl From<CreateError> for PointerError {
    fn from(value: CreateError) -> Self {
        Self::CreateError(value)
    }
}

impl From<UpdateError> for PointerError {
    fn from(value: UpdateError) -> Self {
        Self::UpdateError(value)
    }
}

impl From<GetError> for PointerError {
    fn from(value: GetError) -> Self {
        Self::GetError(value)
    }
}

impl From<CheckError> for PointerError {
    fn from(value: CheckError) -> Self {
        Self::CheckError(value)
    }
}

impl From<foyer::Error> for PointerError {
    fn from(value: foyer::Error) -> Self {
        Self::GetError(value.into())
    }
}

impl From<rmp_serde::decode::Error> for PointerError {
    fn from(value: rmp_serde::decode::Error) -> Self {
        Self::GetError(value.into())
    }
}

impl From<hex::FromHexError> for PointerError {
    fn from(value: hex::FromHexError) -> Self {
        Self::GetError(value.into())
    }
}

impl From<ant_core::data::Error> for PointerError {
    fn from(value: ant_core::data::Error) -> Self {
        use ant_core::data::Error;
        match value {
            Error::NotFound(_) => Self::GetError(GetError::RecordNotFound(value.to_string())),
            Error::InvalidData(_)
            | Error::SignatureVerification(_)
            | Error::PointerForked(_) => Self::GetError(GetError::Decode(value.to_string())),
            _ => Self::GetError(GetError::NetworkOffline(value.to_string())),
        }
    }
}

impl actix_web::ResponseError for PointerError {
    fn status_code(&self) -> StatusCode {
        match self {
            PointerError::GetError(v) => v.status_code(),
            PointerError::CreateError(v) => v.status_code(),
            PointerError::UpdateError(v) => v.status_code(),
            PointerError::CheckError(v) => v.status_code(),
            PointerError::IdentityError(v) => v.status_code(),
        }
    }

    fn error_response(&self) -> HttpResponse {
        let mut builder = HttpResponse::build(self.status_code());
        builder.insert_header(ContentType::json());
        if let PointerError::GetError(e) = self {
            e.add_headers(&mut builder);
        }
        builder.json(self)
    }
}
