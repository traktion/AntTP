use std::sync::Arc;
use actix_web::web::Data;
use ant_core::data::{Pointer, XorName};
use async_trait::async_trait;
use foyer::HybridCache;
use log::{debug, info};
use sha2::Digest;
use tokio::sync::Mutex;
use crate::client::cache_item::CacheItem;
use crate::client::client_harness::ClientHarness;
use crate::client::command::error::CommandError;
use crate::client::command::{Command, CommandContext, CommandLane};
use crate::client::command::command_details::CommandPayload;
use crate::client::hybrid_cache_ext::HybridCacheExt;
use crate::client::POINTER_CACHE_KEY;
use crate::client::write_queue::queue_store::QueueStore;

/// Refreshes the cached pointer record from the network. The record is cached in its
/// signed wire form (`Pointer::to_bytes`), as `Pointer` does not implement serde.
pub struct GetPointerCommand {
    id: u128,
    client_harness: Data<Mutex<ClientHarness>>,
    hybrid_cache: Data<HybridCache<String, Vec<u8>>>,
    pointer_address: XorName,
    ttl: u64,
    queue_store: Arc<QueueStore>,
}

impl GetPointerCommand {
    pub fn new(client_harness: Data<Mutex<ClientHarness>>, hybrid_cache: Data<HybridCache<String, Vec<u8>>>, pointer_address: XorName, ttl: u64, queue_store: Arc<QueueStore>) -> Self {
        let id = rand::random::<u128>();
        Self { id, client_harness, hybrid_cache, pointer_address, ttl, queue_store }
    }
}

/// Chooses what to cache after reading a pointer from the network.
///
/// A pointer only moves forward (its counter rises), so a cached record newer than what the
/// network serves is kept: e.g. a write still queued or replicating, which the network does not
/// hold yet. Replacing it would roll the pointer back, or forget it until the write lands.
fn refreshed_cache_item(address_hex: &str, cached: Option<Pointer>, network: Option<Pointer>, ttl: u64) -> CacheItem<Vec<u8>> {
    match (cached, network) {
        (Some(cached), Some(network)) if cached.counter() > network.counter() => {
            info!("kept cached pointer for [{}] at counter [{}], newer than the network's [{}]",
                address_hex, cached.counter(), network.counter());
            CacheItem::new(Some(cached.to_bytes()), ttl)
        }
        (_, Some(network)) => {
            info!("refreshed hybrid cache with pointer for [{}] from network", address_hex);
            CacheItem::new(Some(network.to_bytes()), ttl)
        }
        (Some(cached), None) => {
            info!("kept cached pointer for [{}] at counter [{}], not on the network yet", address_hex, cached.counter());
            CacheItem::new(Some(cached.to_bytes()), ttl)
        }
        (None, None) => {
            // store negative cache to avoid repeated lookups
            info!("refreshed hybrid cache with negative pointer for [{}] from network", address_hex);
            CacheItem::new(None, ttl * 10)
        }
    }
}

const STRUCT_NAME: &'static str = "GetPointerCommand";

#[async_trait]
impl Command for GetPointerCommand {
    async fn execute(&self, _: &CommandContext) -> Result<(), CommandError> {
        let client = self.client_harness.get_ref().lock().await.get_client().await
            .map_err(CommandError::before_payment)?;
        let pointer_address_hex = hex::encode(self.pointer_address);
        debug!("refreshing hybrid cache with pointer for [{}] from network", pointer_address_hex);
        let network_pointer = client.pointer_get(&self.pointer_address).await?;
        let cache_key = format!("{}{}", POINTER_CACHE_KEY, pointer_address_hex);
        let cached_pointer = match self.hybrid_cache.get(&cache_key).await {
            Ok(Some(entry)) => rmp_serde::from_slice::<CacheItem<Vec<u8>>>(entry.value()).ok()
                .and_then(|cache_item| cache_item.item)
                .and_then(|pointer_bytes| Pointer::from_bytes(&pointer_bytes).ok()),
            _ => None,
        };
        // the cache may have dropped the state of a queued write
        let known_pointer = cached_pointer.into_iter().chain(self.queue_store.pointer(&self.pointer_address)).max_by_key(Pointer::counter);
        let new_cache_item = refreshed_cache_item(&pointer_address_hex, known_pointer, network_pointer, self.ttl);
        self.hybrid_cache.insert_unverified(cache_key, rmp_serde::to_vec(&new_cache_item)?);
        Ok(())
    }

    fn action_hash(&self) -> Vec<u8> {
        let mut hasher = sha2::Sha256::new();
        hasher.update(STRUCT_NAME.to_string());
        hasher.update(hex::encode(self.pointer_address));
        hasher.finalize().to_ascii_lowercase()
    }

    fn id(&self) -> u128 {
        self.id
    }

    fn lane(&self) -> CommandLane {
        CommandLane::Keyed(self.pointer_address.to_vec())
    }

    fn name(&self) -> String {
        STRUCT_NAME.to_string()
    }

    fn payload(&self) -> CommandPayload {
        CommandPayload { address: Some(hex::encode(self.pointer_address)), ..Default::default() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ant_core::data::{MlDsaPublicKey, MlDsaSecretKey, PointerTarget, PointerTargetKind};
    use saorsa_pqc::ml_dsa_65;

    fn keys() -> (MlDsaPublicKey, MlDsaSecretKey) {
        ml_dsa_65().generate_keypair_from_seed(&[3u8; 32])
    }

    fn pointer_at(counter: u64) -> Pointer {
        let (owner, secret_key) = keys();
        let mut pointer = Pointer::create(&secret_key, &owner, PointerTarget::new(PointerTargetKind::Chunk, [counter as u8; 32])).unwrap();
        for update in 1..=counter {
            pointer = pointer.update(&secret_key, PointerTarget::new(PointerTargetKind::Chunk, [update as u8; 32])).unwrap();
        }
        pointer
    }

    fn cached_counter(cache_item: &CacheItem<Vec<u8>>) -> Option<u64> {
        cache_item.item.as_ref().map(|bytes| Pointer::from_bytes(bytes).unwrap().counter())
    }

    #[test]
    fn test_keeps_cached_pointer_not_on_network_yet() {
        let cache_item = refreshed_cache_item("a", Some(pointer_at(0)), None, 5);
        assert_eq!(cached_counter(&cache_item), Some(0));
        assert_eq!(cache_item.ttl, 5);
    }

    #[test]
    fn test_keeps_cached_pointer_newer_than_network() {
        let cache_item = refreshed_cache_item("a", Some(pointer_at(2)), Some(pointer_at(1)), 5);
        assert_eq!(cached_counter(&cache_item), Some(2));
    }

    #[test]
    fn test_takes_network_pointer_at_or_after_cached() {
        assert_eq!(cached_counter(&refreshed_cache_item("a", Some(pointer_at(1)), Some(pointer_at(2)), 5)), Some(2));
        assert_eq!(cached_counter(&refreshed_cache_item("a", Some(pointer_at(1)), Some(pointer_at(1)), 5)), Some(1));
        assert_eq!(cached_counter(&refreshed_cache_item("a", None, Some(pointer_at(0)), 5)), Some(0));
    }

    #[test]
    fn test_caches_not_found_when_nothing_cached() {
        let cache_item = refreshed_cache_item("a", None, None, 5);
        assert!(cache_item.item.is_none());
        assert_eq!(cache_item.ttl, 50);
    }
}
