use std::path::PathBuf;
use ant_core::data::{DataChunk, XorName};
use bytes::Bytes;
use chunk_streamer::chunk_encrypter::ChunkEncrypter;
use hex::ToHex;
use log::info;
use mockall::mock;
use mockall_double::double;
#[double]
use crate::client::CachingClient;
use crate::client::hybrid_cache_ext::HybridCacheExt;
use crate::client::Written;
use crate::client::command::public_data::create_public_data_command::CreatePublicDataCommand;
#[double]
use crate::client::StreamingClient;
use crate::error::{CreateError, GetError};
use crate::error::chunk_error::ChunkError;
use crate::controller::StoreType;
use crate::error::public_data_error::PublicDataError;

#[derive(Clone)]
pub struct PublicDataCachingClient {
    caching_client: CachingClient,
    streaming_client: StreamingClient,
}

mock! {
    pub PublicDataCachingClient {
        pub fn new(caching_client: CachingClient, streaming_client: StreamingClient) -> Self;
        pub async fn data_put_public(
            &self,
            data: Bytes,
            store_type: StoreType,
        ) -> Result<Written<XorName>, PublicDataError>;
        pub async fn data_get_public(&self, addr: &XorName) -> Result<Bytes, PublicDataError>;
        pub async fn file_content_upload_public(&self, path: PathBuf, store_type: StoreType) -> Result<Written<XorName>, PublicDataError>;
    }
    impl Clone for PublicDataCachingClient {
        fn clone(&self) -> Self;
    }
}

impl PublicDataCachingClient {
    pub fn new(caching_client: CachingClient, streaming_client: StreamingClient) -> Self {
        Self { caching_client, streaming_client }
    }

    pub async fn data_put_public(
        &self,
        data: Bytes,
        store_type: StoreType,
    ) -> Result<Written<XorName>, PublicDataError> {
        let (data_address, chunks) = Self::encrypt_public_data(data).await?;
        let mut command_id = None;
        if store_type == StoreType::Network {
            let command = Box::new(
                CreatePublicDataCommand::new(self.caching_client.get_client_harness().clone(), data_address, chunks.clone(), self.caching_client.get_queue_store().clone())
            );
            command_id = Some(self.caching_client.send_create_command(command).await?);
        }
        // only once the write is accepted, so a refused one is not served
        self.cache_chunks(&store_type, chunks).await?;
        Ok(Written::new(data_address, command_id))
    }

    /// Encrypts `data` into every chunk needed to read it back, and the address to read it from.
    ///
    /// The first chunk is the root data map, which self-encryption returns apart from the others:
    /// the returned address is its address. The rest are the content chunks and, when the data map
    /// is shrunk (more than 3 chunks), the child data map chunks. The indexes of a shrunk data map
    /// refer to those child chunks, so chunks are only identified by their content address.
    async fn encrypt_public_data(data: Bytes) -> Result<(XorName, Vec<DataChunk>), PublicDataError> {
        // encrypts on the blocking pool (chunk-streamer >= 0.7.3), so large uploads do not stall
        // the HTTP worker thread
        let (encrypted_chunks, data_map) = ChunkEncrypter::new().encrypt(true, data).await
            .map_err(|e| CreateError::Encryption(e.to_string()))?;
        let data_map_content = Bytes::from(rmp_serde::to_vec(&data_map)
            .map_err(|e| CreateError::Serialization(format!("Failed to serialize DataMap: {e}")))?);

        let chunks: Vec<DataChunk> = std::iter::once(data_map_content)
            .chain(encrypted_chunks.into_iter().map(|chunk| chunk.content))
            .map(DataChunk::from_content)
            .collect();
        Ok((chunks[0].address, chunks))
    }

    async fn cache_chunks(&self, store_type: &StoreType, chunks: Vec<DataChunk>) -> Result<(), CreateError> {
        let cache = self.caching_client.get_hybrid_cache();
        let entries = chunks.into_iter().map(|chunk| (hex::encode(chunk.address), chunk.content))
            .inspect(|(address, _)| info!("updating cache ({:?}) with chunk at address [{}]", store_type, address));
        if *store_type == StoreType::Disk {
            cache.insert_reliably(entries.collect()).await?;
        } else {
            entries.for_each(|(address, content)| cache.insert_in_memory(address, content.to_vec()));
        }
        Ok(())
    }

