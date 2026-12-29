use std::future::Future;
use std::sync::Arc;
use ant_core::data::{MlDsaPublicKey, MlDsaSecretKey, Pointer, PointerTarget, XorName, FINAL_COUNTER};
use log::{debug, info, warn};
use mockall::mock;
use mockall_double::double;
use tokio::sync::Mutex;
use crate::client::cache_item::CacheItem;
#[double]
use crate::client::CachingClient;
use crate::client::Written;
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
    /// Held while a pointer is signed, queued and cached, so that writes to the same pointer are
    /// queued in the order they were signed. Pointers share a lock by address.
    write_locks: Arc<Vec<Mutex<()>>>,
}

const WRITE_LOCKS: usize = 64;

mock! {
    pub PointerCachingClient {
        pub fn new(caching_client: CachingClient) -> Self;
        pub async fn pointer_create(
            &self,
            secret_key: &MlDsaSecretKey,
            owner: &MlDsaPublicKey,
            target: PointerTarget,
            store_type: StoreType,
        ) -> Result<Written<Pointer>, PointerError>;
        pub async fn pointer_update(
            &self,
            secret_key: &MlDsaSecretKey,
            owner: &MlDsaPublicKey,
            target: PointerTarget,
            store_type: StoreType,
        ) -> Result<Written<Pointer>, PointerError>;
        pub async fn pointer_finalize(
            &self,
            secret_key: &MlDsaSecretKey,
            owner: &MlDsaPublicKey,
            target: PointerTarget,
            store_type: StoreType,
        ) -> Result<Written<Pointer>, PointerError>;
        pub async fn pointer_update_final(
            &self,
            secret_key: &MlDsaSecretKey,
            owner: &MlDsaPublicKey,
            target: PointerTarget,
            store_type: StoreType,
        ) -> Result<Written<Pointer>, PointerError>;
        pub async fn pointer_get(&self, address: &XorName) -> Result<Pointer, PointerError>;
        pub async fn pointer_get_fresh(&self, address: &XorName) -> Result<Pointer, PointerError>;
        pub async fn pointer_get_cached(&self, address: &XorName) -> Result<Option<Pointer>, PointerError>;
        pub async fn pointer_update_ttl(&self, address: &XorName, ttl_override: u64) -> Result<Pointer, PointerError>;
    }
    impl Clone for PointerCachingClient {
        fn clone(&self) -> Self;
    }
}

impl PointerCachingClient {
    pub fn new(caching_client: CachingClient) -> Self {
        Self { caching_client, write_locks: Arc::new((0..WRITE_LOCKS).map(|_| Mutex::new(())).collect()) }
    }

    /// Runs `write` while holding the write lock of the pointer at `address`. It is not stopped part
    /// way if the caller goes away (e.g. the client disconnects), as the pointer could then be
    /// queued but not cached, or overtaken by the next write.
    async fn write_in_order<F>(&self, address: XorName, write: impl FnOnce(Self) -> F) -> Result<Written<Pointer>, PointerError>
    where
        F: Future<Output = Result<Written<Pointer>, PointerError>> + Send + 'static,
    {
        let locks = self.write_locks.clone();
        let write = write(self.clone());
        tokio::spawn(async move {
            let _write_lock = locks[address[0] as usize % WRITE_LOCKS].lock().await;
            write.await
        }).await.unwrap_or_else(|e| Err(UpdateError::Command(e.to_string()).into()))
    }

