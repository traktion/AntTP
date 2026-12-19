#[double]
use crate::client::ChunkCachingClient;
use crate::controller::{DataSeed, StoreType};
use crate::error::chunk_error::ChunkError;
use crate::error::pointer_error::PointerError;
use crate::error::{CreateError, GetError, UpdateError};
use crate::model::pnr::{PnrRecord, PnrZone};
use crate::service::pointer_name_resolver::PointerNameResolver;
use crate::service::pointer_service::{Pointer, PointerService};
use crate::service::{validate_immutable_address, validate_immutable_addresses};
use actix_web::web::Data;
use ant_core::data::{DataChunk, XorName};
use bytes::Bytes;
use hex::FromHex;
use log::{info, warn};
use mockall_double::double;

/// Maximum pointer hops followed from the public resolver pointer to the zone chunk.
const MAX_POINTER_HOPS: usize = 10;

/// Where a PNR name currently resolves to.
struct PnrChain {
    /// Public resolver pointer (shared namespace, final).
    resolver_address: String,
    /// Last pointer before the zone chunk (the owner's personal pointer), if mutable.
    personal_address: Option<String>,
    /// Zone chunk holding the records.
    zone_address: String,
}

/// Pointer Name Resolver (PNR) zones.
///
/// Mutable zone: public resolver pointer (final, transferred) → personal pointer (mutable) → zone chunk.
/// Immutable zone: public resolver pointer (final, frozen) → zone chunk.
#[derive(Clone)]
pub struct PnrService {
    chunk_caching_client: ChunkCachingClient,
    pointer_service: Data<PointerService>,
}

impl PnrService {
    pub fn new(chunk_caching_client: ChunkCachingClient, pointer_service: Data<PointerService>) -> Self {
        Self { chunk_caching_client, pointer_service }
    }

    pub async fn create_mutable_pnr(&self, mut pnr_zone: PnrZone, store_type: StoreType) -> Result<PnrZone, PointerError> {
        pnr_zone.name = validate_name(&pnr_zone.name)?;
        self.ensure_name_available(&pnr_zone.name, &store_type).await?;

        // 1. zone chunk, 2. mutable personal pointer to it, 3. public resolver pointer transferred to it
        let (zone_address, mut command_ids) = self.put_zone(&pnr_zone, store_type.clone()).await?;
        let personal_pointer = self.pointer_service.create_pointer(
            Pointer::new(Some(pnr_zone.name.clone()), zone_address, None, None, None, Some("chunk".to_string())),
            store_type.clone(),
            DataSeed::Personal,
        ).await?;
        let personal_address = personal_pointer.address.clone()
            .ok_or_else(|| CreateError::InvalidData("personal pointer has no address".to_string()))?;
        command_ids.extend(personal_pointer.command_ids.unwrap_or_default());
        let resolver_pointer = self.pointer_service.create_pointer(
            Pointer::new(Some(pnr_zone.name.clone()), personal_address.clone(), None, None, None, Some("pointer".to_string())).with_final(true),
            store_type,
            DataSeed::Resolver,
        ).await?;
        info!("Created mutable PNR zone [{}] at resolver address [{:?}]", pnr_zone.name, resolver_pointer.address);
        command_ids.extend(resolver_pointer.command_ids.unwrap_or_default());

        Ok(PnrZone::new(pnr_zone.name, pnr_zone.records, resolver_pointer.address, Some(personal_address)).with_command_ids(command_ids))
    }

    pub async fn create_immutable_pnr(&self, mut pnr_zone: PnrZone, store_type: StoreType) -> Result<PnrZone, PointerError> {
        pnr_zone.name = validate_name(&pnr_zone.name)?;
        validate_immutable_addresses(&pnr_zone.records)?;
        self.ensure_name_available(&pnr_zone.name, &store_type).await?;

        // 1. zone chunk, 2. public resolver pointer frozen on it
        let (zone_address, mut command_ids) = self.put_zone(&pnr_zone, store_type.clone()).await?;
        let resolver_pointer = self.pointer_service.create_pointer(
            Pointer::new(Some(pnr_zone.name.clone()), zone_address, None, None, None, Some("chunk".to_string())).with_final(true),
            store_type,
            DataSeed::Resolver,
        ).await?;
        info!("Created immutable PNR zone [{}] at resolver address [{:?}]", pnr_zone.name, resolver_pointer.address);
        command_ids.extend(resolver_pointer.command_ids.unwrap_or_default());

        Ok(PnrZone::new(pnr_zone.name, pnr_zone.records, resolver_pointer.address, None).with_command_ids(command_ids))
    }

