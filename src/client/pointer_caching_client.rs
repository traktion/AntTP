use ant_core::data::{Pointer, XorName};
use log::{debug, info};
use mockall::mock;
use mockall_double::double;
use crate::client::cache_item::CacheItem;
#[double]
use crate::client::CachingClient;
use crate::client::POINTER_CACHE_KEY;
use crate::client::command::Command;
use crate::client::command::pointer::get_pointer_command::GetPointerCommand;
use crate::error::GetError;
use crate::error::pointer_error::PointerError;

// todo: #232 step B - re-add pointer_create/pointer_update against the ant-core pointer API

#[derive(Clone)]
pub struct PointerCachingClient {
    caching_client: CachingClient,
}

mock! {
    pub PointerCachingClient {
        pub fn new(caching_client: CachingClient) -> Self;
        pub async fn pointer_get(&self, address: &XorName) -> Result<Pointer, PointerError>;
    }
    impl Clone for PointerCachingClient {
        fn clone(&self) -> Self;
    }
}

impl PointerCachingClient {
    pub fn new(caching_client: CachingClient) -> Self {
        Self { caching_client }
    }

    pub async fn pointer_get(&self, address: &XorName) -> Result<Pointer, PointerError> {
        let address_hex = hex::encode(address);
        let mut cache_item = self.get_cache_item(address).await?;
        if cache_item.item.is_none() && cache_item.has_expired() {
            // expired negative cache entry - evict and look up again
            debug!("negative cache for pointer [{}] expired - retrying from network", address_hex);
            self.caching_client.get_hybrid_cache().remove(&Self::cache_key(address));
            cache_item = self.get_cache_item(address).await?;
        }
        let has_expired = cache_item.has_expired();
        match cache_item.item {
            Some(pointer_bytes) => {
                info!("retrieved pointer for [{}] from hybrid cache", address_hex);
                if has_expired {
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

    fn cache_key(address: &XorName) -> String {
        format!("{}{}", POINTER_CACHE_KEY, hex::encode(address))
    }

    async fn get_cache_item(&self, address: &XorName) -> Result<CacheItem<Vec<u8>>, PointerError> {
        let local_address = address.clone();
        let local_ttl = self.caching_client.get_ant_tp_config().cached_mutable_ttl;
        let cache_entry = self.caching_client.get_hybrid_cache().get_ref().get_or_fetch(&Self::cache_key(address), {
            let client = self.caching_client.get_client_harness().get_ref().lock().await.get_client().await?;
            || async move {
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
