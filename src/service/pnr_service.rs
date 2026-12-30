#[double]
use crate::client::ChunkCachingClient;
use crate::controller::{DataSeed, StoreType};
use crate::error::chunk_error::ChunkError;
use crate::error::identity_error::IdentityError;
use crate::error::pointer_error::PointerError;
use crate::error::{CreateError, GetError, UpdateError};
use crate::model::pnr::{PnrRecord, PnrRecordType, PnrSignature, PnrZone, PnrZoneRecord, ZoneChunk, ZoneSignature};
use crate::model::pnr_name::{normalise_record_key, PnrName, PnrNameError};
use crate::service::crypto_service::Verified;
use crate::service::identity_filter_service::{IdentityFilter, IdentityFilterService, ZoneSigner};
use crate::service::identity_service::{is_other_signer, Identity, IdentityService, SignerCheck};
use crate::service::pointer_service::{Pointer, PointerService};
use crate::service::{validate_immutable_record, validate_immutable_records};
use actix_web::web::Data;
use ant_core::data::{DataChunk, MlDsaSecretKey, XorName, MAX_CHUNK_SIZE};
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
    /// Counter of the last pointer before the zone chunk, which is the version of the zone.
    counter: Option<u64>,
    /// Zone chunk holding the records.
    zone_address: String,
}

/// The app key, and its current identity document, which sign a zone.
struct Signer {
    secret_key: MlDsaSecretKey,
    identity: Identity,
}

impl Signer {
    /// The signature of a zone it has just signed.
    fn signature(&self) -> PnrSignature {
        PnrSignature {
            document: self.identity.document.clone(),
            identity: self.identity.identity.clone(),
            head: self.identity.head.clone(),
            verified: None,
            key_status: Some(self.identity.key_status),
            invalid_reason: None,
        }
    }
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
///
/// A zone can be signed with the app key (#333), referring to the identity document that holds
/// it, so that readers can check which identity wrote it. See [`ZoneChunk`].
#[derive(Clone)]
pub struct PnrService {
    chunk_caching_client: ChunkCachingClient,
    pointer_service: Data<PointerService>,
    identity_service: Data<IdentityService>,
    identity_filter_service: Data<IdentityFilterService>,
    /// Held from checking that a name is free until its pointers are written, so that two requests can't
    /// both claim it, in the same namespace or in different ones. Also held from reading a zone until its
    /// change is written, so that two updates at once can't lose one of them. Names share a lock by hash.
    zone_locks: Arc<Vec<Mutex<()>>>,
}

impl PnrService {
    pub fn new(chunk_caching_client: ChunkCachingClient, pointer_service: Data<PointerService>, identity_service: Data<IdentityService>, identity_filter_service: Data<IdentityFilterService>) -> Self {
        Self { chunk_caching_client, pointer_service, identity_service, identity_filter_service, zone_locks: Arc::new((0..ZONE_LOCKS).map(|_| Mutex::new(())).collect()) }
    }

    async fn lock_zone(&self, name: &str) -> MutexGuard<'_, ()> {
        let mut hasher = DefaultHasher::new();
        name.hash(&mut hasher);
        self.zone_locks[hasher.finish() as usize % ZONE_LOCKS].lock().await
    }

    pub async fn create_mutable_pnr(&self, mut pnr_zone: PnrZone, store_type: StoreType, data_seed: DataSeed) -> Result<PnrZone, PointerError> {
        pnr_zone.name = new_zone_name(&pnr_zone.name)?;
        pnr_zone.records = normalise_records(pnr_zone.records).map_err(CreateError::InvalidData)?;
        validate_records(&pnr_zone.records, Mutability::Mutable).map_err(CreateError::InvalidData)?;
        let signer = self.signer(pnr_zone.is_signed == Some(true), &store_type).await?;
        let _zone_lock = self.lock_zone(&pnr_zone.name).await;
        self.ensure_name_available(&pnr_zone.name, &store_type, &data_seed).await?;
        if data_seed != DataSeed::Personal {
            self.ensure_personal_pointer_unused(&pnr_zone.name, &store_type).await?;
        }

        // 1. zone chunk, 2. mutable personal pointer to it, 3. public resolver pointer transferred to it
        let resolver_address = self.pointer_service.get_named_address(&pnr_zone.name, data_seed.clone())?;
        let (zone_address, mut command_ids) = self.put_zone(&pnr_zone, &resolver_address, signer.as_ref(), store_type.clone()).await?;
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
            return Ok(written(pnr_zone, Some(personal_address.clone()), Some(personal_address), personal_pointer.counter, signer, command_ids));
        }
        let resolver_pointer = self.pointer_service.create_pointer(
            Pointer::new(Some(pnr_zone.name.clone()), personal_address.clone(), None, None, None, Some("pointer".to_string())).with_final(true),
            store_type,
            data_seed,
        ).await?;
        info!("Created mutable PNR zone [{}] at resolver address [{:?}]", pnr_zone.name, resolver_pointer.address);
        command_ids.extend(resolver_pointer.command_ids.unwrap_or_default());

