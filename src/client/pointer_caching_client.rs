use ant_core::data::{MlDsaPublicKey, MlDsaSecretKey, Pointer, PointerTarget, XorName, FINAL_COUNTER};
use log::{debug, info, warn};
use mockall::mock;
use mockall_double::double;
use crate::client::cache_item::CacheItem;
#[double]
use crate::client::CachingClient;
use crate::client::hybrid_cache_ext::HybridCacheExt;
use crate::client::POINTER_CACHE_KEY;
use crate::client::command::Command;
use crate::client::command::pointer::create_pointer_command::CreatePointerCommand;
use crate::client::command::pointer::finalize_pointer_command::FinalizePointerCommand;
use crate::client::command::pointer::get_pointer_command::GetPointerCommand;
use crate::client::command::pointer::update_pointer_command::UpdatePointerCommand;
use crate::controller::StoreType;
use crate::error::{CreateError, GetError, UpdateError};
use crate::error::pointer_error::PointerError;

#[derive(Clone)]
pub struct PointerCachingClient {
    caching_client: CachingClient,
}

mock! {
    pub PointerCachingClient {
        pub fn new(caching_client: CachingClient) -> Self;
        pub async fn pointer_create(
            &self,
            secret_key: &MlDsaSecretKey,
            owner: &MlDsaPublicKey,
            target: PointerTarget,
            store_type: StoreType,
        ) -> Result<Pointer, PointerError>;
        pub async fn pointer_update(
            &self,
            secret_key: &MlDsaSecretKey,
            owner: &MlDsaPublicKey,
            target: PointerTarget,
            store_type: StoreType,
        ) -> Result<Pointer, PointerError>;
        pub async fn pointer_finalize(
            &self,
            secret_key: &MlDsaSecretKey,
            owner: &MlDsaPublicKey,
            target: PointerTarget,
            store_type: StoreType,
        ) -> Result<Pointer, PointerError>;
        pub async fn pointer_get(&self, address: &XorName) -> Result<Pointer, PointerError>;
        pub async fn pointer_get_cached(&self, address: &XorName) -> Result<Option<Pointer>, PointerError>;
        pub async fn pointer_update_ttl(&self, address: &XorName, ttl_override: u64) -> Result<Pointer, PointerError>;
    }
    impl Clone for PointerCachingClient {
        fn clone(&self) -> Self;
    }
}

impl PointerCachingClient {
    pub fn new(caching_client: CachingClient) -> Self {
        Self { caching_client }
    }

    /// Signs a new pointer (counter 0) and caches it. For network store type, a command is
    /// queued to pay for and publish it; the network refuses creation if the pointer exists.
    pub async fn pointer_create(
        &self,
        secret_key: &MlDsaSecretKey,
        owner: &MlDsaPublicKey,
        target: PointerTarget,
        store_type: StoreType,
    ) -> Result<Pointer, PointerError> {
        let pointer = Pointer::create(secret_key, owner, target)
            .map_err(|e| CreateError::InvalidData(format!("cannot sign pointer: {}", e)))?;
        self.cache_pointer(&pointer, &store_type);

        if store_type == StoreType::Network {
            let command = Box::new(
                CreatePointerCommand::new(self.caching_client.get_client_harness().clone(), secret_key.clone(), &pointer, self.caching_client.get_queue_store().clone())
            );
            self.caching_client.send_create_command(command).await?;
        }
        Ok(pointer)
    }