    pub async fn update_pnr(&self, name: String, mut pnr_zone: PnrZone, store_type: StoreType) -> Result<PnrZone, PointerError> {
        let name = name.trim().to_string();
        pnr_zone.name = pnr_zone.name.trim().to_string();

        let chain = self.resolve_chain(&name).await?;
        let personal_address = match chain.personal_address {
            Some(personal_address) => personal_address,
            None => return Err(UpdateError::InvalidData("Cannot update an immutable PNR zone".to_string()).into()),
        };

        let (zone_address, mut command_ids) = self.put_zone(&pnr_zone, store_type.clone()).await?;
        // only the owner of the personal pointer can update it (address must derive from name + personal key)
        let personal_pointer = self.pointer_service.update_pointer(
            personal_address.clone(),
            Pointer::new(Some(name.clone()), zone_address, None, None, None, Some("chunk".to_string())),
            store_type,
            DataSeed::Personal,
        ).await?;
        command_ids.extend(personal_pointer.command_ids.unwrap_or_default());

        Ok(PnrZone::new(name, pnr_zone.records, Some(chain.resolver_address), Some(personal_address)).with_command_ids(command_ids))
    }

    pub async fn get_pnr(&self, name: String) -> Result<PnrZone, PointerError> {
        let name = name.trim().to_string();
        let chain = self.resolve_chain(&name).await?;

        let zone_address = XorName::from_hex(&chain.zone_address)?;
        let chunk = self.chunk_caching_client.chunk_get_internal(&zone_address).await
            .map_err(|e| GetError::RecordNotFound(format!("PNR zone chunk [{}] not found: {}", chain.zone_address, e)))?;
        let mut pnr_zone: PnrZone = serde_json::from_slice(chunk.content.as_ref())
            .map_err(|e| GetError::Decode(format!("PNR zone chunk [{}] is invalid: {}", chain.zone_address, e)))?;

        if chain.personal_address.is_none() {
            pnr_zone.records.retain(|key, record| {
                if let Err(e) = validate_immutable_address(&record.address) {
                    warn!("Removing invalid immutable address for record '{}' in immutable PNR zone '{}': {}", key, name, e);
                    false
                } else {
                    true
                }
            });
        }

        Ok(PnrZone::new(name, pnr_zone.records, Some(chain.resolver_address), chain.personal_address))
    }

    pub async fn append_pnr(&self, name: String, mut pnr_zone: PnrZone, store_type: StoreType) -> Result<PnrZone, PointerError> {
        let name = name.trim().to_string();
        pnr_zone.name = pnr_zone.name.trim().to_string();

        let mut existing_pnr_zone = self.get_pnr(name.clone()).await?;
        merge_records(&mut existing_pnr_zone, pnr_zone.records);

        self.update_pnr(name, existing_pnr_zone, store_type).await
    }

    pub async fn update_pnr_record(&self, name: String, record_key: String, record: PnrRecord, store_type: StoreType) -> Result<PnrZone, PointerError> {
        let name = name.trim().to_string();

        let mut existing_pnr_zone = self.get_pnr(name.clone()).await?;
        merge_records(&mut existing_pnr_zone, [(record_key, record)].into());

        self.update_pnr(name, existing_pnr_zone, store_type).await
    }

    /// Writes the zone chunk, and returns its address and the IDs of the commands queued to write it.
    async fn put_zone(&self, pnr_zone: &PnrZone, store_type: StoreType) -> Result<(String, Vec<String>), PointerError> {
        let zone_json = serde_json::to_vec(pnr_zone)
            .map_err(|e| CreateError::Serialization(e.to_string()))?;
        let written = self.chunk_caching_client
            .chunk_put(&DataChunk::from_content(Bytes::from(zone_json)), store_type).await
            .map_err(zone_error)?;
        Ok((hex::encode(written.value), crate::service::command_ids(&written.command_ids)))
    }