        Ok(written(pnr_zone, resolver_pointer.address, Some(personal_address), personal_pointer.counter, signer, command_ids))
    }

    pub async fn create_immutable_pnr(&self, mut pnr_zone: PnrZone, store_type: StoreType, data_seed: DataSeed) -> Result<PnrZone, PointerError> {
        pnr_zone.name = new_zone_name(&pnr_zone.name)?;
        pnr_zone.records = normalise_records(pnr_zone.records).map_err(CreateError::InvalidData)?;
        validate_records(&pnr_zone.records, Mutability::Immutable).map_err(CreateError::InvalidData)?;
        validate_immutable_records(&pnr_zone.records)?;
        let signer = self.signer(pnr_zone.is_signed == Some(true), &store_type).await?;
        let _zone_lock = self.lock_zone(&pnr_zone.name).await;
        self.ensure_name_available(&pnr_zone.name, &store_type, &data_seed).await?;
        self.ensure_first_documents(&pnr_zone.records).await?;

        // 1. zone chunk, 2. public resolver pointer frozen on it
        let resolver_address = self.pointer_service.get_named_address(&pnr_zone.name, data_seed.clone())?;
        let (zone_address, mut command_ids) = self.put_zone(&pnr_zone, &resolver_address, signer.as_ref(), store_type.clone()).await?;
        let resolver_pointer = self.pointer_service.create_pointer(
            Pointer::new(Some(pnr_zone.name.clone()), zone_address, None, None, None, Some("chunk".to_string())).with_final(true),
            store_type,
            data_seed,
        ).await?;
        info!("Created immutable PNR zone [{}] at resolver address [{:?}]", pnr_zone.name, resolver_pointer.address);
        command_ids.extend(resolver_pointer.command_ids.unwrap_or_default());

        let version = resolver_pointer.counter;
        Ok(written(pnr_zone, resolver_pointer.address, None, version, signer, command_ids))
    }

    /// Replaces the records of the zone called `name`. The name in `pnr_zone` is not used.
    pub async fn update_pnr(&self, name: String, mut pnr_zone: PnrZone, store_type: StoreType, data_seed: DataSeed) -> Result<PnrZone, PointerError> {
        let name = updated_zone_name(&name)?;
        pnr_zone.records = normalise_records(pnr_zone.records).map_err(UpdateError::InvalidData)?;
        validate_records(&pnr_zone.records, Mutability::Mutable).map_err(UpdateError::InvalidData)?;
        let _zone_lock = self.lock_zone(&name).await;
        self.write_update(name, pnr_zone, store_type, data_seed).await
    }

    /// Replaces the zone. It is signed if `is_signed` is set, or else if the zone it replaces is
    /// signed. The lock of the name must be held.
    async fn write_update(&self, name: String, mut pnr_zone: PnrZone, store_type: StoreType, data_seed: DataSeed) -> Result<PnrZone, PointerError> {
        // the name that is stored, and signed
        pnr_zone.name = name.clone();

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
        let current = if data_seed == DataSeed::Personal || pnr_zone.is_signed.is_none() {
            Some(self.read_zone(&chain.zone_address).await)
        } else {
            None
        };
        // a personal name can also be an ordinary pointer, which must not be replaced with a zone
        if data_seed == DataSeed::Personal && let Some(Err(e)) = current {
            return Err(match e {
                PointerError::GetError(GetError::Decode(_)) => UpdateError::InvalidData(
                    format!("Personal pointer [{}] does not lead to a PNR zone", name)).into(),
                e => e,
            });
        }
        let is_signed = match (pnr_zone.is_signed, current) {
            (Some(is_signed), _) => is_signed,
            (None, Some(Ok(current))) => current.signature.is_some(),
            // the zone can't be read, e.g. its upload failed, so there is nothing to keep signed
            (None, Some(Err(PointerError::GetError(GetError::Decode(_) | GetError::RecordNotFound(_))))) => false,
            (None, Some(Err(e))) => return Err(e),
            (None, None) => false,
        };
        let signer = self.signer(is_signed, &store_type).await?;

        // looked up before the zone is paid for, as the update fails if the pointer can't be found
        self.pointer_service.get_pointer_at(&XorName::from_hex(&personal_address)?).await?;
        let (zone_address, mut command_ids) = self.put_zone(&pnr_zone, &chain.resolver_address, signer.as_ref(), store_type.clone()).await?;
        let personal_pointer = self.pointer_service.update_pointer(
            personal_address.clone(),
            Pointer::new(Some(name.clone()), zone_address, None, None, None, Some("chunk".to_string())),
            store_type,
            DataSeed::Personal,
        ).await?;
        command_ids.extend(personal_pointer.command_ids.unwrap_or_default());

        Ok(written(pnr_zone, Some(chain.resolver_address), Some(personal_address), personal_pointer.counter, signer, command_ids))
    }

    /// The zone of the name, with its version. If it is signed, its signature is verified, looking
    /// up the identity of the signer as `store_type` does. `expected_signer` is a public key, or the
    /// address of an identity document, that the zone must be signed by.
    ///
    /// A signed zone is refused unless `identity_filter` lets its signer through.
    ///
    /// A name beneath a zone, e.g. `blog.mysite`, gives the zone with only that record.
    pub async fn get_pnr(&self, name: String, data_seed: DataSeed, store_type: StoreType, signer: Option<String>, identity_filter: IdentityFilter) -> Result<PnrZone, PointerError> {
        let name = read_name(&name)?;
        let mut pnr_zone = self.get_zone(&name.zone, data_seed, store_type, signer, identity_filter).await?;
        if !name.is_zone() {
            let record = take_record(&mut pnr_zone, &name.record)?;
            pnr_zone.records = [(name.record, record)].into();
        }
        Ok(pnr_zone)
    }

    async fn get_zone(&self, name: &str, data_seed: DataSeed, store_type: StoreType, signer: Option<String>, identity_filter: IdentityFilter) -> Result<PnrZone, PointerError> {
        let deadline = self.identity_filter_service.deadline();
        let check = signer.as_deref().and_then(SignerCheck::parse);
        let (chain, zone) = self.read_named_zone(name, data_seed).await?;
        if let Some(signature) = &zone.signature {
            let zone_signer = ZoneSigner { signature: Arc::new(signature.clone()), resolver_address: chain.resolver_address.clone() };
            self.identity_filter_service.check_zone(identity_filter, &zone_signer, store_type.clone(), deadline).await?;
        }
        let signature = match (&zone.signature, check) {
            (Some(signature), Some(check)) => Some(self.verify_zone(signature, &chain.resolver_address, store_type, check).await),
            (Some(signature), None) => Some(PnrSignature::unverified(signature.signer.clone())),
            (None, _) => None,
        };
        let mut pnr_zone = PnrZone::new(name.to_string(), zone.records, Some(chain.resolver_address), chain.personal_address)
            .with_signed(signature.is_some());
        pnr_zone.version = chain.counter;
        pnr_zone.signature = signature;
        Ok(pnr_zone)
    }

    /// A record of the zone of the name, with the version and signature of the zone, as [`Self::get_pnr`] gives them.
    /// An `ID` record has its identity too, resolved to the head of its chain. If it can't be resolved,
    /// the record is still returned, without it.
    pub async fn get_pnr_record(&self, name: String, record_key: String, data_seed: DataSeed, store_type: StoreType, signer: Option<String>, identity_filter: IdentityFilter) -> Result<PnrZoneRecord, PointerError> {
        let name = read_name(&name)?;
        let record_key = name.record_key(&normalise_record_key(&record_key).map_err(GetError::BadAddress)?);
        let mut pnr_zone = self.get_zone(&name.zone, data_seed, store_type.clone(), signer, identity_filter).await?;
        let record = take_record(&mut pnr_zone, &record_key)?;
        // only zones that can't change keep their ID records
        let identity = match (record.record_type, &record.address) {
            (PnrRecordType::ID, Some(address)) => match self.identity_service.resolve_head(address.clone(), store_type).await {
                Ok(identity) => Some(identity),
                Err(e) => {
                    warn!("Cannot resolve identity [{}] of ID record '{}' in PNR zone '{}': {}", address, record_key, name.zone, e);
                    None
                }
            },
            _ => None,
        };
        Ok(PnrZoneRecord { record, is_signed: pnr_zone.is_signed.unwrap_or(false), version: pnr_zone.version, signature: pnr_zone.signature, identity })
    }

    pub async fn append_pnr(&self, name: String, pnr_zone: PnrZone, store_type: StoreType, data_seed: DataSeed) -> Result<PnrZone, PointerError> {
        let name = updated_zone_name(&name)?;
        self.merge_into_pnr(name, pnr_zone.records, pnr_zone.is_signed, store_type, data_seed).await
    }

    pub async fn update_pnr_record(&self, name: String, record_key: String, record: PnrRecord, store_type: StoreType, data_seed: DataSeed) -> Result<PnrZone, PointerError> {
        let name = updated_name(&name)?;
        let record_key = name.record_key(&normalise_record_key(&record_key).map_err(UpdateError::InvalidData)?);
        self.merge_into_pnr(name.zone, [(record_key, record)].into(), None, store_type, data_seed).await
    }

    /// Adds the records to the zone, replacing the ones with the same names. The zone stays signed,
    /// or not, unless `is_signed` is set.
    async fn merge_into_pnr(&self, name: String, records: HashMap<String, PnrRecord>, is_signed: Option<bool>, store_type: StoreType, data_seed: DataSeed) -> Result<PnrZone, PointerError> {
        let records = normalise_records(records).map_err(UpdateError::InvalidData)?;
        validate_records(&records, Mutability::Mutable).map_err(UpdateError::InvalidData)?;
        let _zone_lock = self.lock_zone(&name).await;

        // the signature is checked by readers, so it isn't verified before replacing it
        let (_, existing) = self.read_named_zone(&name, data_seed.clone()).await?;
        let mut existing_pnr_zone = PnrZone::new(name.clone(), existing.records, None, None)
            .with_signed(is_signed.unwrap_or(existing.signature.is_some()));
        existing_pnr_zone.records.extend(records);

        self.write_update(name, existing_pnr_zone, store_type, data_seed).await
    }

    /// The pointers of the name, and its zone, without verifying its signature. Invalid records of
    /// an immutable zone are left out, and so are `ID` records of a zone that can change.
    async fn read_named_zone(&self, name: &str, data_seed: DataSeed) -> Result<(PnrChain, ZoneChunk), PointerError> {
        let chain = self.resolve_chain(name, data_seed).await?;
        let mut zone = self.read_zone(&chain.zone_address).await?;
        if chain.personal_address.is_none() {
            zone.records.retain(|key, record| {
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
            zone.records.retain(|key, record| {
                if record.record_type == PnrRecordType::ID {
                    warn!("Removing ID record '{}' in mutable PNR zone '{}': ID records are only allowed in immutable zones", key, name);
                    false
                } else {
                    true
                }
            });
        }
        Ok((chain, zone))
    }

    /// Verifies the signature of a zone found at `resolver_address`. It must be signed for that
    /// address, so that it can't be copied to another name, and by `expected_signer`, if given.
    async fn verify_zone(&self, signature: &ZoneSignature, resolver_address: &str, store_type: StoreType, check: SignerCheck<'_>) -> PnrSignature {
        let checked = self.identity_service
            .verify_signed_by_document(&signature.signer, store_type, |public_key| signature.is_signed_by(public_key)).await;
        let identity = checked.identity.as_ref();
        let mismatch = if !signature.resolver_address.eq_ignore_ascii_case(resolver_address) {
            Some(format!("the zone was signed for the name at [{}], not for this one at [{}]", signature.resolver_address, resolver_address))
        } else if let SignerCheck::Expected(expected_signer) = check && is_other_signer(expected_signer, &signature.signer, identity, Some(checked.verified)) {
            Some(format!("the zone was not signed by [{}]", expected_signer))
        } else {
            None
        };
        let (verified, invalid_reason) = match mismatch {
            Some(reason) => (Verified::False, checked.invalid_reason.or(Some(reason))),
            None => (checked.verified, checked.invalid_reason),
        };
        PnrSignature {
            document: signature.signer.clone(),
            identity: identity.and_then(|identity| identity.identity.clone()),
            head: identity.and_then(|identity| identity.head.clone()),
            verified: Some(verified),
            key_status: Some(checked.key_status),
            invalid_reason,
        }
    }

    /// The signer of a zone, if it is to be signed. Refused if the app key has no identity, or
    /// its identity document is not current, before anything is paid for.
    async fn signer(&self, is_signed: bool, store_type: &StoreType) -> Result<Option<Signer>, PointerError> {
        if !is_signed {
            return Ok(None);
        }
        let (secret_key, identity) = self.identity_service.get_app_signer(store_type.clone()).await?;
        Ok(Some(Signer { secret_key, identity }))
    }

    async fn read_zone(&self, zone_address: &str) -> Result<ZoneChunk, PointerError> {
        let chunk = self.chunk_caching_client.chunk_get_internal(&XorName::from_hex(zone_address)?).await
            .map_err(|e| match e {
                ChunkError::GetError(GetError::RecordNotFound(_)) => GetError::RecordNotFound(format!("PNR zone chunk [{}] not found: {}", zone_address, e)),
                e => GetError::NetworkOffline(format!("cannot get PNR zone chunk [{}]: {}", zone_address, e)),
            })?;
        Ok(ZoneChunk::parse(chunk.content.as_ref())
            .map_err(|e| GetError::Decode(format!("PNR zone chunk [{}] is invalid: {}", zone_address, e)))?)
    }

    /// Writes the zone chunk, signed by `signer` if given, and returns its address and the IDs of
    /// the commands queued to write it. `resolver_address` is the pointer the name is derived to.
    async fn put_zone(&self, pnr_zone: &PnrZone, resolver_address: &str, signer: Option<&Signer>, store_type: StoreType) -> Result<(String, Vec<String>), PointerError> {
        let signer = signer.map(|signer| (&signer.secret_key, signer.identity.document.as_str()));
        let zone_bytes = ZoneChunk::write(&pnr_zone.name, &pnr_zone.records, resolver_address, signer)
            .map_err(CreateError::Serialization)?;
        if zone_bytes.len() > MAX_CHUNK_SIZE {
            return Err(CreateError::TooLarge(format!(
                "PNR zone [{}] would be [{}] bytes as JSON, but a zone can be [{}] at most", pnr_zone.name, zone_bytes.len(), MAX_CHUNK_SIZE)).into());
        }
        let written = self.chunk_caching_client
            .chunk_put(&DataChunk::from_content(zone_bytes), store_type).await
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
                    return Ok(PnrChain { resolver_address, personal_address, is_final, counter: pointer.counter, zone_address: pointer.content });
                }
                other => return Err(GetError::Decode(format!("PNR pointer [{}] has unsupported target kind [{:?}]", at, other)).into()),
            }
        }
        Err(GetError::RecordNotFound(format!("PNR pointer chain for [{}] exceeds {} hops", name, MAX_POINTER_HOPS)).into())
    }
}

