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
use crate::error::{CreateError, GetError};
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

/// The network has no chunk at the address, as opposed to the chunk not being fetched, so
/// callers can tell a missing chunk (404) from a network failure (502).
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct ChunkNotFound(String);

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
        let cache = self.caching_client.get_hybrid_cache();
        let key = hex::encode(chunk.address);
        match store_type {
            StoreType::Memory => cache.insert_unverified(key, chunk.content.to_vec()),
            // the only copy
            StoreType::Disk => cache.insert_reliably(vec![(key, chunk.content.clone())]).await.map_err(CreateError::from)?,
            StoreType::Network => if let Err(e) = cache.insert_reliably(vec![(key.clone(), chunk.content.clone())]).await {
                // the write is already queued, so an error could make the client pay for it again
                warn!("chunk [{}] will be read from the network once it leaves memory, as it is not in the disk cache: {}", key, e);
            },
        }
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
                        Err(anyhow::Error::new(ChunkNotFound(format!("Chunk [{}] not found on the network", hex::encode(local_address)))))
                    }
                    Err(err) => {
                        error!("Failed to retrieve chunk for [{}] from network {:?}", hex::encode(local_address), err);
                        Err(anyhow::anyhow!(format!("Failed to retrieve chunk for [{}] from network {:?}", hex::encode(local_address), err)))
                    }
                }
            }
        }).await.map_err(Self::get_error)?;
        info!("retrieved chunk for [{}] from hybrid cache", hex::encode(address));
        Ok(DataChunk::new(address.clone(), Bytes::from(cache_entry.value().to_vec())))
    }

    /// A chunk the network doesn't have is not found. Any other failure to fetch it is a network error.
    fn get_error(error: foyer::Error) -> ChunkError {
        match error.downcast_ref::<ChunkNotFound>() {
            Some(not_found) => GetError::RecordNotFound(not_found.to_string()).into(),
            None => GetError::NetworkOffline(error.to_string()).into(),
        }
    }
}

#[async_trait]
impl ChunkGetter for ChunkCachingClient {
    async fn chunk_get(&self, address: &XorName) -> ant_core::data::error::Result<Option<DataChunk>> {
        // keep missing chunks apart from fetch failures, so ChunkStreamer can report which it was
        match self.chunk_get_internal(address).await {
            Ok(chunk) => Ok(Some(chunk)),
            Err(ChunkError::GetError(GetError::RecordNotFound(_))) => Ok(None),
            Err(e) => Err(ant_core::data::error::Error::Network(e.to_string())),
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
    use crate::client::hybrid_cache_ext::HybridCacheExt;
    use crate::client::hybrid_cache_ext::test_utils::disk_cache;

    async fn fetch_error(error: anyhow::Error) -> ChunkError {
        let hybrid_cache = HybridCacheBuilder::new().memory(1024).storage().build().await.unwrap();
        let result = hybrid_cache.get_or_fetch_once("key", || async move { Err(error) }).await;
        ChunkCachingClient::get_error(result.err().unwrap())
    }

    #[tokio::test]
    async fn test_chunk_the_network_does_not_have_is_not_found() {
        let error = fetch_error(anyhow::Error::new(ChunkNotFound("chunk missing".to_string()))).await;
        assert!(matches!(error, ChunkError::GetError(GetError::RecordNotFound(_))), "got {:?}", error);
    }

    #[tokio::test]
    async fn test_chunk_that_cannot_be_fetched_is_a_network_error() {
        let error = fetch_error(anyhow::anyhow!("connection reset")).await;
        assert!(matches!(error, ChunkError::GetError(GetError::NetworkOffline(_))), "got {:?}", error);
    }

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

    /// A client whose disk cache is in `directory`, and refuses every write if `is_broken`.
    async fn disk_client(directory: &std::path::Path, is_broken: bool) -> ChunkCachingClient {
        let store = Arc::new(QueueStore::closed("unused"));
        let harness = ClientHarness::new(evmlib::Network::ArbitrumOne, AntTpConfig::parse_from(&["anttp"]), store.clone());
        let mut caching_client = CachingClient::default();
        caching_client.expect_get_hybrid_cache().return_const(Data::new(disk_cache(directory, 64, is_broken).await));
        caching_client.expect_get_client_harness().return_const(Data::new(Mutex::new(harness)));
        caching_client.expect_get_queue_store().return_const(store);
        caching_client.expect_send_create_command().returning(|command| Ok(command.id()));
        ChunkCachingClient::new(caching_client)
    }

    #[tokio::test]
    async fn test_chunk_is_on_disk_once_it_is_stored() {
        let chunk = DataChunk::from_content(Bytes::from_static(b"stored"));
        for store_type in [StoreType::Disk, StoreType::Network] {
            let directory = tempfile::tempdir().unwrap();
            let client = disk_client(directory.path(), false).await;
            client.chunk_put(&chunk, store_type).await.unwrap();
            let on_disk = client.caching_client.get_hybrid_cache().storage().load(&hex::encode(chunk.address)).await.unwrap();
            assert!(matches!(on_disk, foyer::Load::Entry { value, .. } if value == chunk.content));
        }
    }

    #[tokio::test]
    async fn test_chunk_that_cannot_be_written_to_disk_only_fails_without_another_copy() {
        let directory = tempfile::tempdir().unwrap();
        let client = disk_client(directory.path(), true).await;
        let chunk = DataChunk::from_content(Bytes::from_static(b"refused"));
        let error = client.chunk_put(&chunk, StoreType::Disk).await.unwrap_err();
        assert!(matches!(error, ChunkError::CreateError(CreateError::TemporaryStorage(_))), "got {:?}", error);
        // it is queued for the network, so it is not lost
        assert_eq!(client.chunk_put(&chunk, StoreType::Network).await.unwrap().command_ids.len(), 1);
    }
}
