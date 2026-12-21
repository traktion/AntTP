#[double]
use crate::client::ChunkCachingClient;
use crate::controller::{DataSeed, StoreType};
use crate::error::chunk_error::ChunkError;
use crate::error::identity_error::IdentityError;
use crate::error::pointer_error::PointerError;
use crate::error::{CreateError, GetError, UpdateError};
use crate::model::pnr::{PnrRecord, PnrRecordType, PnrZone};
use crate::service::identity_service::IdentityService;
use crate::service::pointer_name_resolver::PointerNameResolver;
use crate::service::pointer_service::{Pointer, PointerService};
use crate::service::{validate_immutable_record, validate_immutable_records};
use actix_web::web::Data;
use ant_core::data::{DataChunk, XorName, MAX_CHUNK_SIZE};
use bytes::Bytes;
use hex::FromHex;
use log::{info, warn};
use mockall_double::double;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;
use tokio::sync::{Mutex, MutexGuard};

/// Maximum pointer hops followed from the public resolver pointer to the zone chunk.
const MAX_POINTER_HOPS: usize = 10;

const ZONE_LOCKS: usize = 64;

/// Where a PNR name currently resolves to.
struct PnrChain {
    /// Pointer that the name is derived to in its namespace.
    resolver_address: String,
    /// Last pointer before the zone chunk (the owner's personal pointer), if mutable.
    personal_address: Option<String>,
    /// Whether the last pointer before the zone chunk can never change again.
    is_final: bool,
    /// Zone chunk holding the records.
    zone_address: String,
}

/// Pointer Name Resolver (PNR) zones.
///
/// Mutable zone: public resolver pointer (final, transferred) → personal pointer (mutable) → zone chunk.
/// Immutable zone: public resolver pointer (final, frozen) → zone chunk.
///
/// The data seed chooses the namespace, which the public resolver pointer is derived from. In the
/// personal one only the holder of the app seed can claim a name, so there is no public pointer:
/// Mutable zone: personal pointer (mutable) → zone chunk.
/// Immutable zone: personal pointer (final, frozen) → zone chunk.
#[derive(Clone)]
pub struct PnrService {
    chunk_caching_client: ChunkCachingClient,
    pointer_service: Data<PointerService>,
    /// Checks and resolves the identities of `ID` records.
    identity_service: IdentityService,
    /// Held from checking that a name is free until its pointers are written, so that two requests can't
    /// both claim it, in the same namespace or in different ones. Also held from reading a zone until its
    /// change is written, so that two updates at once can't lose one of them. Names share a lock by hash.
    zone_locks: Arc<Vec<Mutex<()>>>,
}

impl PnrService {
    pub fn new(chunk_caching_client: ChunkCachingClient, pointer_service: Data<PointerService>, identity_service: IdentityService) -> Self {
        Self { chunk_caching_client, pointer_service, identity_service, zone_locks: Arc::new((0..ZONE_LOCKS).map(|_| Mutex::new(())).collect()) }
    }