/// The name of a zone to register. Names beneath a zone belong to its owner, so they can't be registered.
fn new_zone_name(name: &str) -> Result<String, CreateError> {
    let name = PnrName::parse(name).map_err(|e| CreateError::InvalidData(e.to_string()))?;
    if !name.is_zone() {
        return Err(CreateError::InvalidData(format!(
            "PNR name [{0}.{1}] can't be registered, as it belongs to the zone [{1}]: add a record [{0}] to that zone instead", name.record, name.zone)));
    }
    Ok(name.zone)
}

/// The name of a zone whose records are to be changed all at once. Refused for a name beneath a zone, as
/// the other records of the zone could be lost.
fn updated_zone_name(name: &str) -> Result<String, UpdateError> {
    let name = updated_name(name)?;
    if !name.is_zone() {
        return Err(UpdateError::InvalidData(format!(
            "PNR name [{0}.{1}] is not a zone: update the record [{0}] of the zone [{1}] instead", name.record, name.zone)));
    }
    Ok(name.zone)
}

fn updated_name(name: &str) -> Result<PnrName, UpdateError> {
    PnrName::parse(name).map_err(|e| UpdateError::InvalidData(e.to_string()))
}

/// The name to read. There is nothing in a reserved zone, so it is not found.
fn read_name(name: &str) -> Result<PnrName, GetError> {
    PnrName::parse(name).map_err(|e| match e {
        PnrNameError::Malformed(..) => GetError::BadAddress(e.to_string()),
        PnrNameError::Reserved(_) => GetError::RecordNotFound(e.to_string()),
    })
}