    /// Names are first-come, first-served: refuse before paying if the resolver pointer exists.
    /// Zones only kept locally (memory/disk) are not published, so only the cache is checked.
    async fn ensure_name_available(&self, name: &String, store_type: &StoreType) -> Result<(), PointerError> {
        let resolver_address = self.pointer_service.get_resolver_address(name)?;
        if *store_type != StoreType::Network {
            return match self.pointer_service.get_cached_pointer(resolver_address.clone(), DataSeed::Resolver).await? {
                Some(_) => Err(CreateError::InvalidData(format!("PNR name [{}] is already registered at [{}]", name, resolver_address)).into()),
                None => Ok(()),
            };
        }
        match self.pointer_service.get_pointer(resolver_address.clone(), DataSeed::Resolver).await {
            Ok(_) => Err(CreateError::InvalidData(format!("PNR name [{}] is already registered at [{}]", name, resolver_address)).into()),
            Err(PointerError::GetError(GetError::RecordNotFound(_))) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Follows the pointers from the public resolver pointer to the zone chunk.
    async fn resolve_chain(&self, name: &String) -> Result<PnrChain, PointerError> {
        let resolver_address = self.pointer_service.get_resolver_address(name)?;
        let mut at = resolver_address.clone();
        let mut personal_address = None;
        for _ in 0..MAX_POINTER_HOPS {
            let pointer = self.pointer_service.get_pointer(at.clone(), DataSeed::Resolver).await?;
            match pointer.target_kind.as_deref() {
                Some("pointer") => {
                    personal_address = Some(pointer.content.clone());
                    at = pointer.content;
                }
                Some("chunk") => return Ok(PnrChain { resolver_address, personal_address, zone_address: pointer.content }),
                other => return Err(GetError::Decode(format!("PNR pointer [{}] has unsupported target kind [{:?}]", at, other)).into()),
            }
        }
        Err(GetError::RecordNotFound(format!("PNR pointer chain for [{}] exceeds {} hops", name, MAX_POINTER_HOPS)).into())
    }
}

fn validate_name(name: &str) -> Result<String, PointerError> {
    let name = name.trim().to_string();
    if PointerNameResolver::validate_pnr_name(&name) {
        Ok(name)
    } else {
        Err(CreateError::InvalidData(format!(
            "Invalid PNR name [{}]: use 1-63 letters, digits, '-' or '.', not starting or ending with '-'", name)).into())
    }
}

fn merge_records(pnr_zone: &mut PnrZone, records: std::collections::HashMap<String, PnrRecord>) {
    for (key, record) in records {
        pnr_zone.records.insert(key.trim().to_string(), record);
    }
}

/// Why a zone was not stored. A refused write keeps its status, e.g. when the write queue is full.
fn zone_error(error: ChunkError) -> CreateError {
    match error {
        ChunkError::CreateError(e) => e,
        e => CreateError::InvalidData(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::pnr::PnrRecordType;
    use std::collections::HashMap;

    #[test]
    fn test_merge_records_trims_and_replaces() {
        let mut zone = PnrZone::new("example".to_string(), HashMap::from([
            ("old".to_string(), PnrRecord::new("addr1".to_string(), PnrRecordType::A, 60)),
            ("keep".to_string(), PnrRecord::new("addr2".to_string(), PnrRecordType::A, 60)),
        ]), None, None);

        merge_records(&mut zone, HashMap::from([
            ("old".to_string(), PnrRecord::new("addr3".to_string(), PnrRecordType::X, 120)),
            (" new ".to_string(), PnrRecord::new("addr4".to_string(), PnrRecordType::A, 60)),
        ]));

        assert_eq!(zone.records.len(), 3);
        assert_eq!(zone.records.get("old").unwrap().address, "addr3");
        assert_eq!(zone.records.get("old").unwrap().ttl, 120);
        assert!(matches!(zone.records.get("old").unwrap().record_type, PnrRecordType::X));
        assert_eq!(zone.records.get("keep").unwrap().address, "addr2");
        assert_eq!(zone.records.get("new").unwrap().address, "addr4");
    }

    #[test]
    fn test_refused_zone_keeps_its_status() {
        use actix_web::ResponseError;
        let status = |error: CreateError| PointerError::from(zone_error(error.into())).status_code().as_u16();
        assert_eq!(status(CreateError::QueueFull("full".to_string())), 503);
        assert_eq!(status(CreateError::TooLarge("large".to_string())), 413);
    }

    #[test]
    fn test_validate_name() {
        assert_eq!(validate_name("  my-site ").unwrap(), "my-site");
        assert!(validate_name("").is_err());
        assert!(validate_name("-bad").is_err());
        assert!(validate_name("bad name").is_err());
    }

    #[test]
    fn test_validate_immutable_addresses() {
        let valid = HashMap::from([("valid".to_string(), PnrRecord::new("a".repeat(64), PnrRecordType::A, 60))]);
        assert!(validate_immutable_addresses(&valid).is_ok());
        let too_short = HashMap::from([("invalid".to_string(), PnrRecord::new("a".repeat(63), PnrRecordType::A, 60))]);
        assert!(validate_immutable_addresses(&too_short).is_err());
        let non_hex = HashMap::from([("invalid".to_string(), PnrRecord::new("g".repeat(64), PnrRecordType::A, 60))]);
        assert!(validate_immutable_addresses(&non_hex).is_err());
    }
}
