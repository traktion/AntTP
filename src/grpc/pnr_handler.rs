use tonic::{Request, Response, Status};
use actix_web::web::Data;
use crate::service::identity_filter_service::IdentityFilter;
use crate::service::pnr_service::PnrService;
use crate::controller::{DataSeed, StoreType};
use crate::error::pointer_error::PointerError;
use crate::model::pnr::{PnrZone as ServicePnrZone, PnrRecord as ServicePnrRecord, PnrRecordType as ServicePnrRecordType, PnrSignature as ServicePnrSignature};

pub mod pnr_proto {
    tonic::include_proto!("pnr");
}

/// The identity messages that `pnr.proto` imports, where its generated code looks for them.
mod identity {
    pub use crate::grpc::identity_handler::identity_proto::*;
}

use pnr_proto::pnr_service_server::PnrService as PnrServiceTrait;
pub use pnr_proto::pnr_service_server::PnrServiceServer;
use pnr_proto::{PnrZone, PnrRecord, PnrRecordType, PnrSignature, PnrResponse, CreatePnrRequest, UpdatePnrRequest, UpdatePnrRecordRequest, GetPnrRequest, GetPnrRecordRequest, PnrRecordResponse};

pub struct PnrHandler {
    pnr_service: Data<PnrService>,
}

impl PnrHandler {
    pub fn new(pnr_service: Data<PnrService>) -> Self {
        Self { pnr_service }
    }
}

impl From<PnrRecordType> for ServicePnrRecordType {
    fn from(t: PnrRecordType) -> Self {
        match t {
            PnrRecordType::A => ServicePnrRecordType::A,
            PnrRecordType::Txt => ServicePnrRecordType::TXT,
            PnrRecordType::Id => ServicePnrRecordType::ID,
        }
    }
}

impl From<ServicePnrRecordType> for PnrRecordType {
    fn from(t: ServicePnrRecordType) -> Self {
        match t {
            ServicePnrRecordType::A => PnrRecordType::A,
            ServicePnrRecordType::TXT => PnrRecordType::Txt,
            ServicePnrRecordType::ID => PnrRecordType::Id,
        }
    }
}

impl TryFrom<PnrRecord> for ServicePnrRecord {
    type Error = Status;

    fn try_from(r: PnrRecord) -> Result<Self, Status> {
        let record_type = PnrRecordType::try_from(r.record_type)
            .map_err(|_| Status::invalid_argument(format!("Unknown PNR record type [{}]", r.record_type)))?;
        Ok(ServicePnrRecord { address: r.address, text: r.text, record_type: record_type.into(), ttl: r.ttl })
    }
}

impl From<ServicePnrRecord> for PnrRecord {
    fn from(r: ServicePnrRecord) -> Self {
        PnrRecord {
            address: r.address,
            text: r.text,
            record_type: PnrRecordType::from(r.record_type) as i32,
            ttl: r.ttl,
        }
    }
}

impl TryFrom<PnrZone> for ServicePnrZone {
    type Error = Status;

    fn try_from(z: PnrZone) -> Result<Self, Status> {
        Ok(ServicePnrZone {
            name: z.name,
            records: z.records.into_iter().map(|(k, v)| Ok((k, v.try_into()?))).collect::<Result<_, Status>>()?,
            resolver_address: z.resolver_address,
            personal_address: z.personal_address,
            is_signed: z.is_signed,
            // only returned
            version: None,
            signature: None,
            command_ids: None,
        })
    }
}

impl From<ServicePnrZone> for PnrZone {
    fn from(z: ServicePnrZone) -> Self {
        PnrZone {
            name: z.name,
            records: z.records.into_iter().map(|(k, v)| (k, PnrRecord::from(v))).collect(),
            resolver_address: z.resolver_address,
            personal_address: z.personal_address,
            command_ids: z.command_ids.unwrap_or_default(),
            is_signed: z.is_signed,
            version: z.version,
            signature: z.signature.map(PnrSignature::from),
        }
    }
}