    pub async fn data_get_public(&self, addr: &XorName) -> Result<Bytes, PublicDataError> {
        let addr_hex: String = addr.encode_hex();
        match self.streaming_client.download_stream(addr, 0, 0).await {
            Ok(bytes) => {
                info!("retrieved public data for [{}] with size [{}]", addr_hex, bytes.len());
                Ok(bytes)
            },
            // keep not found (404) apart from network errors (502)
            Err(ChunkError::GetError(e)) => Err(e.into()),
            Err(e) => Err(GetError::RecordNotFound(
                format!("Failed to download stream at address [{}] with error [{}]", addr_hex, e.to_string())).into()),
        }
    }

    pub async fn file_content_upload_public(&self, path: PathBuf, store_type: StoreType) -> Result<Written<XorName>, PublicDataError> {
        match tokio::fs::read(path.clone()).await {
            Ok(vec_data) => self.data_put_public(Bytes::from(vec_data), store_type).await,
            Err(e) => Err(CreateError::TemporaryStorage(e.to_string()).into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::MockCachingClient;
    use crate::client::MockStreamingClient;
    use actix_web::web::Data;
    use ant_core::data::{compute_address, DataMap, EvmNetwork};
    use clap::Parser;
    use tokio::sync::Mutex;
    use crate::client::client_harness::ClientHarness;
    use crate::client::write_queue::queue_store::QueueStore;
    use crate::config::anttp_config::AntTpConfig;
    use foyer::{HybridCache, HybridCacheBuilder};
    use crate::client::hybrid_cache_ext::test_utils::disk_cache;

    const MB: usize = 1_000_000;

    async fn test_client() -> (PublicDataCachingClient, Data<HybridCache<String, Vec<u8>>>) {
        let hybrid_cache = Data::new(HybridCacheBuilder::new().memory(1024).storage().build().await.unwrap());
        let mut caching_client = MockCachingClient::default();
        caching_client.expect_get_hybrid_cache().return_const(hybrid_cache.clone());
        (PublicDataCachingClient::new(caching_client, MockStreamingClient::default()), hybrid_cache)
    }

    // deterministic, non-repeating data, so chunks do not de-duplicate
    fn test_blob(size: usize) -> Bytes {
        Bytes::from((0..size).map(|i| ((i * 31 + i / 251) % 256) as u8).collect::<Vec<u8>>())
    }

    async fn cached(hybrid_cache: &HybridCache<String, Vec<u8>>, address: &XorName) -> Vec<u8> {
        let key = hex::encode(address);
        let entry = hybrid_cache.get(&key).await.unwrap()
            .unwrap_or_else(|| panic!("chunk [{}] not cached", key));
        let value = entry.value().clone();
        assert_eq!(compute_address(&Bytes::from(value.clone())), *address, "chunk [{}] cached with wrong content", key);
        value
    }

    async fn assert_all_chunks_cached(size: usize, store_type: StoreType) -> DataMap {
        let (client, hybrid_cache) = test_client().await;
        let data = test_blob(size);

        let is_network = store_type == StoreType::Network;
        let written = client.data_put_public(data.clone(), store_type).await.unwrap();
        // only network writes queue a command
        assert_eq!(written.command_ids.is_empty(), !is_network);
        let address = written.value;

        // root data map is cached under its own address
        let root_data_map: DataMap = rmp_serde::from_slice(&cached(&hybrid_cache, &address).await).unwrap();

        // every chunk the root data map references is cached under its content address
        for chunk_info in &root_data_map.chunk_identifiers {
            cached(&hybrid_cache, &chunk_info.dst_hash.0).await;
        }

        // every chunk self-encryption produces (content and child data map chunks) is cached
        let (chunks, data_map) = ChunkEncrypter::new().encrypt(true, data).await.unwrap();
        assert_eq!(data_map, root_data_map);
        for chunk in &chunks {
            let cached_content = cached(&hybrid_cache, &compute_address(&chunk.content)).await;
            assert_eq!(cached_content, chunk.content.to_vec());
        }
        root_data_map
    }

    async fn data_get_public_error(error: ChunkError) -> PublicDataError {
        let mut streaming_client = MockStreamingClient::default();
        let error = std::sync::Mutex::new(Some(error));
        streaming_client.expect_download_stream().returning(move |_, _, _| Err(error.lock().unwrap().take().unwrap()));
        let client = PublicDataCachingClient::new(MockCachingClient::default(), streaming_client);
        client.data_get_public(&XorName::default()).await.err().unwrap()
    }

    #[tokio::test]
    async fn test_data_get_public_keeps_not_found_and_network_errors_apart() {
        let not_found = data_get_public_error(GetError::RecordNotFound("chunk missing".to_string()).into()).await;
        assert!(matches!(not_found, PublicDataError::GetError(GetError::RecordNotFound(_))), "got {:?}", not_found);

        let network = data_get_public_error(GetError::NetworkOffline("connection reset".to_string()).into()).await;
        assert!(matches!(network, PublicDataError::GetError(GetError::NetworkOffline(_))), "got {:?}", network);
    }

    #[tokio::test]
    async fn test_data_put_public_caches_all_chunks_for_small_data() {
        let data_map = assert_all_chunks_cached(3 * MB, StoreType::Memory).await;
        assert!(!data_map.is_child());
    }

    #[tokio::test]
    async fn test_data_put_public_caches_all_chunks_for_shrunk_data_map_in_memory() {
        let data_map = assert_all_chunks_cached(13 * MB, StoreType::Memory).await;
        assert!(data_map.is_child());
    }

    #[tokio::test]
    async fn test_data_put_public_caches_all_chunks_for_shrunk_data_map_on_disk() {
        let data_map = assert_all_chunks_cached(13 * MB, StoreType::Disk).await;
        assert!(data_map.is_child());
    }

    #[tokio::test]
    async fn test_every_chunk_is_on_disk_once_it_is_stored() {
        // more than foyer queues for the disk at once
        let chunks: Vec<DataChunk> = (0..10).map(|i| DataChunk::from_content(Bytes::from(vec![i; 4 * MB]))).collect();
        for (disk_mb, fits) in [(128, true), (32, false)] {
            let directory = tempfile::tempdir().unwrap();
            let cache = Data::new(disk_cache(directory.path(), disk_mb, false).await);
            let mut caching_client = MockCachingClient::default();
            caching_client.expect_get_hybrid_cache().return_const(cache.clone());
            let client = PublicDataCachingClient::new(caching_client, MockStreamingClient::default());
            let result = client.cache_chunks(&StoreType::Disk, chunks.clone()).await;
            if !fits {
                assert!(matches!(result, Err(CreateError::TemporaryStorage(_))), "got {:?}", result);
                continue;
            }
            result.unwrap();
            for chunk in &chunks {
                let on_disk = cache.storage().load(&hex::encode(chunk.address)).await.unwrap();
                assert!(matches!(on_disk, foyer::Load::Entry { value, .. } if value == chunk.content));
            }
        }
    }

    #[tokio::test]
    async fn test_encrypt_public_data_includes_root_data_map() {
        for size in [3 * MB, 13 * MB] {
            let data = test_blob(size);
            let (address, chunks) = PublicDataCachingClient::encrypt_public_data(data.clone()).await.unwrap();
            let (encrypted_chunks, data_map) = ChunkEncrypter::new().encrypt(true, data).await.unwrap();

            let root = chunks.iter().find(|chunk| chunk.address == address).expect("root data map is not a chunk to store");
            assert_eq!(rmp_serde::from_slice::<DataMap>(&root.content).unwrap(), data_map);
            assert_eq!(chunks.len(), encrypted_chunks.len() + 1);
            assert!(chunks.iter().all(|chunk| chunk.address == compute_address(&chunk.content)));
        }
    }

    #[tokio::test]
    async fn test_data_put_public_queues_every_chunk_for_network() {
        let hybrid_cache = Data::new(HybridCacheBuilder::new().memory(1024).storage().build().await.unwrap());
        let config = AntTpConfig::try_parse_from(&["anttp"]).unwrap();
        let queue_store = std::sync::Arc::new(QueueStore::closed("unused"));
        let harness = Data::new(Mutex::new(ClientHarness::new(EvmNetwork::ArbitrumOne, config, queue_store.clone())));
        let sent = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let mut caching_client = MockCachingClient::default();
        caching_client.expect_get_hybrid_cache().return_const(hybrid_cache);
        caching_client.expect_get_client_harness().return_const(harness);
        caching_client.expect_get_queue_store().return_const(queue_store);
        let sent_commands = sent.clone();
        caching_client.expect_send_create_command().times(1).returning(move |command| {
            sent_commands.lock().unwrap().push(command.payload());
            Ok(9)
        });
        let client = PublicDataCachingClient::new(caching_client, MockStreamingClient::default());

        let written = client.data_put_public(test_blob(3 * MB), StoreType::Network).await.unwrap();
        assert_eq!(written.command_ids, vec![9]);
        let address = written.value;

        // 3 content chunks and the root data map, which the address refers to
        let sent = sent.lock().unwrap();
        assert_eq!(sent[0].address, Some(hex::encode(address)));
        assert_eq!(sent[0].chunks, Some(4));
        assert!(sent[0].size.is_some_and(|size| size > 0));
    }
}