    async fn lock_zone(&self, name: &str) -> MutexGuard<'_, ()> {
        let mut hasher = DefaultHasher::new();
        name.hash(&mut hasher);
        self.zone_locks[hasher.finish() as usize % ZONE_LOCKS].lock().await
    }

    pub async fn create_mutable_pnr(&self, mut pnr_zone: PnrZone, store_type: StoreType, data_seed: DataSeed) -> Result<PnrZone, PointerError> {
        pnr_zone.name = validate_name(&pnr_zone.name)?;
        validate_records(&pnr_zone.records, Mutability::Mutable).map_err(CreateError::InvalidData)?;
        let _zone_lock = self.lock_zone(&pnr_zone.name).await;
        self.ensure_name_available(&pnr_zone.name, &store_type, &data_seed).await?;
        if data_seed != DataSeed::Personal {
            self.ensure_personal_pointer_unused(&pnr_zone.name, &store_type).await?;
        }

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
        if data_seed == DataSeed::Personal {
            info!("Created mutable personal PNR zone [{}] at address [{}]", pnr_zone.name, personal_address);
            return Ok(PnrZone::new(pnr_zone.name, pnr_zone.records, Some(personal_address.clone()), Some(personal_address)).with_command_ids(command_ids));
        }
        let resolver_pointer = self.pointer_service.create_pointer(
            Pointer::new(Some(pnr_zone.name.clone()), personal_address.clone(), None, None, None, Some("pointer".to_string())).with_final(true),
            store_type,
            data_seed,
        ).await?;
        info!("Created mutable PNR zone [{}] at resolver address [{:?}]", pnr_zone.name, resolver_pointer.address);
        command_ids.extend(resolver_pointer.command_ids.unwrap_or_default());

        Ok(PnrZone::new(pnr_zone.name, pnr_zone.records, resolver_pointer.address, Some(personal_address)).with_command_ids(command_ids))
    }

    pub async fn create_immutable_pnr(&self, mut pnr_zone: PnrZone, store_type: StoreType, data_seed: DataSeed) -> Result<PnrZone, PointerError> {
        pnr_zone.name = validate_name(&pnr_zone.name)?;
        validate_records(&pnr_zone.records, Mutability::Immutable).map_err(CreateError::InvalidData)?;
        validate_immutable_records(&pnr_zone.records)?;
        let _zone_lock = self.lock_zone(&pnr_zone.name).await;
        self.ensure_name_available(&pnr_zone.name, &store_type, &data_seed).await?;
        self.ensure_first_documents(&pnr_zone.records).await?;

        // 1. zone chunk, 2. public resolver pointer frozen on it
        let (zone_address, mut command_ids) = self.put_zone(&pnr_zone, store_type.clone()).await?;
        let resolver_pointer = self.pointer_service.create_pointer(
            Pointer::new(Some(pnr_zone.name.clone()), zone_address, None, None, None, Some("chunk".to_string())).with_final(true),
            store_type,
            data_seed,
        ).await?;
        info!("Created immutable PNR zone [{}] at resolver address [{:?}]", pnr_zone.name, resolver_pointer.address);
        command_ids.extend(resolver_pointer.command_ids.unwrap_or_default());

        Ok(PnrZone::new(pnr_zone.name, pnr_zone.records, resolver_pointer.address, None).with_command_ids(command_ids))
    }

    pub async fn update_pnr(&self, name: String, pnr_zone: PnrZone, store_type: StoreType, data_seed: DataSeed) -> Result<PnrZone, PointerError> {
        let name = name.trim().to_string();
        validate_records(&pnr_zone.records, Mutability::Mutable).map_err(UpdateError::InvalidData)?;
        let _zone_lock = self.lock_zone(&name).await;
        self.write_update(name, pnr_zone, store_type, data_seed).await
    }

    /// Replaces the zone. The lock of the name must be held.
    async fn write_update(&self, name: String, mut pnr_zone: PnrZone, store_type: StoreType, data_seed: DataSeed) -> Result<PnrZone, PointerError> {
        pnr_zone.name = pnr_zone.name.trim().to_string();

        let chain = self.resolve_chain(&name, data_seed.clone()).await?;
        let personal_address = match chain.personal_address {
            Some(personal_address) if !chain.is_final => personal_address,
            _ => return Err(UpdateError::InvalidData("Cannot update an immutable PNR zone".to_string()).into()),
        };
        // only the owner of the personal pointer can update it (address must derive from name + personal key),
        // which is checked before the zone is paid for
        if personal_address != self.pointer_service.get_named_address(&name, DataSeed::Personal)? {
            return Err(UpdateError::NotDerivedAddress(format!("PNR zone [{}] is owned by someone else", name)).into());
        }
        // a personal name can also be an ordinary pointer, which must not be replaced with a zone
        if data_seed == DataSeed::Personal && let Err(e) = self.read_zone(&chain.zone_address).await {
            return Err(match e {
                PointerError::GetError(GetError::Decode(_)) => UpdateError::InvalidData(
                    format!("Personal pointer [{}] does not lead to a PNR zone", name)).into(),
                e => e,
            });
        }

        let (zone_address, mut command_ids) = self.put_zone(&pnr_zone, store_type.clone()).await?;
        let personal_pointer = self.pointer_service.update_pointer(
            personal_address.clone(),
            Pointer::new(Some(name.clone()), zone_address, None, None, None, Some("chunk".to_string())),
            store_type,
            DataSeed::Personal,
        ).await?;
        command_ids.extend(personal_pointer.command_ids.unwrap_or_default());

        Ok(PnrZone::new(name, pnr_zone.records, Some(chain.resolver_address), Some(personal_address)).with_command_ids(command_ids))
    }

    pub async fn get_pnr(&self, name: String, data_seed: DataSeed) -> Result<PnrZone, PointerError> {
        let name = name.trim().to_string();
        let chain = self.resolve_chain(&name, data_seed).await?;

        let mut pnr_zone = self.read_zone(&chain.zone_address).await?;

        if chain.personal_address.is_none() {
            pnr_zone.records.retain(|key, record| {
                if let Err(e) = validate_immutable_record(record) {
                    warn!("Removing invalid record '{}' in immutable PNR zone '{}': {}", key, name, e);
                    false
                } else {
                    true
                }
            });
        }
        if chain.personal_address.is_some() || !chain.is_final {
            // e.g. written by another client: whoever holds the seed of a zone that can change could redirect it
            pnr_zone.records.retain(|key, record| {
                if record.record_type == PnrRecordType::ID {
                    warn!("Removing ID record '{}' in mutable PNR zone '{}': ID records are only allowed in immutable zones", key, name);
                    false
                } else {
                    true
                }
            });
        }
        // only ever set when a record is requested by itself
        pnr_zone.records.values_mut().for_each(|record| record.identity = None);

        Ok(PnrZone::new(name, pnr_zone.records, Some(chain.resolver_address), chain.personal_address))
    }

    /// The record of the zone. An `ID` record has its identity too, resolved to the head of its
    /// chain. If it can't be resolved, the record is still returned, without it.
    pub async fn get_pnr_record(&self, name: String, record_key: String, store_type: StoreType, data_seed: DataSeed) -> Result<PnrRecord, PointerError> {
        let record_key = record_key.trim();
        let mut record = self.get_pnr(name.clone(), data_seed).await?.records.remove(record_key)
            .ok_or_else(|| GetError::RecordNotFound(format!("PNR zone [{}] has no record [{}]", name.trim(), record_key)))?;
        // only immutable zones keep their ID records
        if record.record_type == PnrRecordType::ID && let Some(address) = record.address.clone() {
            match self.identity_service.resolve_head(address.clone(), store_type).await {
                Ok(identity) => record.identity = Some(identity),
                Err(e) => warn!("Cannot resolve identity [{}] of ID record '{}' in PNR zone '{}': {}", address, record_key, name.trim(), e),
            }
        }
        Ok(record)
    }

    pub async fn append_pnr(&self, name: String, pnr_zone: PnrZone, store_type: StoreType, data_seed: DataSeed) -> Result<PnrZone, PointerError> {
        self.merge_into_pnr(name, pnr_zone.records, store_type, data_seed).await
    }

    pub async fn update_pnr_record(&self, name: String, record_key: String, record: PnrRecord, store_type: StoreType, data_seed: DataSeed) -> Result<PnrZone, PointerError> {
        self.merge_into_pnr(name, [(record_key, record)].into(), store_type, data_seed).await
    }

    /// Adds the records to the zone, replacing the ones with the same names.
    async fn merge_into_pnr(&self, name: String, records: HashMap<String, PnrRecord>, store_type: StoreType, data_seed: DataSeed) -> Result<PnrZone, PointerError> {
        let name = name.trim().to_string();
        validate_records(&records, Mutability::Mutable).map_err(UpdateError::InvalidData)?;
        let _zone_lock = self.lock_zone(&name).await;

        let mut existing_pnr_zone = self.get_pnr(name.clone(), data_seed.clone()).await?;
        merge_records(&mut existing_pnr_zone, records);

        self.write_update(name, existing_pnr_zone, store_type, data_seed).await
    }

    async fn read_zone(&self, zone_address: &str) -> Result<PnrZone, PointerError> {
        let chunk = self.chunk_caching_client.chunk_get_internal(&XorName::from_hex(zone_address)?).await
            .map_err(|e| GetError::RecordNotFound(format!("PNR zone chunk [{}] not found: {}", zone_address, e)))?;
        Ok(serde_json::from_slice(chunk.content.as_ref())
            .map_err(|e| GetError::Decode(format!("PNR zone chunk [{}] is invalid: {}", zone_address, e)))?)
    }

    /// Writes the zone chunk, and returns its address and the IDs of the commands queued to write it.
    async fn put_zone(&self, pnr_zone: &PnrZone, store_type: StoreType) -> Result<(String, Vec<String>), PointerError> {
        let zone_json = serde_json::to_vec(pnr_zone)
            .map_err(|e| CreateError::Serialization(e.to_string()))?;
        if zone_json.len() > MAX_CHUNK_SIZE {
            return Err(CreateError::TooLarge(format!(
                "PNR zone [{}] would be [{}] bytes as JSON, but a zone can be [{}] at most", pnr_zone.name, zone_json.len(), MAX_CHUNK_SIZE)).into());
        }
        let written = self.chunk_caching_client
            .chunk_put(&DataChunk::from_content(Bytes::from(zone_json)), store_type).await
            .map_err(zone_error)?;
        Ok((hex::encode(written.value), crate::service::command_ids(&written.command_ids)))
    }

    /// Names are first-come, first-served: refuse before paying if the pointer of the name exists.
    async fn ensure_name_available(&self, name: &str, store_type: &StoreType, data_seed: &DataSeed) -> Result<(), PointerError> {
        let address = self.pointer_service.get_named_address(name, data_seed.clone())?;
        if self.pointer_exists(&address, store_type).await? {
            return Err(CreateError::InvalidData(format!("PNR name [{}] is already registered at [{}]", name, address)).into());
        }
        Ok(())
    }

    /// The owner has one personal pointer for a name, whatever the namespace. If it is in use already,
    /// registering the name would lead everyone to what it points to, for good.
    ///
    /// Known and accepted: this can miss a pointer that was just created by another AntTP instance with
    /// the same app seed, if this one looked it up before and still has "not found" cached. The network
    /// then refuses to create the personal pointer again, but the public pointer is still transferred to
    /// it, so the zone made by the other instance becomes public. It is rare, so the cache is not bypassed.
    ///
    /// `ensure_name_available` has the same gap: an immutable personal zone would then replace the
    /// pointer made by the other instance, for good, as the network lets its owner finalize it.
    async fn ensure_personal_pointer_unused(&self, name: &str, store_type: &StoreType) -> Result<(), PointerError> {
        let address = self.pointer_service.get_named_address(name, DataSeed::Personal)?;
        if self.pointer_exists(&address, store_type).await? {
            return Err(CreateError::InvalidData(format!(
                "PNR name [{}] is already used by your personal pointer [{}]. Registering it here as well would make what that pointer leads to available in this namespace, permanently. Use another name. If that is what you want, or an earlier attempt to register this name did not finish, create a final pointer to it with this name and data seed in the pointer API",
                name, address)).into());
        }
        Ok(())
    }

    /// An `ID` record must lead to the first document of an identity, or the name would not lead to
    /// the whole chain. Checked before anything is paid for.
    async fn ensure_first_documents(&self, records: &HashMap<String, PnrRecord>) -> Result<(), PointerError> {
        for (key, record) in records {
            let (PnrRecordType::ID, Some(address)) = (record.record_type, &record.address) else { continue };
            if let Err(e) = self.identity_service.check_first_document(address.trim()).await {
                let reason = format!("Invalid ID record '{}': {}", key, e);
                return Err(match e {
                    IdentityError::NetworkOffline(_) | IdentityError::ChunkError(_) => GetError::NetworkOffline(reason).into(),
                    _ => CreateError::InvalidData(reason).into(),
                });
            }
        }
        Ok(())
    }

    /// Pointers only kept locally (memory/disk) are not published, so only the cache is checked for them.
    async fn pointer_exists(&self, address: &str, store_type: &StoreType) -> Result<bool, PointerError> {
        // the address is hex, so the data seed isn't used
        if *store_type != StoreType::Network {
            return Ok(self.pointer_service.get_cached_pointer(address.to_string(), DataSeed::Resolver).await?.is_some());
        }
        match self.pointer_service.get_pointer(address.to_string(), DataSeed::Resolver).await {
            Ok(_) => Ok(true),
            Err(PointerError::GetError(GetError::RecordNotFound(_))) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Follows the pointers from the pointer of the name, in the namespace of the data seed, to the zone chunk.
    async fn resolve_chain(&self, name: &str, data_seed: DataSeed) -> Result<PnrChain, PointerError> {
        let resolver_address = self.pointer_service.get_named_address(name, data_seed.clone())?;
        let mut at = resolver_address.clone();
        let mut personal_address = None;
        for _ in 0..MAX_POINTER_HOPS {
            let pointer = self.pointer_service.get_pointer(at.clone(), DataSeed::Resolver).await?;
            let is_final = pointer.is_final.unwrap_or(false);
            match pointer.target_kind.as_deref() {
                Some("pointer") => {
                    personal_address = Some(pointer.content.clone());
                    at = pointer.content;
                }
                Some("chunk") => {
                    // a personal name has no public pointer, so its own pointer is the owner's
                    if personal_address.is_none() && data_seed == DataSeed::Personal && !is_final {
                        personal_address = Some(at);
                    }
                    return Ok(PnrChain { resolver_address, personal_address, is_final, zone_address: pointer.content });
                }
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

/// Whether a zone can be changed after it is created.
#[derive(Clone, Copy, PartialEq)]
enum Mutability {
    Mutable,
    Immutable,
}

fn validate_records(records: &HashMap<String, PnrRecord>, mutability: Mutability) -> Result<(), String> {
    for (key, record) in records {
        record.content().map_err(|e| format!("Invalid PNR record '{}': {}", key, e))?;
        if record.record_type == PnrRecordType::ID && mutability == Mutability::Mutable {
            return Err(format!(
                "Invalid PNR record '{}': ID records are only allowed in immutable zones, as whoever holds the seed of a mutable zone could redirect it", key));
        }
    }
    Ok(())
}

fn merge_records(pnr_zone: &mut PnrZone, records: HashMap<String, PnrRecord>) {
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
    use crate::client::{MockChunkCachingClient, MockPointerCachingClient};
    use crate::config::anttp_config::AntTpConfig;
    use crate::service::resolver_service::MockResolverService;
    use crate::service::{get_secret_key, pointer_key_from_name};
    use ant_core::data::{PointerTarget, PointerTargetKind, FINAL_COUNTER};
    use clap::Parser;

    #[test]
    fn test_merge_records_trims_and_replaces() {
        let mut zone = PnrZone::new("example".to_string(), HashMap::from([
            ("old".to_string(), PnrRecord::a("addr1".to_string(), 60)),
            ("keep".to_string(), PnrRecord::a("addr2".to_string(), 60)),
        ]), None, None);

        merge_records(&mut zone, HashMap::from([
            ("old".to_string(), PnrRecord::a("addr3".to_string(), 120)),
            ("text".to_string(), PnrRecord::txt("hello".to_string(), 60)),
            (" new ".to_string(), PnrRecord::a("addr4".to_string(), 60)),
        ]));

        assert_eq!(zone.records.len(), 4);
        assert_eq!(zone.records.get("old").unwrap().address.as_deref(), Some("addr3"));
        assert_eq!(zone.records.get("old").unwrap().ttl, 120);
        assert_eq!(zone.records.get("text").unwrap().text.as_deref(), Some("hello"));
        assert_eq!(zone.records.get("keep").unwrap().address.as_deref(), Some("addr2"));
        assert_eq!(zone.records.get("new").unwrap().address.as_deref(), Some("addr4"));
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
    fn test_validate_immutable_records() {
        let valid = HashMap::from([("valid".to_string(), PnrRecord::a("a".repeat(64), 60))]);
        assert!(validate_immutable_records(&valid).is_ok());
        let too_short = HashMap::from([("invalid".to_string(), PnrRecord::a("a".repeat(63), 60))]);
        assert!(validate_immutable_records(&too_short).is_err());
        let non_hex = HashMap::from([("invalid".to_string(), PnrRecord::a("g".repeat(64), 60))]);
        assert!(validate_immutable_records(&non_hex).is_err());
        let text = HashMap::from([("text".to_string(), PnrRecord::txt("hello".to_string(), 60))]);
        assert!(validate_immutable_records(&text).is_ok());
    }

    const TARGET: [u8; 32] = [7; 32];

    fn config(app_seed: &str) -> AntTpConfig {
        AntTpConfig::try_parse_from(&["anttp", "--app-private-seed", app_seed]).unwrap()
    }

    /// A service that knows `pointers`. Its mocks panic on any write, so nothing can be paid for.
    fn read_only_service(config: &AntTpConfig, pointers: Vec<ant_core::data::Pointer>) -> PnrService {
        let mut pointer_client = MockPointerCachingClient::default();
        pointer_client.expect_pointer_get().returning(move |address| pointers.iter()
            .find(|pointer| pointer.address() == *address).cloned()
            .ok_or_else(|| GetError::RecordNotFound("none".to_string()).into()));
        let mut resolver_service = MockResolverService::default();
        resolver_service.expect_is_immutable_address().returning(|address| address.len() == 64);
        let pointer_service = Data::new(PointerService::new(pointer_client, config.clone(), resolver_service));
        let identity_service = IdentityService::new(MockChunkCachingClient::default(), pointer_service.clone(),
            crate::service::crypto_service::CryptoService::new(config.clone()), config.clone());
        PnrService::new(MockChunkCachingClient::default(), pointer_service, identity_service)
    }

    /// Serves `chunks` by address, to the identity service only. Writes still panic.
    fn with_identity_chunks(mut service: PnrService, chunks: Vec<DataChunk>) -> PnrService {
        let mut chunk_client = MockChunkCachingClient::default();
        chunk_client.expect_chunk_get_internal().returning(move |address| chunks.iter()
            .find(|chunk| chunk.address == *address).cloned()
            .ok_or_else(|| GetError::RecordNotFound("none".to_string()).into()));
        service.identity_service = IdentityService::new(chunk_client, service.pointer_service.clone(),
            crate::service::crypto_service::CryptoService::new(AntTpConfig::try_parse_from(["anttp"]).unwrap()),
            AntTpConfig::try_parse_from(["anttp"]).unwrap());
        service
    }

    fn pointer(config: &AntTpConfig, seed: DataSeed, kind: PointerTargetKind, target: XorName, is_final: bool) -> ant_core::data::Pointer {
        let (owner, secret_key) = pointer_key_from_name(&get_secret_key(config, seed).unwrap(), "mycat");
        let counter = if is_final { FINAL_COUNTER } else { 0 };
        ant_core::data::Pointer::sign(&secret_key, &owner, counter, PointerTarget::new(kind, target)).unwrap()
    }

    fn zone() -> PnrZone {
        PnrZone::new("mycat".to_string(), HashMap::new(), None, None)
    }

    #[tokio::test]
    async fn test_zone_of_another_app_seed_is_refused_before_writing() {
        let seed = DataSeed::Custom("my-recipes".to_string());
        let (creator, other) = (config("the seed of the creator"), config("the seed of another"));
        let owned = pointer(&creator, DataSeed::Personal, PointerTargetKind::Chunk, XorName::from(TARGET), false);
        let public = pointer(&creator, seed.clone(), PointerTargetKind::Pointer, owned.address(), true);
        let service = read_only_service(&other, vec![owned.clone(), public.clone()]);

        // the same name and seed lead to the same zone on both
        let chain = service.resolve_chain("mycat", seed.clone()).await.unwrap();
        assert_eq!(chain.resolver_address, hex::encode(public.address()));
        assert_eq!(chain.personal_address, Some(hex::encode(owned.address())));

        let updated = service.update_pnr("mycat".to_string(), zone(), StoreType::Network, seed.clone()).await;
        assert!(matches!(updated, Err(PointerError::UpdateError(UpdateError::NotDerivedAddress(_)))));
        let claimed = service.create_mutable_pnr(zone(), StoreType::Network, seed).await;
        assert!(matches!(claimed, Err(PointerError::CreateError(CreateError::InvalidData(_)))));
    }

    #[tokio::test]
    async fn test_name_of_a_personal_pointer_is_refused_before_writing() {
        let config = config("the seed of the creator");
        let personal = pointer(&config, DataSeed::Personal, PointerTargetKind::Chunk, XorName::from(TARGET), false);
        let service = read_only_service(&config, vec![personal]);
        for seed in [DataSeed::Resolver, DataSeed::Custom("my-recipes".to_string()), DataSeed::Personal] {
            let created = service.create_mutable_pnr(zone(), StoreType::Network, seed.clone()).await;
            assert!(matches!(created, Err(PointerError::CreateError(CreateError::InvalidData(_)))), "{:?}", seed);
        }
        let created = service.create_immutable_pnr(zone(), StoreType::Network, DataSeed::Personal).await;
        assert!(matches!(created, Err(PointerError::CreateError(CreateError::InvalidData(_)))));
    }

    #[tokio::test]
    async fn test_zone_with_a_final_personal_pointer_is_refused_before_writing() {
        let config = config("the seed of the creator");
        let personal = pointer(&config, DataSeed::Personal, PointerTargetKind::Chunk, XorName::from(TARGET), true);
        let public = pointer(&config, DataSeed::Resolver, PointerTargetKind::Pointer, personal.address(), true);
        let service = read_only_service(&config, vec![personal, public]);
        for seed in [DataSeed::Personal, DataSeed::Resolver] {
            let updated = service.update_pnr("mycat".to_string(), zone(), StoreType::Network, seed.clone()).await;
            assert!(matches!(updated, Err(PointerError::UpdateError(UpdateError::InvalidData(_)))), "{:?}", seed);
        }
    }

    #[tokio::test]
    async fn test_invalid_records_are_refused_before_writing() {
        let service = read_only_service(&config("the seed of the creator"), vec![]);
        let invalid = PnrRecord { address: None, ..PnrRecord::a("ab".to_string(), 60) };
        let zone = || PnrZone::new("mycat".to_string(), HashMap::from([("www".to_string(), invalid.clone())]), None, None);
        let (name, store, seed) = (|| "mycat".to_string(), StoreType::Network, DataSeed::Resolver);
        for result in [
            service.create_mutable_pnr(zone(), store.clone(), seed.clone()).await,
            service.create_immutable_pnr(zone(), store.clone(), seed.clone()).await,
            service.update_pnr(name(), zone(), store.clone(), seed.clone()).await,
            service.append_pnr(name(), zone(), store.clone(), seed.clone()).await,
            service.update_pnr_record(name(), "www".to_string(), invalid.clone(), store, seed).await,
        ] {
            assert!(matches!(result, Err(PointerError::CreateError(CreateError::InvalidData(_)) | PointerError::UpdateError(UpdateError::InvalidData(_)))), "{:?}", result);
        }
    }

    #[tokio::test]
    async fn test_id_records_are_refused_in_mutable_zones_before_writing() {
        let service = read_only_service(&config("the seed of the creator"), vec![]);
        let id = PnrRecord::id("a".repeat(64), 60);
        let zone = || PnrZone::new("mycat".to_string(), HashMap::from([("".to_string(), id.clone())]), None, None);
        let (name, store, seed) = (|| "mycat".to_string(), StoreType::Network, DataSeed::Resolver);
        for result in [
            service.create_mutable_pnr(zone(), store.clone(), seed.clone()).await,
            service.update_pnr(name(), zone(), store.clone(), seed.clone()).await,
            service.append_pnr(name(), zone(), store.clone(), seed.clone()).await,
            service.update_pnr_record(name(), "".to_string(), id.clone(), store, seed).await,
        ] {
            match result {
                Err(PointerError::CreateError(CreateError::InvalidData(e)) | PointerError::UpdateError(UpdateError::InvalidData(e))) =>
                    assert!(e.contains("only allowed in immutable zones"), "{}", e),
                other => panic!("{:?}", other),
            }
        }
    }

    #[tokio::test]
    async fn test_id_records_need_the_first_document_of_an_identity() {
        use crate::model::identity::IdentityDocument;
        let keypair = |seed: &str| ant_core::data::ml_dsa_65().generate_keypair_from_seed(&AntTpConfig::derive_app_seed(seed));
        let ((k0, s0), (k1, s1), (k2, _)) = (keypair("a seed of the pnr tests"), keypair("another seed of the pnr tests"), keypair("a third seed of the pnr tests"));
        let document = |secret_key, content| DataChunk::from_content(IdentityDocument::sign(secret_key, &content).unwrap());
        let d0 = document(&s0, IdentityDocument::content(&k0, &k1, None, vec![], Default::default()));
        let d1 = document(&s1, IdentityDocument::content(&k1, &k2, Some(d0.address), vec![], Default::default()));
        let not_a_document = DataChunk::from_content(Bytes::from_static(b"not a document"));
        let service = with_identity_chunks(read_only_service(&config("the seed of the creator"), vec![]), vec![d1.clone(), not_a_document.clone()]);

        for address in [d1.address, not_a_document.address, XorName::from(TARGET)] {
            let zone = PnrZone::new("mycat".to_string(), HashMap::from([("id".to_string(), PnrRecord::id(hex::encode(address), 60))]), None, None);
            // the mocks panic on a write
            let created = service.create_immutable_pnr(zone, StoreType::Network, DataSeed::Resolver).await;
            assert!(matches!(created, Err(PointerError::CreateError(CreateError::InvalidData(_)))), "{:?}", created);
        }
        let zone = PnrZone::new("mycat".to_string(), HashMap::from([("id".to_string(), PnrRecord::id("ab".to_string(), 60))]), None, None);
        assert!(service.create_immutable_pnr(zone, StoreType::Network, DataSeed::Resolver).await.is_err());
    }

    #[tokio::test]
    async fn test_id_records_are_removed_from_mutable_zones() {
        let config = config("the seed of the creator");
        let records = HashMap::from([
            ("".to_string(), PnrRecord::a("a".repeat(64), 60)),
            ("id".to_string(), PnrRecord::id("b".repeat(64), 60)),
        ]);
        let chunk = DataChunk::from_content(Bytes::from(serde_json::to_vec(&PnrZone::new("mycat".to_string(), records, None, None)).unwrap()));
        let personal = pointer(&config, DataSeed::Personal, PointerTargetKind::Chunk, chunk.address, false);
        let mutable = vec![personal.clone(), pointer(&config, DataSeed::Resolver, PointerTargetKind::Pointer, personal.address(), true)];
        let immutable = vec![pointer(&config, DataSeed::Resolver, PointerTargetKind::Chunk, chunk.address, true)];
        // a resolver pointer to the zone chunk that is not final could still be redirected
        let not_final = vec![pointer(&config, DataSeed::Resolver, PointerTargetKind::Chunk, chunk.address, false)];
        for (pointers, is_immutable) in [(mutable, false), (immutable, true), (not_final, false)] {
            let mut service = read_only_service(&config, pointers);
            let zone_chunk = chunk.clone();
            service.chunk_caching_client.expect_chunk_get_internal().returning(move |_| Ok(zone_chunk.clone()));

            let zone = service.get_pnr("mycat".to_string(), DataSeed::Resolver).await.unwrap();
            // an immutable zone keeps it, as it is stored
            assert_eq!(zone.records.contains_key("id"), is_immutable, "immutable: {}", is_immutable);
            assert!(zone.records.values().all(|record| record.identity.is_none()));
            assert!(zone.records.contains_key(""));
        }
    }

    #[tokio::test]
    async fn test_zone_can_fill_a_chunk_but_not_more() {
        let zone = |text: usize| PnrZone::new("mycat".to_string(), HashMap::from([("".to_string(), PnrRecord::txt("a".repeat(text), 60))]), None, None);
        let room = MAX_CHUNK_SIZE - serde_json::to_vec(&zone(0)).unwrap().len();
        let mut service = read_only_service(&config("the seed of the creator"), vec![]);
        // the mocks panic on a write
        let refused = service.create_mutable_pnr(zone(room + 1), StoreType::Network, DataSeed::Resolver).await;
        assert!(matches!(refused, Err(PointerError::CreateError(CreateError::TooLarge(_)))), "{:?}", refused);

        service.chunk_caching_client.expect_chunk_put().once()
            .returning(|chunk, _| Ok(crate::client::Written::new(chunk.address, None)));
        service.put_zone(&zone(room), StoreType::Network).await.unwrap();
    }
}