impl From<ServicePnrSignature> for PnrSignature {
    fn from(s: ServicePnrSignature) -> Self {
        PnrSignature {
            document: s.document,
            identity: s.identity,
            head: s.head,
            verified: s.verified.map(|verified| verified.to_string()),
            key_status: s.key_status.map(|key_status| key_status.to_string()),
            invalid_reason: s.invalid_reason,
        }
    }
}

// Status mapping is already defined in pointer_handler.rs
// impl From<PointerError> for Status { ... }

#[tonic::async_trait]
impl PnrServiceTrait for PnrHandler {
    async fn create_pnr(
        &self,
        request: Request<CreatePnrRequest>,
    ) -> Result<Response<PnrResponse>, Status> {
        let req = request.into_inner();
        let data_seed = DataSeed::for_pnr(req.data_seed).map_err(PointerError::from)?;
        let pnr_zone = req.pnr_zone.ok_or_else(|| Status::invalid_argument("PnrZone is required"))?;

        let result = if req.is_immutable {
            self.pnr_service.create_immutable_pnr(
                ServicePnrZone::try_from(pnr_zone)?,
                StoreType::from(req.store_type.unwrap_or_default()),
                data_seed,
            ).await?
        } else {
            self.pnr_service.create_mutable_pnr(
                ServicePnrZone::try_from(pnr_zone)?,
                StoreType::from(req.store_type.unwrap_or_default()),
                data_seed,
            ).await?
        };

        Ok(Response::new(PnrResponse {
            pnr_zone: Some(PnrZone::from(result)),
        }))
    }

    async fn update_pnr(
        &self,
        request: Request<UpdatePnrRequest>,
    ) -> Result<Response<PnrResponse>, Status> {
        let req = request.into_inner();
        let data_seed = DataSeed::for_pnr(req.data_seed).map_err(PointerError::from)?;
        let pnr_zone = req.pnr_zone.ok_or_else(|| Status::invalid_argument("PnrZone is required"))?;

        let result = self.pnr_service.update_pnr(
            req.name,
            ServicePnrZone::try_from(pnr_zone)?,
            StoreType::from(req.store_type.unwrap_or_default()),
            data_seed,
        ).await?;

        Ok(Response::new(PnrResponse {
            pnr_zone: Some(PnrZone::from(result)),
        }))
    }

    async fn get_pnr(
        &self,
        request: Request<GetPnrRequest>,
    ) -> Result<Response<PnrResponse>, Status> {
        let req = request.into_inner();
        let data_seed = DataSeed::for_pnr(req.data_seed).map_err(PointerError::from)?;
        let store_type = StoreType::from(req.store_type.unwrap_or_default());
        let identity_filter = IdentityFilter::parse(req.identity_filter.as_deref()).map_err(PointerError::from)?;
        let result = self.pnr_service.get_pnr(req.name, data_seed, store_type, req.signer_public_key, identity_filter).await?;

        Ok(Response::new(PnrResponse {
            pnr_zone: Some(PnrZone::from(result)),
        }))
    }

    async fn update_pnr_record(
        &self,
        request: Request<UpdatePnrRecordRequest>,
    ) -> Result<Response<PnrResponse>, Status> {
        let req = request.into_inner();
        let data_seed = DataSeed::for_pnr(req.data_seed).map_err(PointerError::from)?;
        let pnr_record = req.pnr_record.ok_or_else(|| Status::invalid_argument("PnrRecord is required"))?;

        let result = self.pnr_service.update_pnr_record(
            req.name,
            req.record,
            ServicePnrRecord::try_from(pnr_record)?,
            StoreType::from(req.store_type.unwrap_or_default()),
            data_seed,
        ).await?;

        Ok(Response::new(PnrResponse {
            pnr_zone: Some(PnrZone::from(result)),
        }))
    }