    /// Signs a new pointer (counter 0) and caches it. For network store type, a command is
    /// queued to pay for and publish it; the network refuses creation if the pointer exists.
    pub async fn pointer_create(
        &self,
        secret_key: &MlDsaSecretKey,
        owner: &MlDsaPublicKey,
        target: PointerTarget,
        store_type: StoreType,
    ) -> Result<Written<Pointer>, PointerError> {
        let (secret_key, owner) = (secret_key.clone(), owner.clone());
        self.write_in_order(ant_core::data::pointer_address(&owner), move |client| async move {
            let pointer = Pointer::create(&secret_key, &owner, target)
                .map_err(|e| CreateError::InvalidData(format!("cannot sign pointer: {}", e)))?;

            let mut command_id = None;
            if store_type == StoreType::Network {
                let command = Box::new(
                    CreatePointerCommand::new(client.caching_client.get_client_harness().clone(), secret_key, &pointer, client.caching_client.get_queue_store().clone())
                );
                command_id = Some(client.caching_client.send_create_command(command).await?);
            }
            // only once the write is accepted, so a refused one is not served
            client.cache_pointer(&pointer, &store_type).await?;
            Ok(Written::new(pointer, command_id))
        }).await
    }

    /// Signs the next state of a pointer from the currently known record and caches it. If the
    /// pointer can't be found or looked up, that error is returned and nothing is written. For
    /// network store type, a command is queued which signs one past the counter the network serves,
    /// then pays for and publishes it.
    pub async fn pointer_update(
        &self,
        secret_key: &MlDsaSecretKey,
        owner: &MlDsaPublicKey,
        target: PointerTarget,
        store_type: StoreType,
    ) -> Result<Written<Pointer>, PointerError> {
        let (secret_key, owner) = (secret_key.clone(), owner.clone());
        self.write_in_order(ant_core::data::pointer_address(&owner), move |client| async move {
            let address = ant_core::data::pointer_address(&owner);
            let pointer = client.pointer_get_to_update(&address).await?.update(&secret_key, target)
                .map_err(|e| UpdateError::InvalidData(format!("cannot sign pointer update: {}", e)))?;

            let mut command_id = None;
            if store_type == StoreType::Network {
                let command = Box::new(
                    UpdatePointerCommand::new(client.caching_client.get_client_harness().clone(), secret_key, &pointer, client.caching_client.get_queue_store().clone())
                );
                command_id = Some(client.caching_client.send_update_command(command).await?);
            }
            // only once the write is accepted, so a refused one is not served
            client.cache_pointer(&pointer, &store_type).await?;
            Ok(Written::new(pointer, command_id))
        }).await
    }

    /// Signs the final state of a pointer (counter `FINAL_COUNTER`), after which it can never
    /// change, and caches it. A pointer target hands the address over to that pointer (a
    /// transfer); a chunk target freezes it. For network store type, a command is queued which
    /// checks the recipient and the close group before paying for and publishing it.
    ///
    /// The pointer is created if there is none. Use [`Self::pointer_update_final`] if there must be one.
    pub async fn pointer_finalize(
        &self,
        secret_key: &MlDsaSecretKey,
        owner: &MlDsaPublicKey,
        target: PointerTarget,
        store_type: StoreType,
    ) -> Result<Written<Pointer>, PointerError> {
        self.write_final(secret_key, owner, target, store_type, false).await
    }

    /// As [`Self::pointer_finalize`], but if the pointer can't be found or looked up, that error is
    /// returned and nothing is written.
    pub async fn pointer_update_final(
        &self,
        secret_key: &MlDsaSecretKey,
        owner: &MlDsaPublicKey,
        target: PointerTarget,
        store_type: StoreType,
    ) -> Result<Written<Pointer>, PointerError> {
        self.write_final(secret_key, owner, target, store_type, true).await
    }

