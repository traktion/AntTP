use ant_core::data::{DataChunk, XorName};
use async_trait::async_trait;
use bytes::Bytes;
use chunk_streamer::chunk_streamer::ChunkGetter;
use log::{debug, error, info, warn};
use mockall::mock;
use mockall_double::double;
#[double]
use crate::client::CachingClient;
use crate::client::Written;
use crate::client::hybrid_cache_ext::HybridCacheExt;
use crate::client::command::chunk::create_chunk_command::CreateChunkCommand;
use crate::error::chunk_error::ChunkError;
use crate::controller::StoreType;

#[derive(Clone)]
pub struct ChunkCachingClient {
    caching_client: CachingClient,
}

mock! {
    pub ChunkCachingClient {
        pub fn new(caching_client: CachingClient) -> Self;
        pub async fn chunk_put(
            &self,
            chunk: &DataChunk,
            store_type: StoreType
        ) -> Result<Written<XorName>, ChunkError>;
        pub async fn chunk_get_internal(&self, address: &XorName) -> Result<DataChunk, ChunkError>;
    }
    impl Clone for ChunkCachingClient {
        fn clone(&self) -> Self;
    }
    #[async_trait]
    impl ChunkGetter for ChunkCachingClient {
        async fn chunk_get(&self, address: &XorName) -> ant_core::data::error::Result<Option<DataChunk>>;
    }
}

impl ChunkCachingClient {
    pub fn new(caching_client: CachingClient) -> Self {
        Self { caching_client }
    }

    pub async fn chunk_put(
        &self,
        chunk: &DataChunk,
        store_type: StoreType
    ) -> Result<Written<XorName>, ChunkError> {
        let mut command_id = None;
        if store_type == StoreType::Network {
            let command = Box::new(
                CreateChunkCommand::new(self.caching_client.get_client_harness().clone(), chunk.clone(), self.caching_client.get_queue_store().clone())
            );
            command_id = Some(self.caching_client.send_create_command(command).await?);
        }
        // only once the write is accepted, so a refused one is not served
        debug!("creating chunk with address [{}] in cache", hex::encode(chunk.address));
        self.caching_client.get_hybrid_cache().insert(hex::encode(chunk.address), Vec::from(chunk.content.clone()));
        Ok(Written::new(chunk.address, command_id))
    }

    pub async fn chunk_get_internal(&self, address: &XorName) -> Result<DataChunk, ChunkError> {
        let local_address = address.clone();
        // only connect to the network on a cache miss, so cached data can be served offline
        let client_harness = self.caching_client.get_client_harness().clone();
        let queue_store = self.caching_client.get_queue_store().clone();
        let cache_entry = self.caching_client.get_hybrid_cache().get_ref().get_or_fetch_once(&hex::encode(local_address), {
            || async move {
                // a queued chunk may not be on the network yet
                match queue_store.run(move |store| store.chunk(&local_address)).await {
                    Ok(Some(chunk)) => {
                        info!("retrieved chunk for [{}] from the write queue", hex::encode(local_address));
                        return Ok(Vec::from(chunk.content));
                    }
                    Ok(None) => {}
                    Err(e) => warn!("cannot read queued chunk [{}]: {}", hex::encode(local_address), e),
                }
                let client = client_harness.get_ref().lock().await.get_client().await?;
                match client.chunk_get(&local_address).await {
                    Ok(Some(chunk)) => {
                        info!("retrieved chunk for [{}] from network - storing in hybrid cache", hex::encode(local_address));
                        Ok(Vec::from(chunk.content))
                    }
                    Ok(None) => {
                        error!("Failed to retrieve chunk for [{}] from network", hex::encode(local_address));
                        Err(anyhow::anyhow!(format!("Failed to retrieve chunk for [{}] from network", hex::encode(local_address))))
                    }
                    Err(err) => {
                        error!("Failed to retrieve chunk for [{}] from network {:?}", hex::encode(local_address), err);
                        Err(anyhow::anyhow!(format!("Failed to retrieve chunk for [{}] from network {:?}", hex::encode(local_address), err)))
                    }
                }
            }
        }).await?;
        info!("retrieved chunk for [{}] from hybrid cache", hex::encode(address));
        Ok(DataChunk::new(address.clone(), Bytes::from(cache_entry.value().to_vec())))
    }
}

#[async_trait]
impl ChunkGetter for ChunkCachingClient {
    async fn chunk_get(&self, address: &XorName) -> ant_core::data::error::Result<Option<DataChunk>> {
        match self.chunk_get_internal(address).await {
            Ok(chunk) => Ok(Some(chunk)),
            Err(_) => Err(ant_core::data::error::Error::InvalidData("error getting chunk".to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use actix_web::web::Data;
    use clap::Parser;
    use foyer::HybridCacheBuilder;
    use tokio::sync::Mutex;
    use crate::client::client_harness::ClientHarness;
    use crate::client::command::Command;
    use crate::client::write_queue::queue_store::QueueStore;
    use crate::config::anttp_config::AntTpConfig;

    #[tokio::test]
    async fn test_queued_chunk_is_read_from_disk_when_it_is_not_cached() {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(QueueStore::open(directory.path(), 1024));
        let config = AntTpConfig::parse_from(&["anttp"]);
        let harness = Data::new(Mutex::new(ClientHarness::new(evmlib::Network::ArbitrumOne, config, store.clone())));
        let chunk = DataChunk::from_content(Bytes::from_static(b"queued"));
        CreateChunkCommand::new(harness.clone(), chunk.clone(), store.clone()).save().unwrap();

        // as after a restart: the cache is empty
        let cache = Data::new(HybridCacheBuilder::new().memory(16).storage().build().await.unwrap());
        let mut caching_client = CachingClient::default();
        caching_client.expect_get_hybrid_cache().return_const(cache);
        caching_client.expect_get_client_harness().return_const(harness);
        caching_client.expect_get_queue_store().return_const(store);
        let read = ChunkCachingClient::new(caching_client).chunk_get_internal(&chunk.address).await.unwrap();
        assert_eq!(read.content, chunk.content);
    }
}
