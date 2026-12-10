use std::path::PathBuf;
use ant_core::data::{compute_address, DataMap, XorName};
use bytes::Bytes;
use chunk_streamer::chunk_encrypter::ChunkEncrypter;
use hex::ToHex;
use log::info;
use mockall::mock;
use mockall_double::double;
#[double]
use crate::client::CachingClient;
use crate::client::command::public_data::create_public_data_command::CreatePublicDataCommand;
#[double]
use crate::client::StreamingClient;
use crate::error::{CreateError, GetError};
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
        ) -> Result<XorName, PublicDataError>;
        pub async fn data_get_public(&self, addr: &XorName) -> Result<Bytes, PublicDataError>;
        pub async fn file_content_upload_public(&self, path: PathBuf, store_type: StoreType) -> Result<XorName, PublicDataError>;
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
    ) -> Result<XorName, PublicDataError> {
        // todo: can we avoid double encrypting on upload?
        let data_address = self.cache_public_data(data.clone(), store_type.clone()).await?;
        if store_type == StoreType::Network {
            let command = Box::new(
                CreatePublicDataCommand::new(self.caching_client.get_client_harness().clone(), data)
            );
            self.caching_client.send_create_command(command).await?;
        }
        Ok(data_address)
    }

    async fn cache_public_data(&self, data: Bytes, store_type: StoreType) -> Result<XorName, PublicDataError> {
        // encryption is CPU-bound and does not yield (ChunkEncrypter::encrypt is async, but
        // encrypts synchronously), so it runs on the blocking pool: on the request's worker
        // thread it would stall every connection on that worker, and actix's cached clock with
        // it, so the connection is closed as idle as soon as the response is sent
        let runtime = tokio::runtime::Handle::current();
        let encrypt_data = data.clone();
        let encrypted = tokio::task::spawn_blocking(move || {
            runtime.block_on(ChunkEncrypter::new().encrypt(true, encrypt_data))
        }).await.map_err(|e| CreateError::Encryption(e.to_string()))?;
        match encrypted {
            Ok((chunks, data_map_chunk)) => {
                let data_map_xor_name = self.cache_public_data_map(&store_type, &data_map_chunk)?;

                // when the data map is shrunk (more than 3 chunks), its indexes refer to the child
                // data map chunks, not to positions in `chunks`. `chunks` holds every content chunk
                // and every child data map chunk, so cache each one under its own content address.
                for chunk in &chunks {
                    let chunk_address = hex::encode(compute_address(&chunk.content));
                    info!("updating cache ({:?}) with chunk at address [{}]", store_type, chunk_address);
                    self.cache_insert(&store_type, chunk_address, chunk.content.to_vec());
                }
                Ok(data_map_xor_name)
            },
            Err(e) => Err(CreateError::Encryption(e.to_string()).into())
        }
    }

    fn cache_insert(&self, store_type: &StoreType, key: String, value: Vec<u8>) {
        if *store_type == StoreType::Disk {
            self.caching_client.get_hybrid_cache().insert(key, value);
        } else {
            self.caching_client.get_hybrid_cache().memory().insert(key, value);
        }
    }

    fn cache_public_data_map(&self, store_type: &StoreType, data_map_chunk: &DataMap) -> Result<XorName, PublicDataError> {
        let data_map_serialized = rmp_serde::to_vec(&data_map_chunk)
            .map_err(|e| CreateError::Serialization(format!("Failed to serialize DataMap: {e}")))?;

        let data_map_serialized_bytes = Bytes::from(data_map_serialized.clone());
        let data_map_xor_name = compute_address(&data_map_serialized_bytes);
        let data_map_address = hex::encode(data_map_xor_name);

        info!("updating cache ({:?}) with data map chunk at address [{}]", store_type, data_map_address);
        self.cache_insert(store_type, data_map_address, data_map_serialized);
        Ok(data_map_xor_name)
    }

    pub async fn data_get_public(&self, addr: &XorName) -> Result<Bytes, PublicDataError> {
        let addr_hex: String = addr.encode_hex();
        match self.streaming_client.download_stream(addr, 0, 0).await {
            Ok(bytes) => {
                info!("retrieved public data for [{}] with size [{}]", addr_hex, bytes.len());
                Ok(bytes)
            },
            Err(e) => Err(GetError::RecordNotFound(
                format!("Failed to download stream at address [{}] with error [{}]", addr_hex, e.to_string())).into()),
        }
    }

    pub async fn file_content_upload_public(&self, path: PathBuf, store_type: StoreType) -> Result<XorName, PublicDataError> {
        match tokio::fs::read(path.clone()).await {
            Ok(vec_data) => {
                let data = Bytes::from(vec_data);
                let addr = self.data_put_public(data, store_type).await?;
                Ok(addr)
            },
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
    use foyer::{HybridCache, HybridCacheBuilder};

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

        let address = client.data_put_public(data.clone(), store_type).await.unwrap();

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
}
