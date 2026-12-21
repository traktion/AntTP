use tonic::{Request, Response, Status};
use actix_web::web::Data;
use crate::service::pointer_service::{Pointer as ServicePointer, PointerService};
use crate::controller::{StoreType, DataSeed};

pub mod pointer_proto {
    tonic::include_proto!("pointer");
}

use pointer_proto::pointer_service_server::PointerService as PointerServiceTrait;
pub use pointer_proto::pointer_service_server::PointerServiceServer;
use pointer_proto::{Pointer, PointerResponse, CreatePointerRequest, UpdatePointerRequest, GetPointerRequest};
use crate::error::pointer_error::PointerError;

pub struct PointerHandler {
    pointer_service: Data<PointerService>,
}

impl PointerHandler {
    pub fn new(pointer_service: Data<PointerService>) -> Self {
        Self { pointer_service }
    }
}

impl From<Pointer> for ServicePointer {
    fn from(p: Pointer) -> Self {
        ServicePointer {
            name: p.name,
            content: p.content,
            address: p.address,
            counter: p.counter,
            cost: p.cost,
            target_kind: p.target_kind,
            is_final: p.is_final,
            // only returned
            command_ids: None,
        }
    }
}

impl From<ServicePointer> for Pointer {
    fn from(p: ServicePointer) -> Self {
        Pointer {
            name: p.name,
            content: p.content,
            address: p.address,
            counter: p.counter,
            cost: p.cost,
            target_kind: p.target_kind,
            is_final: p.is_final,
            command_ids: p.command_ids.unwrap_or_default(),
        }
    }
}

impl From<PointerError> for Status {
    fn from(pointer_error: PointerError) -> Self {
        use actix_web::ResponseError;
        if let PointerError::IdentityError(identity_error) = pointer_error {
            // e.g. signing a PNR zone was refused, as the app key's identity isn't current
            return Status::from(*identity_error);
        }
        match pointer_error.status_code().as_u16() {
            400 => Status::invalid_argument(pointer_error.to_string()),
            404 => Status::not_found(pointer_error.to_string()),
            412 => Status::failed_precondition(pointer_error.to_string()),
            502 => Status::unavailable(pointer_error.to_string()),
            _ => super::status_of(&pointer_error),
        }
    }
}

#[tonic::async_trait]
impl PointerServiceTrait for PointerHandler {
    async fn create_pointer(
        &self,
        request: Request<CreatePointerRequest>,
    ) -> Result<Response<PointerResponse>, Status> {
        let req = request.into_inner();
        let pointer = req.pointer.ok_or_else(|| Status::invalid_argument("Pointer is required"))?;

        let result = self.pointer_service.create_pointer(
            ServicePointer::from(pointer),
            StoreType::from(req.store_type.unwrap_or_default()),
            DataSeed::try_from(req.data_seed.unwrap_or_default()).map_err(PointerError::from)?,
        ).await?;

        Ok(Response::new(PointerResponse {
            pointer: Some(Pointer::from(result)),
        }))
    }

    async fn update_pointer(
        &self,
        request: Request<UpdatePointerRequest>,
    ) -> Result<Response<PointerResponse>, Status> {
        let req = request.into_inner();
        let pointer = req.pointer.ok_or_else(|| Status::invalid_argument("Pointer is required"))?;

        let result = self.pointer_service.update_pointer(
            req.address,
            ServicePointer::from(pointer),
            StoreType::from(req.store_type.unwrap_or_default()),
            DataSeed::try_from(req.data_seed.unwrap_or_default()).map_err(PointerError::from)?,
        ).await?;

        Ok(Response::new(PointerResponse {
            pointer: Some(Pointer::from(result)),
        }))
    }

    async fn get_pointer(
        &self,
        request: Request<GetPointerRequest>,
    ) -> Result<Response<PointerResponse>, Status> {
        let req = request.into_inner();
        let result = self.pointer_service.get_pointer(req.address, DataSeed::try_from(req.data_seed.unwrap_or_default()).map_err(PointerError::from)?).await?;

        Ok(Response::new(PointerResponse {
            pointer: Some(Pointer::from(result)),
        }))
    }
}

