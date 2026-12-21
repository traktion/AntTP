use tonic::{Request, Response, Status};
use actix_web::web::Data;
use crate::controller::StoreType;
use crate::error::identity_error::IdentityError;
use crate::service::identity_service::{Claims, Identity, IdentityRequest, IdentityService};

pub mod identity_proto {
    tonic::include_proto!("identity");
}

pub use identity_proto::identity_service_server::IdentityServiceServer;
use identity_proto::identity_service_server::IdentityService as IdentityServiceTrait;
use identity_proto::{CreateIdentityRequest, GetAppIdentityRequest, IdentityResponse, ResolveIdentityRequest, RotateIdentityRequest};

pub struct IdentityHandler {
    identity_service: Data<IdentityService>,
}

impl IdentityHandler {
    pub fn new(identity_service: Data<IdentityService>) -> Self {
        Self { identity_service }
    }
}

impl From<Identity> for IdentityResponse {
    fn from(identity: Identity) -> Self {
        IdentityResponse {
            identity: identity.identity,
            document: identity.document,
            head: identity.head,
            key_status: identity.key_status.to_string(),
            valid: identity.valid,
            invalid_reason: identity.invalid_reason,
            chain: identity.chain,
            public_key: identity.public_key,
            next_key_digest: identity.next_key_digest,
            previous: identity.previous,
            compromised: identity.compromised,
            claims: identity.claims.into_iter().collect(),
            command_ids: identity.command_ids.unwrap_or_default(),
        }
    }
}

impl From<IdentityError> for Status {
    fn from(error: IdentityError) -> Self {
        match &error {
            IdentityError::NotFound(_) | IdentityError::NoAppIdentity(_) => Status::not_found(error.to_string()),
            IdentityError::InvalidDocument(_) | IdentityError::InvalidRequest(_) => Status::invalid_argument(error.to_string()),
            IdentityError::AppKeyMissing(_) | IdentityError::InvalidChain(_) => Status::failed_precondition(error.to_string()),
            IdentityError::KeyMismatch(_) => Status::permission_denied(error.to_string()),
            IdentityError::AlreadyRotated(_) | IdentityError::KeyInUse(_) => Status::already_exists(error.to_string()),
            IdentityError::Unresolved(_) | IdentityError::NetworkOffline(_) => Status::unavailable(error.to_string()),
            IdentityError::ChunkError(_) | IdentityError::PointerError(_) => super::status_of(&error),
        }
    }
}

fn store_type(store_type: Option<String>) -> StoreType {
    StoreType::from(store_type.unwrap_or_default())
}

#[tonic::async_trait]
impl IdentityServiceTrait for IdentityHandler {
    async fn create_identity(&self, request: Request<CreateIdentityRequest>) -> Result<Response<IdentityResponse>, Status> {
        let req = request.into_inner();
        let identity_request = IdentityRequest { next_public_key: req.next_public_key, next_seed: req.next_seed, claims: req.claims.into_iter().collect::<Claims>(), compromised: vec![] };
        Ok(Response::new(self.identity_service.create_identity(identity_request, store_type(req.store_type)).await?.into()))
    }

    async fn rotate_identity(&self, request: Request<RotateIdentityRequest>) -> Result<Response<IdentityResponse>, Status> {
        let req = request.into_inner();
        let identity_request = IdentityRequest { next_public_key: req.next_public_key, next_seed: req.next_seed, claims: req.claims.into_iter().collect::<Claims>(), compromised: req.compromised };
        Ok(Response::new(self.identity_service.rotate_identity(req.address, identity_request, store_type(req.store_type)).await?.into()))
    }

    async fn resolve_identity(&self, request: Request<ResolveIdentityRequest>) -> Result<Response<IdentityResponse>, Status> {
        let req = request.into_inner();
        Ok(Response::new(self.identity_service.resolve_identity(req.address, store_type(req.store_type)).await?.into()))
    }

    async fn get_app_identity(&self, request: Request<GetAppIdentityRequest>) -> Result<Response<IdentityResponse>, Status> {
        let req = request.into_inner();
        Ok(Response::new(self.identity_service.get_app_identity(store_type(req.store_type)).await?.into()))
    }
}