    async fn write_final(
        &self,
        secret_key: &MlDsaSecretKey,
        owner: &MlDsaPublicKey,
        target: PointerTarget,
        store_type: StoreType,
        must_exist: bool,
    ) -> Result<Written<Pointer>, PointerError> {
        let (secret_key, owner) = (secret_key.clone(), owner.clone());
        self.write_in_order(ant_core::data::pointer_address(&owner), move |client| async move {
            let address = ant_core::data::pointer_address(&owner);
            let current = if must_exist {
                Some(client.pointer_get_to_update(&address).await?)
            } else {
                client.pointer_get(&address).await.ok()
            };
            if current.is_some_and(|current| current.is_terminal()) {
                return Err(UpdateError::InvalidData(format!(
                    "pointer [{}] is already final and can never change", hex::encode(address))).into());
            }
            let pointer = Pointer::sign(&secret_key, &owner, FINAL_COUNTER, target)
                .map_err(|e| UpdateError::InvalidData(format!("cannot sign final pointer: {}", e)))?;

            let mut command_id = None;
            if store_type == StoreType::Network {
                let command = Box::new(
                    FinalizePointerCommand::new(client.caching_client.get_client_harness().clone(), secret_key, &pointer, client.caching_client.get_queue_store().clone())
                );
                command_id = Some(client.caching_client.send_update_command(command).await?);
            }
            // only once the write is accepted, so a refused one is not served
            client.cache_pointer(&pointer, &store_type).await?;
            Ok(Written::new(pointer, command_id))
        }).await
    }

    async fn cache_pointer(&self, pointer: &Pointer, store_type: &StoreType) -> Result<(), CreateError> {
        let address_hex = hex::encode(pointer.address());
        let ttl = if *store_type != StoreType::Network { u64::MAX } else { Self::ttl_of(pointer, self.caching_client.get_ant_tp_config().cached_mutable_ttl) };
        let cache_item = CacheItem::new(Some(pointer.to_bytes()), ttl);
        let serialised_cache_item = rmp_serde::to_vec(&cache_item)
            .map_err(|e| CreateError::Serialization(format!("Failed to serialize pointer for [{}]: {}", address_hex, e)))?;
        info!("updating cache with pointer at address [{}] to target [{}], counter [{}] and TTL [{}]",
            address_hex, hex::encode(pointer.target().address), pointer.counter(), ttl);
        let key = Self::cache_key(&pointer.address());
        let cache = self.caching_client.get_hybrid_cache();
        if !cache.insert_accepted(vec![(key.clone(), serialised_cache_item.into())], store_type).await? {
            // or an older state, or a "not found", could be read from disk once this one leaves memory
            cache.storage().delete(&key);
        }
        Ok(())
    }

    pub async fn pointer_get(&self, address: &XorName) -> Result<Pointer, PointerError> {
        self.pointer_get_from_cache(address, false).await
    }

    /// As [`Self::pointer_get`], but an expired entry is refreshed from the network before it is
    /// returned, rather than served while it is refreshed in the background. For answers that must
    /// not be stale, e.g. whether a key has been rotated: an hour-old "not found" would say not.
    pub async fn pointer_get_fresh(&self, address: &XorName) -> Result<Pointer, PointerError> {
        self.pointer_get_from_cache(address, true).await
    }

    /// The pointer at `address`, which is about to be updated. "Not found" is cached for longer than
    /// a pointer is, so it is checked on the network, in case the pointer was created elsewhere since.
    async fn pointer_get_to_update(&self, address: &XorName) -> Result<Pointer, PointerError> {
        match self.pointer_get(address).await {
            Err(PointerError::GetError(GetError::RecordNotFound(_))) => {
                self.refresh_from_network(address).await?;
                self.pointer_get(address).await
            }
            result => result,
        }
    }

    /// Replaces the cache entry of the pointer with what the network holds, unless a newer state is known.
    async fn refresh_from_network(&self, address: &XorName) -> Result<(), PointerError> {
        GetPointerCommand::new(
            self.caching_client.get_client_harness().clone(),
            self.caching_client.get_hybrid_cache().clone(),
            address.clone(),
            self.caching_client.get_ant_tp_config().cached_mutable_ttl,
            self.caching_client.get_queue_store().clone()
        ).execute(&crate::client::command::CommandContext::detached()).await
            .map_err(|e| PointerError::GetError(GetError::NetworkOffline(format!("Failed to refresh pointer for [{}]: {}", hex::encode(address), e))))
    }

