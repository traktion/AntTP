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
pub mod key_value_handler;
#[cfg(not(grpc_disabled))]
pub mod crypto_handler;

/// A write refused for lack of room in the queue, or else an internal error.
#[cfg(not(grpc_disabled))]
fn status_of(error: &(impl actix_web::ResponseError + std::fmt::Display)) -> tonic::Status {
    match error.status_code().as_u16() {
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
}
