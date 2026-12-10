use actix_web::web::Data;
use ant_core::data::XorName;
use async_trait::async_trait;
use foyer::HybridCache;
use indexmap::IndexMap;
use log::{debug, info};
use sha2::Digest;
use tokio::sync::Mutex;
use crate::client::cache_item::CacheItem;
use crate::client::client_harness::ClientHarness;
use crate::client::command::error::CommandError;
use crate::client::command::{Command, CommandLane};
use crate::client::POINTER_CACHE_KEY;

/// Refreshes the cached pointer record from the network. The record is cached in its
/// signed wire form (`Pointer::to_bytes`), as `Pointer` does not implement serde.
pub struct GetPointerCommand {
    id: u128,
    client_harness: Data<Mutex<ClientHarness>>,
    hybrid_cache: Data<HybridCache<String, Vec<u8>>>,
    pointer_address: XorName,
    ttl: u64,
}

impl GetPointerCommand {
    pub fn new(client_harness: Data<Mutex<ClientHarness>>, hybrid_cache: Data<HybridCache<String, Vec<u8>>>, pointer_address: XorName, ttl: u64) -> Self {
        let id = rand::random::<u128>();
        Self { id, client_harness, hybrid_cache, pointer_address, ttl }
    }
}

const STRUCT_NAME: &'static str = "GetPointerCommand";

#[async_trait]
impl Command for GetPointerCommand {
    async fn execute(&self) -> Result<(), CommandError> {
        let client = self.client_harness.get_ref().lock().await.get_client().await
            .map_err(CommandError::before_payment)?;
        let pointer_address_hex = hex::encode(self.pointer_address);
        debug!("refreshing hybrid cache with pointer for [{}] from network", pointer_address_hex);
        let new_cache_item = match client.pointer_get(&self.pointer_address).await? {
            Some(pointer) => {
                info!("refreshed hybrid cache with pointer for [{}] from network", pointer_address_hex);
                CacheItem::new(Some(pointer.to_bytes()), self.ttl)
            }
            None => {
                // store negative cache to avoid repeated lookups
                info!("refreshed hybrid cache with negative pointer for [{}] from network", pointer_address_hex);
                CacheItem::new(None, self.ttl * 10)
            }
        };
        self.hybrid_cache.insert(
            format!("{}{}", POINTER_CACHE_KEY, pointer_address_hex),
            rmp_serde::to_vec(&new_cache_item)?
        );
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

    fn properties(&self) -> IndexMap<String, String> {
        let mut properties = IndexMap::new();
        properties.insert("pointer_address".to_string(), hex::encode(self.pointer_address));
        properties
    }
}