    async fn get_pnr_record(
        &self,
        request: Request<GetPnrRecordRequest>,
    ) -> Result<Response<PnrRecordResponse>, Status> {
        let req = request.into_inner();
        let data_seed = DataSeed::for_pnr(req.data_seed).map_err(PointerError::from)?;
        let store_type = StoreType::from(req.store_type.unwrap_or_default());
        let identity_filter = IdentityFilter::parse(req.identity_filter.as_deref()).map_err(PointerError::from)?;
        let result = self.pnr_service.get_pnr_record(req.name, req.record, data_seed, store_type, req.signer_public_key, identity_filter).await?;

        Ok(Response::new(PnrRecordResponse {
            pnr_record: Some(PnrRecord::from(result.record)),
            is_signed: result.is_signed,
            version: result.version,
            signature: result.signature.map(PnrSignature::from),
            identity: result.identity.map(identity::IdentityResponse::from),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use crate::model::pnr::{PnrZone as ServicePnrZone, PnrRecord as ServicePnrRecord, PnrRecordType as ServicePnrRecordType};

    #[tokio::test]
    async fn test_create_pnr_request_mapping() {
        let req = CreatePnrRequest {
            pnr_zone: Some(PnrZone {
                name: "mysite".to_string(),
                records: HashMap::new(),
                resolver_address: None,
                personal_address: None,
                command_ids: vec![],
                is_signed: None,
                version: None,
                signature: None,
            }),
            store_type: Some("disk".to_string()),
            is_immutable: true,
            data_seed: None,
        };
        assert_eq!(req.pnr_zone.unwrap().name, "mysite");
        assert_eq!(req.store_type.unwrap(), "disk");
        assert!(req.is_immutable);
    }

    #[tokio::test]
    async fn test_create_pnr_records_mapping() {
        let proto_record = PnrRecord {
            address: Some("address1".to_string()),
            text: None,
            record_type: PnrRecordType::A as i32,
            ttl: 3600,
        };
        
        let service_record = ServicePnrRecord::try_from(proto_record.clone()).unwrap();
        assert_eq!(service_record.address, proto_record.address);
        assert!(matches!(service_record.record_type, ServicePnrRecordType::A));
        assert_eq!(service_record.ttl, proto_record.ttl);
        
        let proto_zone = PnrZone {
            name: "mysite".to_string(),
            records: HashMap::from([("www".to_string(), proto_record)]),
            resolver_address: None,
            personal_address: None,
            command_ids: vec![],
            is_signed: Some(true),
            version: None,
            signature: None,
        };
        
        let service_zone = ServicePnrZone::try_from(proto_zone.clone()).unwrap();
        assert_eq!(service_zone.name, proto_zone.name);
        assert_eq!(service_zone.records.len(), 1);
        assert_eq!(service_zone.records.get("www").unwrap().address.as_deref(), Some("address1"));
        assert_eq!(service_zone.is_signed, Some(true));
    }

    #[tokio::test]
    async fn test_update_pnr_request_mapping() {
        let req = UpdatePnrRequest {
            name: "mysite".to_string(),
            pnr_zone: Some(PnrZone {
                name: "mysite".to_string(),
                records: HashMap::new(),
                resolver_address: None,
                personal_address: None,
                command_ids: vec![],
                is_signed: None,
                version: None,
                signature: None,
            }),
            store_type: Some("disk".to_string()),
            data_seed: None,
        };
        assert_eq!(req.name, "mysite");
        assert_eq!(req.pnr_zone.unwrap().name, "mysite");
        assert_eq!(req.store_type.unwrap(), "disk");
    }

    #[tokio::test]
    async fn test_get_pnr_request_mapping() {
        let req = GetPnrRequest {
            name: "mysite".to_string(),
            data_seed: None,
            signer_public_key: None,
            identity_filter: None,
            store_type: None,
        };
        assert_eq!(req.name, "mysite");
    }

    #[tokio::test]
    async fn test_update_pnr_record_request_mapping() {
        let req = UpdatePnrRecordRequest {
            name: "mysite".to_string(),
            record: "www".to_string(),
            pnr_record: Some(PnrRecord {
                address: Some("address1".to_string()),
            text: None,
                record_type: PnrRecordType::A as i32,
                ttl: 3600,
            }),
            store_type: Some("disk".to_string()),
            data_seed: None,
        };
        assert_eq!(req.name, "mysite");
        assert_eq!(req.record, "www");
        assert_eq!(req.pnr_record.unwrap().address.as_deref(), Some("address1"));
        assert_eq!(req.store_type.unwrap(), "disk");
    }
}