/// The records with their keys as they are stored. Two that only differ by case are refused.
fn normalise_records(records: HashMap<String, PnrRecord>) -> Result<HashMap<String, PnrRecord>, String> {
    let mut normalised = HashMap::with_capacity(records.len());
    for (key, record) in records {
        let key = normalise_record_key(&key)?;
        if normalised.contains_key(&key) {
            return Err(format!("PNR record '{}' is given more than once: upper-case letters are made lowercase", key));
        }
        normalised.insert(key, record);
    }
    Ok(normalised)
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

/// The zone just written.
fn written(pnr_zone: PnrZone, resolver_address: Option<String>, personal_address: Option<String>, version: Option<u64>,
           signer: Option<Signer>, command_ids: Vec<String>) -> PnrZone {
    let mut written = PnrZone::new(pnr_zone.name, pnr_zone.records, resolver_address, personal_address)
        .with_signed(signer.is_some())
        .with_command_ids(command_ids);
    written.version = version;
    written.signature = signer.as_ref().map(Signer::signature);
    written
}

fn take_record(pnr_zone: &mut PnrZone, key: &str) -> Result<PnrRecord, GetError> {
    pnr_zone.records.remove(key)
        .ok_or_else(|| GetError::RecordNotFound(format!("PNR zone [{}] has no record [{}]", pnr_zone.name, key)))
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
    use crate::error::identity_error::IdentityError;
    use crate::service::identity_service::KeyStatus;
    use ant_core::data::{PointerTarget, PointerTargetKind, FINAL_COUNTER};
    use bytes::Bytes;
    use clap::Parser;

    #[test]
    fn test_normalise_records() {
        let records = |keys: &[&str]| keys.iter().map(|key| (key.to_string(), PnrRecord::a("addr".to_string(), 60))).collect();
        let normalised = normalise_records(records(&["", "WWW", "a.B"])).unwrap();
        let mut keys: Vec<_> = normalised.into_keys().collect();
        keys.sort();
        assert_eq!(keys, ["", "a.b", "www"]);
        assert!(normalise_records(records(&["www", "WWW"])).is_err());
        assert!(normalise_records(records(&["a..b"])).is_err());
    }

    #[test]
    fn test_refused_zone_keeps_its_status() {
        use actix_web::ResponseError;
        let status = |error: CreateError| PointerError::from(zone_error(error.into())).status_code().as_u16();
        assert_eq!(status(CreateError::QueueFull("full".to_string())), 503);
        assert_eq!(status(CreateError::TooLarge("large".to_string())), 413);
    }

    #[test]
    fn test_new_zone_name() {
        assert_eq!(new_zone_name("My-Site").unwrap(), "my-site");
        for refused in ["", " my-site ", "123", "personal", "-bad", "bad name", "squatter.mysite", "mysite.", "api", "com", "example.com"] {
            assert!(new_zone_name(refused).is_err(), "{}", refused);
        }
        assert!(new_zone_name("squatter.mysite").unwrap_err().to_string().contains("add a record [squatter]"));
    }

    #[tokio::test]
    async fn test_names_that_are_not_zones_are_refused_without_a_lookup() {
        let config = config("the seed of the creator");
        // the mocks panic on any lookup or write
        let service = PnrService::new(MockChunkCachingClient::default(),
            Data::new(PointerService::new(MockPointerCachingClient::default(), config.clone(), MockResolverService::default())),
            Data::new(IdentityService::without_lookups(config.clone())), no_filter(&config));
        let (store, seed) = (StoreType::Network, DataSeed::Resolver);
        for name in ["squatter.mysite", "api", "foo.anttp", "example.com", "uk", "localhost", "a..b", "mysite."] {
            let zone = || PnrZone::new(name.to_string(), HashMap::new(), None, None);
            for created in [
                service.create_mutable_pnr(zone(), store.clone(), seed.clone()).await,
                service.create_immutable_pnr(zone(), store.clone(), seed.clone()).await,
            ] {
                assert!(matches!(created, Err(PointerError::CreateError(CreateError::InvalidData(_)))), "{} {:?}", name, created);
            }
            for updated in [
                service.update_pnr(name.to_string(), zone(), store.clone(), seed.clone()).await,
                service.append_pnr(name.to_string(), zone(), store.clone(), seed.clone()).await,
            ] {
                assert!(matches!(updated, Err(PointerError::UpdateError(UpdateError::InvalidData(_)))), "{} {:?}", name, updated);
            }
        }
        for name in ["api", "foo.anttp", "example.com"] {
            let read = service.get_pnr(name.to_string(), seed.clone(), store.clone(), None, IdentityFilter::default()).await;
            assert!(matches!(read, Err(PointerError::GetError(GetError::RecordNotFound(_)))), "{} {:?}", name, read);
            let record = service.get_pnr_record(name.to_string(), "www".to_string(), seed.clone(), store.clone(), None, IdentityFilter::default()).await;
            assert!(matches!(record, Err(PointerError::GetError(GetError::RecordNotFound(_)))), "{}", name);
            let updated = service.update_pnr_record(name.to_string(), "www".to_string(), PnrRecord::txt("hi".to_string(), 60), store.clone(), seed.clone()).await;
            assert!(matches!(updated, Err(PointerError::UpdateError(UpdateError::InvalidData(_)))), "{} {:?}", name, updated);
        }
        let malformed = service.get_pnr("a..b".to_string(), seed, store, None, IdentityFilter::default()).await;
        assert!(matches!(malformed, Err(PointerError::GetError(GetError::BadAddress(_)))), "{:?}", malformed);
    }

    #[tokio::test]
    async fn test_names_beneath_a_zone_are_its_records() {
        let service = Store::default().service("the seed of the creator");
        let (store, seed) = (StoreType::Network, DataSeed::Resolver);
        let text = |text: &str| PnrRecord::txt(text.to_string(), 60);
        let mut zone = PnrZone::new("MyCat".to_string(), HashMap::from([("".to_string(), text("home")), ("Blog".to_string(), text("blog"))]), None, None);
        let created = service.create_mutable_pnr(zone.clone(), store.clone(), seed.clone()).await.unwrap();
        assert_eq!(created.name, "mycat");
        // the same name in another case is taken
        zone.name = "mycat".to_string();
        assert!(service.create_mutable_pnr(zone, store.clone(), seed.clone()).await.is_err());

        service.update_pnr_record("Blog.MyCat".to_string(), "".to_string(), text("new blog"), store.clone(), seed.clone()).await.unwrap();
        service.update_pnr_record("blog.mycat".to_string(), "Old".to_string(), text("old blog"), store.clone(), seed.clone()).await.unwrap();
        let read = get(&service, "mycat", None).await;
        assert_eq!(read.records.len(), 3);
        assert_eq!(read.records["blog"].text.as_deref(), Some("new blog"));
        assert_eq!(read.records["old.blog"].text.as_deref(), Some("old blog"));

        let read = get(&service, "blog.mycat", None).await;
        assert_eq!((read.name.as_str(), read.records.len(), read.records["blog"].text.as_deref()), ("mycat", 1, Some("new blog")));
        let record = service.get_pnr_record("blog.mycat".to_string(), "old".to_string(), seed.clone(), store.clone(), None, IdentityFilter::default()).await.unwrap();
        assert_eq!(record.record.text.as_deref(), Some("old blog"));
        let missing = service.get_pnr("missing.mycat".to_string(), seed, store, None, IdentityFilter::default()).await;
        assert!(matches!(missing, Err(PointerError::GetError(GetError::RecordNotFound(_)))), "{:?}", missing);
    }

    #[tokio::test]
    async fn test_update_stores_the_name_of_the_zone_not_of_the_body() {
        let store = Store::default();
        let service = store.service("the seed of the creator");
        service.create_mutable_pnr(signed_zone("mycat", None), StoreType::Network, DataSeed::Resolver).await.unwrap();
        let updated = service.update_pnr("mycat".to_string(), signed_zone("mydog", None), StoreType::Network, DataSeed::Resolver).await.unwrap();
        assert_eq!(updated.name, "mycat");
        let address = XorName::from_hex(zone_address_of(&service, "mycat").await).unwrap();
        let chunk = store.chunks.lock().unwrap()[&address].clone();
        assert_eq!(ZoneChunk::parse(&chunk).unwrap().name, "mycat");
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
        read_only_service_with(config, move |address| pointers.iter()
            .find(|pointer| pointer.address() == *address).cloned()
            .ok_or_else(|| GetError::RecordNotFound("none".to_string()).into()))
    }

    /// As [`read_only_service`], looking pointers up with `get`.
    fn read_only_service_with(config: &AntTpConfig, get: impl FnMut(&XorName) -> Result<ant_core::data::Pointer, PointerError> + Send + 'static) -> PnrService {
        let mut pointer_client = MockPointerCachingClient::default();
        pointer_client.expect_pointer_get().returning(get);
        let mut resolver_service = MockResolverService::default();
        resolver_service.expect_is_immutable_address().returning(|address| address.len() == 64);
        PnrService::new(MockChunkCachingClient::default(),
            Data::new(PointerService::new(pointer_client, config.clone(), resolver_service)),
            Data::new(IdentityService::without_lookups(config.clone())), no_filter(config))
    }

    fn no_filter(config: &AntTpConfig) -> Data<IdentityFilterService> {
        Data::new(IdentityFilterService::without_contacts(Data::new(IdentityService::without_lookups(config.clone()))))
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
    async fn test_zone_is_not_written_when_its_pointer_can_no_longer_be_looked_up() {
        let config = config("the seed of the creator");
        let personal = pointer(&config, DataSeed::Personal, PointerTargetKind::Chunk, XorName::from(TARGET), false);
        let public = pointer(&config, DataSeed::Resolver, PointerTargetKind::Pointer, personal.address(), true);
        // the pointers are found when the name is resolved, but the personal one isn't after that
        let mut found = vec![personal, public];
        let service = read_only_service_with(&config, move |address| found.iter()
            .position(|pointer| pointer.address() == *address).map(|index| found.remove(index))
            .ok_or_else(|| GetError::NetworkOffline("offline".to_string()).into()));
        // not signed, so the current zone isn't read
        let mut update = zone();
        update.is_signed = Some(false);
        let updated = service.update_pnr("mycat".to_string(), update, StoreType::Network, DataSeed::Resolver).await;
        assert!(matches!(updated, Err(PointerError::GetError(GetError::NetworkOffline(_)))));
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
    async fn test_id_records_lead_to_the_head_of_the_first_document_only() {
        let store = Store::default();
        let d0 = store.identity_service(APP_SEED).create_identity(next_seed(NEXT_SEED), StoreType::Network).await.unwrap().document;
        let d1 = store.identity_service(NEXT_SEED).rotate_identity(d0.clone(), next_seed(AFTER_SEED), StoreType::Network).await.unwrap().document;
        let not_a_document = DataChunk::from_content(Bytes::from_static(b"not a document"));
        store.chunks.lock().unwrap().insert(not_a_document.address, not_a_document.content.clone());
        let service = store.service("the seed of the creator");
        let zone = |name: &str, address: String| PnrZone::new(name.to_string(), HashMap::from([("id".to_string(), PnrRecord::id(address, 60))]), None, None);

        let (chunks, pointers) = (store.chunks.lock().unwrap().len(), store.pointers.lock().unwrap().len());
        for address in [d1.clone(), hex::encode(not_a_document.address), hex::encode(TARGET), "ab".to_string()] {
            let created = service.create_immutable_pnr(zone("mycat", address.clone()), StoreType::Network, DataSeed::Resolver).await;
            assert!(matches!(created, Err(PointerError::CreateError(CreateError::InvalidData(_)))), "{} {:?}", address, created);
        }
        // nothing was paid for
        assert_eq!((store.chunks.lock().unwrap().len(), store.pointers.lock().unwrap().len()), (chunks, pointers));

        service.create_immutable_pnr(zone("mycat", d0.clone()), StoreType::Network, DataSeed::Resolver).await.unwrap();
        let fetched = service.get_pnr_record("mycat".to_string(), "id".to_string(), DataSeed::Resolver, StoreType::Network, None, IdentityFilter::default()).await.unwrap();
        assert_eq!(fetched.record.address.as_ref(), Some(&d0));
        let identity = fetched.identity.unwrap();
        assert_eq!((identity.identity.as_ref(), identity.document.as_str(), identity.key_status), (Some(&d0), d1.as_str(), KeyStatus::Current));
    }

    #[tokio::test]
    async fn test_id_records_are_removed_from_zones_that_can_change() {
        let config = config("the seed of the creator");
        let records = HashMap::from([
            ("".to_string(), PnrRecord::a("a".repeat(64), 60)),
            ("id".to_string(), PnrRecord::id("b".repeat(64), 60)),
        ]);
        let chunk = DataChunk::from_content(ZoneChunk::write("mycat", &records, &"0".repeat(64), None).unwrap());
        let personal = pointer(&config, DataSeed::Personal, PointerTargetKind::Chunk, chunk.address, false);
        let mutable = vec![personal.clone(), pointer(&config, DataSeed::Resolver, PointerTargetKind::Pointer, personal.address(), true)];
        let immutable = vec![pointer(&config, DataSeed::Resolver, PointerTargetKind::Chunk, chunk.address, true)];
        // a resolver pointer to the zone chunk that is not final could still be redirected
        let not_final = vec![pointer(&config, DataSeed::Resolver, PointerTargetKind::Chunk, chunk.address, false)];
        for (pointers, is_immutable) in [(mutable, false), (immutable, true), (not_final, false)] {
            let mut service = read_only_service(&config, pointers);
            let zone_chunk = chunk.clone();
            service.chunk_caching_client.expect_chunk_get_internal().returning(move |_| Ok(zone_chunk.clone()));

            let zone = service.get_pnr("mycat".to_string(), DataSeed::Resolver, StoreType::Network, None, IdentityFilter::default()).await.unwrap();
            // an immutable zone keeps it, as it is stored
            assert_eq!(zone.records.contains_key("id"), is_immutable, "immutable: {}", is_immutable);
            assert!(zone.records.contains_key(""));
        }
    }

    #[tokio::test]
    async fn test_zone_can_fill_a_chunk_but_not_more() {
        let zone = |text: usize| PnrZone::new("mycat".to_string(), HashMap::from([("".to_string(), PnrRecord::txt("a".repeat(text), 60))]), None, None);
        let room = MAX_CHUNK_SIZE - ZoneChunk::write("mycat", &zone(0).records, &"0".repeat(64), None).unwrap().len();
        let mut service = read_only_service(&config("the seed of the creator"), vec![]);
        // the mocks panic on a write
        let refused = service.create_mutable_pnr(zone(room + 1), StoreType::Network, DataSeed::Resolver).await;
        assert!(matches!(refused, Err(PointerError::CreateError(CreateError::TooLarge(_)))), "{:?}", refused);

        service.chunk_caching_client.expect_chunk_put().once()
            .returning(|chunk, _| Ok(crate::client::Written::new(chunk.address, None)));
        service.put_zone(&zone(room), &"0".repeat(64), None, StoreType::Network).await.unwrap();
    }

    const APP_SEED: &str = "the app seed of the pnr signing tests";
    const NEXT_SEED: &str = "the next seed of the pnr signing tests";
    const AFTER_SEED: &str = "the seed after the next of the pnr signing tests";

    type Chunks = Arc<std::sync::Mutex<HashMap<XorName, Bytes>>>;
    type Pointers = Arc<std::sync::Mutex<HashMap<XorName, ant_core::data::Pointer>>>;

    /// Chunks and pointers, as the network would hold them, shared by the services of each app seed.
    #[derive(Clone, Default)]
    struct Store {
        chunks: Chunks,
        pointers: Pointers,
    }

    impl Store {
        fn chunk_client(&self) -> MockChunkCachingClient {
            let mut client = MockChunkCachingClient::default();
            let chunks = self.chunks.clone();
            client.expect_chunk_put().returning(move |chunk, _| {
                chunks.lock().unwrap().insert(chunk.address, chunk.content.clone());
                Ok(crate::client::Written::new(chunk.address, Some(1)))
            });
            let chunks = self.chunks.clone();
            client.expect_chunk_get_internal().returning(move |address| {
                chunks.lock().unwrap().get(address).map(|content| DataChunk::new(*address, content.clone()))
                    .ok_or_else(|| GetError::RecordNotFound("not found".to_string()).into())
            });
            let store = self.clone();
            client.expect_clone().returning(move || store.chunk_client());
            client
        }

        fn pointer_client(&self) -> MockPointerCachingClient {
            let mut client = MockPointerCachingClient::default();
            let get = |pointers: Pointers| move |address: &XorName| pointers.lock().unwrap().get(address).cloned()
                .ok_or_else(|| PointerError::from(GetError::RecordNotFound("not found".to_string())));
            client.expect_pointer_get().returning(get(self.pointers.clone()));
            client.expect_pointer_get_fresh().returning(get(self.pointers.clone()));
            let pointers = self.pointers.clone();
            client.expect_pointer_get_cached().returning(move |address| Ok(pointers.lock().unwrap().get(address).cloned()));
            let put = |pointers: Pointers, final_state: bool| move |secret_key: &MlDsaSecretKey, owner: &ant_core::data::MlDsaPublicKey, target: PointerTarget, _| {
                let mut pointers = pointers.lock().unwrap();
                let address = ant_core::data::pointer_address(owner);
                let record = match (final_state, pointers.get(&address)) {
                    (true, _) => ant_core::data::Pointer::sign(secret_key, owner, FINAL_COUNTER, target).unwrap(),
                    (false, Some(current)) => current.update(secret_key, target).unwrap(),
                    (false, None) => ant_core::data::Pointer::create(secret_key, owner, target).unwrap(),
                };
                pointers.insert(address, record.clone());
                Ok(crate::client::Written::new(record, Some(2)))
            };
            client.expect_pointer_create().returning(put(self.pointers.clone(), false));
            let update = |pointers: Pointers, final_state: bool| {
                let put = put(pointers.clone(), final_state);
                move |secret_key: &MlDsaSecretKey, owner: &ant_core::data::MlDsaPublicKey, target: PointerTarget, store_type| {
                    if !pointers.lock().unwrap().contains_key(&ant_core::data::pointer_address(owner)) {
                        return Err(GetError::RecordNotFound("not found".to_string()).into());
                    }
                    put(secret_key, owner, target, store_type)
                }
            };
            client.expect_pointer_update().returning(update(self.pointers.clone(), false));
            client.expect_pointer_update_final().returning(update(self.pointers.clone(), true));
            client.expect_pointer_finalize().returning(put(self.pointers.clone(), true));
            client
        }

        fn identity_service(&self, app_seed: &str) -> IdentityService {
            let config = config(app_seed);
            IdentityService::new(self.chunk_client(), Data::new(self.pointer_service(&config)), crate::service::crypto_service::CryptoService::new(config.clone()), config)
        }

        fn pointer_service(&self, config: &AntTpConfig) -> PointerService {
            let mut resolver_service = MockResolverService::default();
            resolver_service.expect_is_immutable_address().returning(|address| address.len() == 64);
            PointerService::new(self.pointer_client(), config.clone(), resolver_service)
        }

        fn service(&self, app_seed: &str) -> PnrService {
            let config = config(app_seed);
            let identity_service = Data::new(self.identity_service(app_seed));
            PnrService::new(self.chunk_client(), Data::new(self.pointer_service(&config)), identity_service.clone(), Data::new(IdentityFilterService::without_contacts(identity_service)))
        }

        fn is_empty(&self) -> bool {
            self.chunks.lock().unwrap().is_empty() && self.pointers.lock().unwrap().is_empty()
        }
    }

    fn next_seed(seed: &str) -> crate::service::identity_service::IdentityRequest {
        crate::service::identity_service::IdentityRequest { next_seed: Some(seed.to_string()), ..Default::default() }
    }

    fn signed_zone(name: &str, is_signed: Option<bool>) -> PnrZone {
        let mut zone = PnrZone::new(name.to_string(), HashMap::from([("".to_string(), PnrRecord::txt("hello".to_string(), 60))]), None, None);
        zone.is_signed = is_signed;
        zone
    }

    fn verified(zone: &PnrZone) -> Option<Verified> {
        zone.signature.as_ref().and_then(|signature| signature.verified)
    }

    async fn get(service: &PnrService, name: &str, signer: Option<&str>) -> PnrZone {
        service.get_pnr(name.to_string(), DataSeed::Resolver, StoreType::Network, signer.map(str::to_string), IdentityFilter::default()).await.unwrap()
    }

    #[tokio::test]
    async fn test_signed_zone_is_verified_and_stays_signed() {
        let store = Store::default();
        let identity = store.identity_service(APP_SEED).create_identity(next_seed(NEXT_SEED), StoreType::Network).await.unwrap();
        let service = store.service(APP_SEED);

        let created = service.create_mutable_pnr(signed_zone("mycat", Some(true)), StoreType::Network, DataSeed::Resolver).await.unwrap();
        assert_eq!(created.is_signed, Some(true));
        assert_eq!(created.version, Some(0));
        let signature = created.signature.unwrap();
        assert_eq!((signature.document.as_str(), signature.key_status, signature.verified), (identity.document.as_str(), Some(KeyStatus::Current), None));

        let read = get(&service, "mycat", None).await;
        assert_eq!((read.is_signed, read.version, read.signature), (Some(true), Some(0), Some(PnrSignature::unverified(identity.document.clone()))));
        let read = get(&service, "mycat", Some("declared")).await;
        assert_eq!((read.is_signed, read.version, verified(&read)), (Some(true), Some(0), Some(Verified::True)));
        assert_eq!(read.signature.as_ref().unwrap().identity, identity.identity);
        let record = service.get_pnr_record("mycat".to_string(), "".to_string(), DataSeed::Resolver, StoreType::Network, Some("declared".to_string()), IdentityFilter::default()).await.unwrap();
        assert_eq!((record.is_signed, record.version, record.signature), (true, Some(0), read.signature.clone()));

        // an update without is_signed keeps it signed, with a higher version
        let updated = service.update_pnr_record("mycat".to_string(), "www".to_string(), PnrRecord::txt("hi".to_string(), 60), StoreType::Network, DataSeed::Resolver).await.unwrap();
        assert_eq!((updated.is_signed, updated.version), (Some(true), Some(1)));
        let updated = service.update_pnr("mycat".to_string(), signed_zone("mycat", None), StoreType::Network, DataSeed::Resolver).await.unwrap();
        assert_eq!((updated.is_signed, updated.version), (Some(true), Some(2)));
        let read = get(&service, "mycat", Some("declared")).await;
        assert_eq!((read.version, verified(&read)), (Some(2), Some(Verified::True)));

        // the expected signer, by its key or by any document of the identity
        let app_public_key = hex::encode(config(APP_SEED).get_app_public_key().unwrap().to_bytes());
        let other_public_key = hex::encode(config(NEXT_SEED).get_app_public_key().unwrap().to_bytes());
        for (signer, expected) in [
            (identity.identity.clone().unwrap(), Verified::True),
            (identity.document.to_uppercase(), Verified::True),
            (app_public_key, Verified::True),
            (other_public_key, Verified::False),
            ("ab".repeat(32), Verified::False),
            ("not a key".to_string(), Verified::False),
        ] {
            let read = get(&service, "mycat", Some(&signer)).await;
            assert_eq!(verified(&read), Some(expected), "{}", signer);
            assert_eq!(read.signature.unwrap().invalid_reason.is_some(), expected == Verified::False, "{}", signer);
        }

        // until it is updated with is_signed false
        let unsigned = service.update_pnr("mycat".to_string(), signed_zone("mycat", Some(false)), StoreType::Network, DataSeed::Resolver).await.unwrap();
        assert_eq!((unsigned.is_signed, unsigned.signature), (Some(false), None));
        let read = get(&service, "mycat", Some(&identity.document)).await;
        assert_eq!((read.is_signed, read.version, read.signature), (Some(false), Some(3), None));
        let appended = service.append_pnr("mycat".to_string(), signed_zone("mycat", None), StoreType::Network, DataSeed::Resolver).await.unwrap();
        assert_eq!(appended.is_signed, Some(false));
    }

    #[tokio::test]
    async fn test_zone_is_not_signed_unless_asked() {
        let store = Store::default();
        store.identity_service(APP_SEED).create_identity(next_seed(NEXT_SEED), StoreType::Network).await.unwrap();
        let service = store.service(APP_SEED);
        for is_signed in [None, Some(false)] {
            let name = format!("mycat{}", is_signed.is_some());
            let created = service.create_immutable_pnr(signed_zone(&name, is_signed), StoreType::Network, DataSeed::Resolver).await.unwrap();
            assert_eq!((created.is_signed, created.signature), (Some(false), None));
            let read = get(&service, &name, None).await;
            assert_eq!((read.is_signed, read.version, read.signature), (Some(false), Some(FINAL_COUNTER), None));
        }
    }

    #[tokio::test]
    async fn test_signing_without_an_identity_is_refused_before_paying() {
        let store = Store::default();
        let service = store.service(APP_SEED);
        let created = service.create_mutable_pnr(signed_zone("mycat", Some(true)), StoreType::Network, DataSeed::Resolver).await;
        assert!(matches!(&created, Err(PointerError::IdentityError(e)) if matches!(**e, IdentityError::NoAppIdentity(_))), "{:?}", created);
        let created = service.create_immutable_pnr(signed_zone("mycat", Some(true)), StoreType::Network, DataSeed::Personal).await;
        assert!(matches!(created, Err(PointerError::IdentityError(_))), "{:?}", created);
        assert!(store.is_empty());

        // nor can an unsigned zone be signed by an update
        service.create_mutable_pnr(signed_zone("mycat", None), StoreType::Network, DataSeed::Resolver).await.unwrap();
        let before = store.chunks.lock().unwrap().len();
        let updated = service.update_pnr("mycat".to_string(), signed_zone("mycat", Some(true)), StoreType::Network, DataSeed::Resolver).await;
        assert!(matches!(updated, Err(PointerError::IdentityError(_))), "{:?}", updated);
        assert_eq!(store.chunks.lock().unwrap().len(), before);
    }

    #[tokio::test]
    async fn test_rotated_key_can_not_sign_but_its_zones_still_verify() {
        let store = Store::default();
        let identity = store.identity_service(APP_SEED).create_identity(next_seed(NEXT_SEED), StoreType::Network).await.unwrap();
        let old = store.service(APP_SEED);
        old.create_mutable_pnr(signed_zone("mycat", Some(true)), StoreType::Network, DataSeed::Resolver).await.unwrap();
        let rotated = store.identity_service(NEXT_SEED).rotate_identity(identity.document.clone(), next_seed(AFTER_SEED), StoreType::Network).await.unwrap();

        let read = get(&old, "mycat", Some(identity.identity.as_deref().unwrap())).await;
        let signature = read.signature.unwrap();
        assert_eq!((signature.verified, signature.key_status), (Some(Verified::True), Some(KeyStatus::Superseded)));
        assert_eq!(signature.head.as_deref(), Some(rotated.document.as_str()));
        // the new document of the same identity matches it too
        assert_eq!(verified(&get(&old, "mycat", Some(&rotated.document)).await), Some(Verified::True));

        let before = store.chunks.lock().unwrap().len();
        let refused = old.create_mutable_pnr(signed_zone("mydog", Some(true)), StoreType::Network, DataSeed::Resolver).await;
        assert!(matches!(&refused, Err(PointerError::IdentityError(e)) if matches!(**e, IdentityError::KeyMismatch(_))), "{:?}", refused);
        let refused = old.update_pnr_record("mycat".to_string(), "www".to_string(), PnrRecord::txt("hi".to_string(), 60), StoreType::Network, DataSeed::Resolver).await;
        assert!(matches!(refused, Err(PointerError::IdentityError(_))), "{:?}", refused);
        assert_eq!(store.chunks.lock().unwrap().len(), before);
    }

    #[tokio::test]
    async fn test_zone_copied_to_another_name_is_not_verified() {
        let store = Store::default();
        store.identity_service(APP_SEED).create_identity(next_seed(NEXT_SEED), StoreType::Network).await.unwrap();
        let service = store.service(APP_SEED);
        service.create_mutable_pnr(signed_zone("mycat", Some(true)), StoreType::Network, DataSeed::Resolver).await.unwrap();
        let zone_address = service.resolve_chain("mycat", DataSeed::Resolver).await.unwrap().zone_address;

        // someone else points a name of their own at the same chunk
        let copier = store.service("the seed of a copier");
        copier.pointer_service.create_pointer(
            Pointer::new(Some("mydog".to_string()), zone_address, None, None, None, Some("chunk".to_string())).with_final(true),
            StoreType::Network, DataSeed::Resolver).await.unwrap();
        let read = get(&copier, "mydog", Some("declared")).await;
        assert_eq!((read.is_signed, verified(&read)), (Some(true), Some(Verified::False)));
        assert!(read.signature.unwrap().invalid_reason.unwrap().contains("signed for the name"));
        // or the same name in another namespace
        let seed = DataSeed::Custom("my-recipes".to_string());
        copier.pointer_service.create_pointer(
            Pointer::new(Some("mycat".to_string()), zone_address_of(&service, "mycat").await, None, None, None, Some("chunk".to_string())).with_final(true),
            StoreType::Network, seed.clone()).await.unwrap();
        let copied = copier.get_pnr("mycat".to_string(), seed, StoreType::Network, Some("declared".to_string()), IdentityFilter::default()).await.unwrap();
        assert_eq!(verified(&copied), Some(Verified::False));
        assert_eq!(verified(&get(&copier, "mycat", Some("declared")).await), Some(Verified::True));
    }

    async fn zone_address_of(service: &PnrService, name: &str) -> String {
        service.resolve_chain(name, DataSeed::Resolver).await.unwrap().zone_address
    }

}