    /// Signs the next state of a pointer from the currently known record (or a new record if
    /// none is known) and caches it. For network store type, a command is queued which signs
    /// one past the counter the network serves, then pays for and publishes it.
    pub async fn pointer_update(
        &self,
        secret_key: &MlDsaSecretKey,
        owner: &MlDsaPublicKey,
        target: PointerTarget,
        store_type: StoreType,
    ) -> Result<Pointer, PointerError> {
        let address = ant_core::data::pointer_address(owner);
        let pointer = match self.pointer_get(&address).await {
            Ok(current) => current.update(secret_key, target)
                .map_err(|e| UpdateError::InvalidData(format!("cannot sign pointer update: {}", e)))?,
            Err(_) => Pointer::create(secret_key, owner, target)
                .map_err(|e| UpdateError::InvalidData(format!("cannot sign pointer: {}", e)))?,
        };
        self.cache_pointer(&pointer, &store_type);

        if store_type == StoreType::Network {
            let command = Box::new(
                UpdatePointerCommand::new(self.caching_client.get_client_harness().clone(), secret_key.clone(), &pointer, self.caching_client.get_queue_store().clone())
            );
            self.caching_client.send_update_command(command).await?;
        }
        Ok(pointer)
    }

    /// Signs the final state of a pointer (counter `FINAL_COUNTER`), after which it can never
    /// change, and caches it. A pointer target hands the address over to that pointer (a
    /// transfer); a chunk target freezes it. For network store type, a command is queued which
    /// checks the recipient and the close group before paying for and publishing it.
    pub async fn pointer_finalize(
        &self,
        secret_key: &MlDsaSecretKey,
        owner: &MlDsaPublicKey,
        target: PointerTarget,
        store_type: StoreType,
    ) -> Result<Pointer, PointerError> {
        let address = ant_core::data::pointer_address(owner);
        if let Ok(current) = self.pointer_get(&address).await && current.is_terminal() {
            return Err(UpdateError::InvalidData(format!(
                "pointer [{}] is already final and can never change", hex::encode(address))).into());
        }
        let pointer = Pointer::sign(secret_key, owner, FINAL_COUNTER, target)
            .map_err(|e| UpdateError::InvalidData(format!("cannot sign final pointer: {}", e)))?;
        self.cache_pointer(&pointer, &store_type);

        if store_type == StoreType::Network {
            let command = Box::new(
                FinalizePointerCommand::new(self.caching_client.get_client_harness().clone(), secret_key.clone(), &pointer, self.caching_client.get_queue_store().clone())
            );
            self.caching_client.send_update_command(command).await?;
        }
        Ok(pointer)
    }

    fn cache_pointer(&self, pointer: &Pointer, store_type: &StoreType) {
        let address_hex = hex::encode(pointer.address());
        let ttl = if *store_type != StoreType::Network { u64::MAX } else { self.caching_client.get_ant_tp_config().cached_mutable_ttl };
        let cache_item = CacheItem::new(Some(pointer.to_bytes()), ttl);
        match rmp_serde::to_vec(&cache_item) {
            Ok(serialised_cache_item) => {
                info!("updating cache with pointer at address [{}] to target [{}], counter [{}] and TTL [{}]",
                    address_hex, hex::encode(pointer.target().address), pointer.counter(), ttl);
                let key = Self::cache_key(&pointer.address());
                if *store_type == StoreType::Disk {
                    self.caching_client.get_hybrid_cache().insert(key, serialised_cache_item);
                } else {
                    self.caching_client.get_hybrid_cache().memory().insert(key, serialised_cache_item);
                }
            },
            Err(e) => warn!("Failed to serialize pointer for [{}]: {}", address_hex, e),
        }
    }

    pub async fn pointer_get(&self, address: &XorName) -> Result<Pointer, PointerError> {
        let address_hex = hex::encode(address);
        let cache_item = self.get_cache_item(address).await?;
        if cache_item.has_expired() {
            // serve the cached (positive or negative) entry and refresh it in the background
            debug!("cached pointer [{}] expired - refreshing from network", address_hex);
            let command = GetPointerCommand::new(
                self.caching_client.get_client_harness().clone(),
                self.caching_client.get_hybrid_cache().clone(),
                address.clone(),
                self.caching_client.get_ant_tp_config().cached_mutable_ttl
            );
            tokio::spawn(async move {
                let _ = command.execute().await;
            });
        }
        match cache_item.item {
            Some(pointer_bytes) => {
                info!("retrieved pointer for [{}] from hybrid cache", address_hex);
                Pointer::from_bytes(&pointer_bytes).map_err(|e| PointerError::GetError(
                    GetError::Decode(format!("Failed to decode pointer for [{}]: {}", address_hex, e))
                ))
            }
            None => {
                info!("negative cache for pointer for [{}] from hybrid cache", address_hex);
                Err(PointerError::GetError(GetError::RecordNotFound(format!("Failed to retrieve pointer for [{}] from network", address_hex))))
            }
        }
    }