    async fn pointer_get_from_cache(&self, address: &XorName, fresh: bool) -> Result<Pointer, PointerError> {
        let address_hex = hex::encode(address);
        let mut cache_item = self.get_cache_item(address).await?;
        if cache_item.has_expired() && fresh {
            debug!("cached pointer [{}] expired - refreshing from network before it is used", address_hex);
            self.refresh_from_network(address).await?;
            cache_item = self.get_cache_item(address).await?;
        } else if cache_item.has_expired() {
            // serve the cached (positive or negative) entry and refresh it in the background
            debug!("cached pointer [{}] expired - refreshing from network", address_hex);
            let command = GetPointerCommand::new(
                self.caching_client.get_client_harness().clone(),
                self.caching_client.get_hybrid_cache().clone(),
                address.clone(),
                self.caching_client.get_ant_tp_config().cached_mutable_ttl,
                self.caching_client.get_queue_store().clone()
            );
            tokio::spawn(async move {
                // a cache refresh, run outside the command queue, so it is not listed
                let _ = command.execute(&crate::client::command::CommandContext::detached()).await;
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
                self.caching_client.get_hybrid_cache().insert_unverified(Self::cache_key(address), serialised_cache_item);
            },
            Err(e) => warn!("Failed to update TTL for pointer [{}] in hybrid cache: {}", hex::encode(address), e),
        }
        Ok(pointer)
    }

    /// A final pointer can never change, so it is cached for good.
    fn ttl_of(pointer: &Pointer, mutable_ttl: u64) -> u64 {
        if pointer.is_terminal() { u64::MAX } else { mutable_ttl }
    }

    fn cache_key(address: &XorName) -> String {
        format!("{}{}", POINTER_CACHE_KEY, hex::encode(address))
    }

    async fn get_cache_item(&self, address: &XorName) -> Result<CacheItem<Vec<u8>>, PointerError> {
        let local_address = address.clone();
        let local_ttl = self.caching_client.get_ant_tp_config().cached_mutable_ttl;
        // only connect to the network on a cache miss, so cached pointers can be served offline
        let client_harness = self.caching_client.get_client_harness().clone();
        let queue_store = self.caching_client.get_queue_store().clone();
        let cache_entry = self.caching_client.get_hybrid_cache().get_ref().get_or_fetch_once(&Self::cache_key(address), {
            || async move {
                if let Some(pointer) = queue_store.pointer(&local_address) {
                    // newer than what the network holds, or about to be refreshed from it
                    debug!("found queued pointer for address [{}] with counter [{}]", hex::encode(local_address), pointer.counter());
                    return Ok(rmp_serde::to_vec(&CacheItem::new(Some(pointer.to_bytes()), Self::ttl_of(&pointer, local_ttl)))?);
                }
                let client = client_harness.get_ref().lock().await.get_client().await?;
                let address_hex = hex::encode(local_address);
                let cache_item = match client.pointer_get(&local_address).await {
                    Ok(Some(pointer)) => {
                        debug!("found pointer for address [{}] with target [{}] and counter [{}]",
                            address_hex, hex::encode(pointer.target().address), pointer.counter());
                        CacheItem::new(Some(pointer.to_bytes()), Self::ttl_of(&pointer, local_ttl))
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
        }).await
            // a pointer that is not found is cached as such, so this failed to look it up
            .map_err(|e| PointerError::GetError(GetError::NetworkOffline(e.to_string())))?;
        Ok(rmp_serde::from_slice(cache_entry.value())?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;
    use actix_web::web::Data;
    use ant_core::data::{ml_dsa_65, EvmNetwork, PointerTargetKind};
    use clap::Parser;
    use foyer::{HybridCache, HybridCacheBuilder};
    use crate::client::hybrid_cache_ext::test_utils::disk_cache;
    use crate::client::client_harness::ClientHarness;
    use crate::client::MockCachingClient;
    use crate::client::write_queue::queue_store::QueueStore;
    use crate::config::anttp_config::AntTpConfig;
    use crate::config::target_network::{Devnet, TargetNetwork};

    type Targets = Arc<StdMutex<Vec<String>>>;

    /// A caching client that records the targets of queued pointers, or refuses them all. The
    /// first command takes longer to queue than the others.
    fn caching_client(cache: Data<HybridCache<String, Vec<u8>>>, queued: Targets, refuse: bool) -> MockCachingClient {
        caching_client_with(cache, queued, refuse, Arc::new(QueueStore::closed("unused")))
    }

    fn caching_client_with(cache: Data<HybridCache<String, Vec<u8>>>, queued: Targets, refuse: bool, store: Arc<QueueStore>) -> MockCachingClient {
        let config = AntTpConfig::parse_from(&["anttp"]);
        // a network without peers, so nothing can be looked up
        let network = TargetNetwork { evm_network: EvmNetwork::ArbitrumOne, devnet: Some(Devnet { bootstrap_peers: vec![], allow_loopback: true }) };
        let harness = Data::new(Mutex::new(ClientHarness::new(network, config.clone(), store.clone())));
        let mut client = MockCachingClient::default();
        client.expect_get_hybrid_cache().return_const(cache.clone());
        client.expect_get_queue_store().return_const(store.clone());
        client.expect_get_client_harness().return_const(harness);
        client.expect_get_ant_tp_config().return_const(config);
        let targets = queued.clone();
        client.expect_send_update_command().returning(move |command| {
            if refuse {
                return Err(UpdateError::TemporaryStorage("disk full".to_string()));
            }
            if targets.lock().unwrap().is_empty() {
                std::thread::sleep(Duration::from_millis(100));
            }
            targets.lock().unwrap().push(command.payload().target.unwrap());
            Ok(command.id())
        });
        client.expect_clone().returning(move || caching_client_with(cache.clone(), queued.clone(), refuse, store.clone()));
        client
    }

    #[tokio::test]
    async fn test_queued_pointer_is_read_when_it_is_not_cached() {
        use crate::client::command::Command;
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(QueueStore::open(directory.path(), 1024));
        let (owner, secret_key) = ml_dsa_65().generate_keypair_from_seed(&[1; 32]);
        let pointer = Pointer::create(&secret_key, &owner, PointerTarget::new(PointerTargetKind::Chunk, [2; 32])).unwrap();
        // as after a restart: the cache is empty
        let cache = Data::new(HybridCacheBuilder::new().memory(16).storage().build().await.unwrap());
        let caching_client = caching_client_with(cache, Targets::default(), false, store.clone());
        CreatePointerCommand::new(caching_client.get_client_harness().clone(), secret_key, &pointer, store).save().unwrap();

        let read = PointerCachingClient::new(caching_client).pointer_get(&pointer.address()).await.unwrap();
        assert_eq!(read.state_id(), pointer.state_id());
    }

    async fn pointer_client(refuse: bool) -> (PointerCachingClient, Targets) {
        let cache = Data::new(HybridCacheBuilder::new().memory(1024).storage().build().await.unwrap());
        let queued = Targets::default();
        (PointerCachingClient::new(caching_client(cache, queued.clone(), refuse)), queued)
    }

    fn target(byte: u8) -> PointerTarget {
        PointerTarget::new(PointerTargetKind::Chunk, [byte; 32])
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_writes_to_a_pointer_are_queued_in_the_order_they_are_signed() {
        let (owner, secret_key) = ml_dsa_65().generate_keypair_from_seed(&[1u8; 32]);
        let (client, queued) = pointer_client(false).await;
        client.pointer_create(&secret_key, &owner, target(0), StoreType::Disk).await.unwrap();

        let mut writes = vec![];
        for byte in 1..=8 {
            let (client, secret_key, owner) = (client.clone(), secret_key.clone(), owner.clone());
            writes.push(tokio::spawn(async move {
                client.pointer_update(&secret_key, &owner, target(byte), StoreType::Network).await.unwrap()
            }));
        }
        let mut pointers = vec![];
        for write in writes {
            pointers.push(write.await.unwrap());
        }

        // each network write returns the command that was queued for it
        assert!(pointers.iter().all(|written| written.command_ids.len() == 1));
        pointers.sort_by_key(|written| written.value.counter());
        let signed: Vec<(u64, String)> = pointers.iter().map(|written| (written.value.counter(), hex::encode(written.value.target().address))).collect();
        let expected: Vec<(u64, String)> = (1..=8).zip(queued.lock().unwrap().iter().cloned()).collect();
        assert_eq!(signed, expected, "each write must follow on from the one queued before it");
        let cached = client.pointer_get_cached(&ant_core::data::pointer_address(&owner)).await.unwrap().unwrap();
        assert_eq!(cached.counter(), 8);
    }

    /// Updates the pointer, to a final state or not, on the network.
    async fn update(client: &PointerCachingClient, is_final: bool) -> Result<Written<Pointer>, PointerError> {
        let (owner, secret_key) = ml_dsa_65().generate_keypair_from_seed(&[1u8; 32]);
        if is_final {
            client.pointer_update_final(&secret_key, &owner, target(1), StoreType::Network).await
        } else {
            client.pointer_update(&secret_key, &owner, target(1), StoreType::Network).await
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_update_of_a_pointer_that_cannot_be_looked_up_writes_nothing() {
        let (owner, _) = ml_dsa_65().generate_keypair_from_seed(&[1u8; 32]);
        let address = ant_core::data::pointer_address(&owner);
        for is_final in [false, true] {
            // a cached "not found" is checked on the network too, as the pointer may exist by now
            for cached_as_missing in [false, true] {
                let (client, queued) = pointer_client(false).await;
                if cached_as_missing {
                    let missing = rmp_serde::to_vec(&CacheItem::<Vec<u8>>::new(None, 60)).unwrap();
                    client.caching_client.get_hybrid_cache().insert_unverified(PointerCachingClient::cache_key(&address), missing);
                    assert!(matches!(client.pointer_get(&address).await, Err(PointerError::GetError(GetError::RecordNotFound(_)))));
                }
                let result = update(&client, is_final).await;
                assert!(matches!(result, Err(PointerError::GetError(GetError::NetworkOffline(_)))),
                    "final [{}], cached as missing [{}]: {:?}", is_final, cached_as_missing, result.err());
                assert!(queued.lock().unwrap().is_empty());
                assert!(client.pointer_get_cached(&address).await.unwrap().is_none());
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_final_pointer_is_created_without_one_to_update() {
        let (owner, secret_key) = ml_dsa_65().generate_keypair_from_seed(&[1u8; 32]);
        let (client, queued) = pointer_client(false).await;
        let created = client.pointer_finalize(&secret_key, &owner, target(1), StoreType::Network).await.unwrap();
        assert!(created.value.is_terminal());
        assert_eq!(queued.lock().unwrap().len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_pointer_that_is_only_queued_is_updated() {
        use crate::client::command::Command;
        let (owner, secret_key) = ml_dsa_65().generate_keypair_from_seed(&[1u8; 32]);
        for (is_final, counter) in [(false, 1), (true, FINAL_COUNTER)] {
            let directory = tempfile::tempdir().unwrap();
            let store = Arc::new(QueueStore::open(directory.path(), 1024));
            let cache = Data::new(HybridCacheBuilder::new().memory(16).storage().build().await.unwrap());
            let caching_client = caching_client_with(cache, Targets::default(), false, store.clone());
            let pointer = Pointer::create(&secret_key, &owner, target(0)).unwrap();
            CreatePointerCommand::new(caching_client.get_client_harness().clone(), secret_key.clone(), &pointer, store).save().unwrap();

            let updated = update(&PointerCachingClient::new(caching_client), is_final).await.unwrap();
            assert_eq!(updated.value.counter(), counter);
        }
    }

    #[test]
    fn test_final_pointers_are_cached_for_good() {
        let (owner, secret_key) = ml_dsa_65().generate_keypair_from_seed(&[1u8; 32]);
        let pointer = Pointer::create(&secret_key, &owner, target(0)).unwrap();
        let final_pointer = Pointer::sign(&secret_key, &owner, FINAL_COUNTER, target(0)).unwrap();
        assert_eq!(PointerCachingClient::ttl_of(&pointer, 5), 5);
        assert_eq!(PointerCachingClient::ttl_of(&final_pointer, 5), u64::MAX);
    }

    #[tokio::test]
    async fn test_refused_write_is_not_served() {
        let (owner, secret_key) = ml_dsa_65().generate_keypair_from_seed(&[1u8; 32]);
        let (client, _) = pointer_client(true).await;
        client.pointer_create(&secret_key, &owner, target(0), StoreType::Disk).await.unwrap();

        assert!(client.pointer_finalize(&secret_key, &owner, target(1), StoreType::Network).await.is_err());
        let cached = client.pointer_get_cached(&ant_core::data::pointer_address(&owner)).await.unwrap().unwrap();
        assert_eq!(cached.target().address, [0; 32]);
        assert!(!cached.is_terminal());
    }

    /// The pointer in the disk cache, if any.
    async fn on_disk(cache: &HybridCache<String, Vec<u8>>, address: &XorName) -> Option<Pointer> {
        let foyer::Load::Entry { value, .. } = cache.storage().load(&PointerCachingClient::cache_key(address)).await.unwrap() else { return None };
        rmp_serde::from_slice::<CacheItem<Vec<u8>>>(&value).unwrap().item.map(|bytes| Pointer::from_bytes(&bytes).unwrap())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_stored_pointer_replaces_the_older_one_on_disk() {
        let (owner, secret_key) = ml_dsa_65().generate_keypair_from_seed(&[1u8; 32]);
        let address = ant_core::data::pointer_address(&owner);
        for store_type in [StoreType::Disk, StoreType::Network] {
            let directory = tempfile::tempdir().unwrap();
            let cache = Data::new(disk_cache(directory.path(), 64, false).await);
            let client = PointerCachingClient::new(caching_client(cache.clone(), Targets::default(), false));
            let missing = rmp_serde::to_vec(&CacheItem::<Vec<u8>>::new(None, 60)).unwrap();
            cache.insert_reliably(vec![(PointerCachingClient::cache_key(&address), missing.into())]).await.unwrap();

            client.pointer_finalize(&secret_key, &owner, target(1), store_type).await.unwrap();
            assert!(on_disk(&cache, &address).await.unwrap().is_terminal());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_pointer_that_cannot_be_written_to_disk() {
        let (owner, secret_key) = ml_dsa_65().generate_keypair_from_seed(&[1u8; 32]);
        let directory = tempfile::tempdir().unwrap();
        let cache = Data::new(disk_cache(directory.path(), 64, true).await);
        let client = PointerCachingClient::new(caching_client(cache, Targets::default(), false));

        let created = client.pointer_create(&secret_key, &owner, target(0), StoreType::Disk).await;
        assert!(matches!(created, Err(PointerError::CreateError(CreateError::TemporaryStorage(_)))), "got {:?}", created);
        // it is queued, and still served from memory
        let queued = client.pointer_finalize(&secret_key, &owner, target(1), StoreType::Network).await.unwrap();
        assert_eq!(queued.command_ids.len(), 1);
        assert!(client.pointer_get_cached(&queued.value.address()).await.unwrap().unwrap().is_terminal());
    }
}
