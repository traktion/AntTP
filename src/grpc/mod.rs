#![cfg_attr(test, warn(unused_imports, unused_variables, dead_code))]
#[cfg(not(grpc_disabled))]
pub mod archive_handler;
#[cfg(not(grpc_disabled))]
pub mod pointer_handler;
#[cfg(not(grpc_disabled))]
pub mod chunk_handler;
#[cfg(not(grpc_disabled))]
pub mod command_handler;
#[cfg(not(grpc_disabled))]
pub mod pnr_handler;
#[cfg(not(grpc_disabled))]
pub mod public_data_handler;
#[cfg(not(grpc_disabled))]
pub mod resolver_handler;
#[cfg(not(grpc_disabled))]
pub mod crypto_handler;
#[cfg(not(grpc_disabled))]
pub mod identity_handler;
#[cfg(not(grpc_disabled))]
pub mod cut_off;

/// Content refused by the identity filter, a write refused for lack of room in the queue, or else an
/// internal error.
#[cfg(not(grpc_disabled))]
fn status_of(error: &(impl actix_web::ResponseError + std::fmt::Display)) -> tonic::Status {
    match error.status_code().as_u16() {
        403 => tonic::Status::permission_denied(error.to_string()),
        413 => tonic::Status::resource_exhausted(error.to_string()),
        503 => tonic::Status::unavailable(error.to_string()),
        _ => tonic::Status::internal(error.to_string()),
    }
}

#[cfg(all(test, not(grpc_disabled)))]
mod tests {
    use crate::error::chunk_error::ChunkError;
    use crate::error::pointer_error::PointerError;
    use crate::error::CreateError;
    use crate::error::identity_error::IdentityError;
    use tonic::{Code, Status};

    #[test]
    fn test_writes_with_no_room_get_their_own_code() {
        let full = || CreateError::QueueFull("full".to_string());
        let too_large = || CreateError::TooLarge("large".to_string());
        assert_eq!(Status::from(ChunkError::from(full())).code(), Code::Unavailable);
        assert_eq!(Status::from(PointerError::from(full())).code(), Code::Unavailable);
        assert_eq!(Status::from(ChunkError::from(too_large())).code(), Code::ResourceExhausted);
        assert_eq!(Status::from(PointerError::from(too_large())).code(), Code::ResourceExhausted);
        assert_eq!(Status::from(ChunkError::from(CreateError::Encryption("bad".to_string()))).code(), Code::Internal);
    }

    #[test]
    fn test_refused_signing_keeps_the_code_of_its_identity_error() {
        let refused = |error: IdentityError| Status::from(PointerError::from(error)).code();
        assert_eq!(refused(IdentityError::KeyMismatch("rotated".to_string())), Code::PermissionDenied);
        assert_eq!(refused(IdentityError::InvalidChain("invalid".to_string())), Code::FailedPrecondition);
        assert_eq!(refused(IdentityError::AppKeyMissing("missing".to_string())), Code::FailedPrecondition);
        assert_eq!(refused(IdentityError::NoAppIdentity("none".to_string())), Code::NotFound);
        assert_eq!(refused(IdentityError::Unresolved("unresolved".to_string())), Code::Unavailable);
    }
}