    /// Gets the pointer at `address` from the cache only, without looking it up on the network.
    /// Returns `None` if the pointer is not cached or is cached as not found.
    pub async fn pointer_get_cached(&self, address: &XorName) -> Result<Option<Pointer>, PointerError> {
        let cache_entry = match self.caching_client.get_hybrid_cache().get_ref().get(&Self::cache_key(address)).await? {
            Some(cache_entry) => cache_entry,
            None => return Ok(None),
        };
        let cache_item: CacheItem<Vec<u8>> = rmp_serde::from_slice(cache_entry.value())?;
        match cache_item.item {
            Some(pointer_bytes) => Ok(Some(Pointer::from_bytes(&pointer_bytes).map_err(|e| PointerError::GetError(
                GetError::Decode(format!("Failed to decode pointer for [{}]: {}", hex::encode(address), e))
            ))?)),
            None => Ok(None),
        }
    }

    /// Re-caches the pointer at `address` with `ttl_override` (e.g. the TTL of a PNR record).
    pub async fn pointer_update_ttl(&self, address: &XorName, ttl_override: u64) -> Result<Pointer, PointerError> {
        let pointer = self.pointer_get(address).await?;
        let cache_item = CacheItem::new(Some(pointer.to_bytes()), ttl_override);
        match rmp_serde::to_vec(&cache_item) {
            Ok(serialised_cache_item) => {
                self.caching_client.get_hybrid_cache().insert(Self::cache_key(address), serialised_cache_item);
            },
            Err(e) => warn!("Failed to update TTL for pointer [{}] in hybrid cache: {}", hex::encode(address), e),
        }
        Ok(pointer)
    }

    fn cache_key(address: &XorName) -> String {
        format!("{}{}", POINTER_CACHE_KEY, hex::encode(address))
    }

    async fn get_cache_item(&self, address: &XorName) -> Result<CacheItem<Vec<u8>>, PointerError> {
        let local_address = address.clone();
        let local_ttl = self.caching_client.get_ant_tp_config().cached_mutable_ttl;
        // only connect to the network on a cache miss, so cached pointers can be served offline
        let client_harness = self.caching_client.get_client_harness().clone();
        let cache_entry = self.caching_client.get_hybrid_cache().get_ref().get_or_fetch_once(&Self::cache_key(address), {
            || async move {
                let client = client_harness.get_ref().lock().await.get_client().await?;
                let address_hex = hex::encode(local_address);
                let cache_item = match client.pointer_get(&local_address).await {
                    Ok(Some(pointer)) => {
                        debug!("found pointer for address [{}] with target [{}] and counter [{}]",
                            address_hex, hex::encode(pointer.target().address), pointer.counter());
                        CacheItem::new(Some(pointer.to_bytes()), local_ttl)
                    }
                    Ok(None) => {
                        // store negative cache to avoid repeated lookups
                        debug!("no pointer found for address [{}]", address_hex);
                        CacheItem::new(None, local_ttl * 10)
                    }
                    Err(e) => {
                        // transient failures (e.g. close group shortfall while a write settles) are not cached
                        debug!("failed to retrieve pointer for address [{}]: {}", address_hex, e);
                        return Err(anyhow::anyhow!(format!("Failed to retrieve pointer for [{}]: {}", address_hex, e)));
                    }
                };
                rmp_serde::to_vec(&cache_item)
                    .map_err(|e| anyhow::anyhow!(format!("Failed to serialize pointer for [{}]: {}", address_hex, e)))
            }
        }).await?;
        Ok(rmp_serde::from_slice(cache_entry.value())?)
    }
}
