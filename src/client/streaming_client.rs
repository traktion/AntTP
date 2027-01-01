use std::ops::Range;
use ant_core::data::XorName;
use bytes::{BufMut, Bytes, BytesMut};
use chunk_streamer::chunk_streamer::{ChunkGetter, ChunkStreamer};
use futures_util::StreamExt;
use hex::ToHex;
use log::{debug, error};
use mockall::mock;
use mockall_double::double;
#[double]
use crate::client::ChunkCachingClient;
use crate::client::limited_stream::LimitedStream;
use crate::config::anttp_config::AntTpConfig;
use crate::error::chunk_error::ChunkError;
use crate::error::{GetError, GetStreamError};

#[derive(Clone)]
pub struct StreamingClient {
    chunk_caching_client: ChunkCachingClient,
    ant_tp_config: AntTpConfig,
}

mock! {
    pub StreamingClient {
        pub fn new(chunk_caching_client: ChunkCachingClient, ant_tp_config: AntTpConfig) -> Self;
        pub async fn download_stream(
            &self,
            addr: &XorName,
            range_from: i64,
            range_to: i64,
        ) -> Result<Bytes, ChunkError>;
        pub fn get_derived_ranges(&self, range_from: i64, range_to: i64, length: Option<u64>) -> (u64, u64);
        pub async fn get_chunk_ranges(&self, addr: &XorName) -> Result<Vec<Range<u64>>, ChunkError>;
    }
    impl Clone for StreamingClient {
        fn clone(&self) -> Self;
    }
}

impl StreamingClient {
    pub fn new(chunk_caching_client: ChunkCachingClient, ant_tp_config: AntTpConfig) -> Self {
        Self { chunk_caching_client, ant_tp_config }
    }

    pub async fn download_stream(
        &self,
        addr: &XorName,
        range_from: i64,
        range_to: i64,
    ) -> Result<Bytes, ChunkError> {
        // todo: combine with FileService::download_data_bytes
        let addr_hex: String = addr.encode_hex();
        match self.chunk_caching_client.chunk_get(addr).await {
            Ok(maybe_data_map_chunk) => {
                match maybe_data_map_chunk {
                    Some(data_map_chunk) => {
                        let chunk_streamer = ChunkStreamer::new(addr.encode_hex(), data_map_chunk.content, self.chunk_caching_client.clone(), self.ant_tp_config.download_threads);

                        // only retrieve the size when it is needed
                        let length = if range_from < 0 || range_to <= 0 {
                            Some(chunk_streamer.get_stream_size().await?)
                        } else {
                            None
                        };

                        let (derived_range_from, derived_range_to) = self.get_derived_ranges(range_from, range_to, length);

                        let mut chunk_receiver = match chunk_streamer.open(derived_range_from, derived_range_to).await {
                            Ok(chunk_receiver) => LimitedStream::for_range(chunk_receiver, derived_range_from, derived_range_to),
                            Err(e) => return Err(e.into()),
                        };

                        debug!("streaming from addr [{}], range_from: [{}], range_to: [{}], derived_range_from: [{}], derived_range_to: [{}]",
                            addr_hex, range_from, range_to, derived_range_from, derived_range_to);
                        // a full read knows its length, so a short read can be caught however it happens
                        let expected_length = length.map(|length| {
                            if length == 0 || derived_range_to < derived_range_from { 0 } else { derived_range_to - derived_range_from + 1 }
                        });
                        let mut buf = BytesMut::with_capacity(usize::try_from(chunk_receiver.remaining()).expect("Failed to convert range from u64 to usize"));
                        while let Some(item) = chunk_receiver.next().await {
                            match item {
                                Ok(bytes) => buf.put(bytes),
                                Err(e) => {
                                    // fail rather than return the bytes read so far, so callers never use or upload truncated data
                                    error!("Error downloading stream from data address [{}] with range [{} - {}]: {}", addr_hex, derived_range_from, derived_range_to, e);
                                    return Err(e.into());
                                }
                            }
                        }
                        if let Some(expected_length) = expected_length {
                            if buf.len() as u64 != expected_length {
                                error!("Wrong length downloaded from data address [{}] with range [{} - {}]: expected [{}] bytes, got [{}]", addr_hex, derived_range_from, derived_range_to, expected_length, buf.len());
                                return Err(ChunkError::GetError(GetError::RecordNotFound(
                                    format!("wrong length downloaded from data address [{}]: expected [{}] bytes, got [{}]", addr_hex, expected_length, buf.len()))));
                            }
                        }
                        Ok(buf.freeze())
                    }
                    None => {
                        Err(ChunkError::GetStreamError(GetStreamError::BadReceiver(format!("failed to get data map chunk for data address: {}", addr_hex))))
                    }
                }
            }
            Err(e) => Err(ChunkError::GetStreamError(GetStreamError::BadReceiver(format!("failed to get_chunk for data address: {}", e))))
        }
    }

    /// Returns the byte range of each chunk of the data at `addr`, in order, covering `0..file_size`.
    /// Any read within a chunk fetches the whole chunk, so reading whole chunks avoids wasted fetches.
    pub async fn get_chunk_ranges(&self, addr: &XorName) -> Result<Vec<Range<u64>>, ChunkError> {
        let addr_hex: String = addr.encode_hex();
        match self.chunk_caching_client.chunk_get(addr).await {
            Ok(Some(data_map_chunk)) => {
                let chunk_streamer = ChunkStreamer::new(addr_hex.clone(), data_map_chunk.content, self.chunk_caching_client.clone(), self.ant_tp_config.download_threads);
                Ok(chunk_streamer.get_chunk_ranges().await?)
            },
            Ok(None) => Err(GetError::RecordNotFound(format!("failed to get data map chunk for data address: {}", addr_hex)).into()),
            Err(e) => Err(ChunkError::GetStreamError(GetStreamError::BadReceiver(format!("failed to get_chunk for data address: {}", e)))),
        }
    }

    /// Resolves signed `range_from` / `range_to` offsets into clamped inclusive byte positions.
    ///
    /// When `length` is `Some(len)`:
    /// - Negative `range_from` counts back from the last byte (`len - 1`), clamping to `0`.
    /// - `range_to <= 0` counts back from the last byte (`0` means the end of the data); if its
    ///   magnitude is at least `len`, it falls back to the last byte.
    /// - Non-negative offsets are clamped to the last byte (`len.saturating_sub(1)`).
    ///
    /// When `length` is `None`, the magnitudes of `range_from` and `range_to` are returned directly.
    pub fn get_derived_ranges(&self, range_from: i64, range_to: i64, length: Option<u64>) -> (u64, u64) {
        let Some(length) = length else {
            return (range_from.unsigned_abs(), range_to.unsigned_abs());
        };
        let last = length.saturating_sub(1);
        let derived_from = if range_from < 0 {
            last.saturating_sub(range_from.unsigned_abs())
        } else {
            (range_from as u64).min(last)
        };
        let derived_to = if range_to <= 0 {
            let offset = range_to.unsigned_abs();
            if offset < length { last - offset } else { last }
        } else {
            (range_to as u64).min(last)
        };
        (derived_from, derived_to)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use ant_core::data::{compute_address, DataChunk, DataMap};
    use chunk_streamer::chunk_encrypter::ChunkEncrypter;
    use clap::Parser;
    use crate::client::MockChunkCachingClient;

    const MB: usize = 1_000_000;

    /// Chunks by address, with the addresses the network doesn't have, the addresses that can't be
    /// fetched, and an address that fails only the first time it is fetched.
    #[derive(Clone, Default)]
    struct TestChunks {
        chunks: Arc<HashMap<XorName, Bytes>>,
        missing: Arc<HashSet<XorName>>,
        failing: Arc<HashSet<XorName>>,
        fail_once: Option<(XorName, Arc<AtomicBool>)>,
    }

    impl TestChunks {
        fn get(&self, address: &XorName) -> ant_core::data::error::Result<Option<DataChunk>> {
            if let Some((fail_address, failed)) = &self.fail_once {
                if fail_address == address && !failed.swap(true, Ordering::SeqCst) {
                    return Err(ant_core::data::error::Error::Network("failed once".to_string()));
                }
            }
            if self.failing.contains(address) {
                return Err(ant_core::data::error::Error::Network("connection reset".to_string()));
            }
            if self.missing.contains(address) {
                return Ok(None);
            }
            Ok(self.chunks.get(address).map(|content| DataChunk::new(*address, content.clone())))
        }
    }

    // a chunk getter that serves the test chunks, as do all of its clones
    fn mock_chunk_getter(test_chunks: TestChunks) -> MockChunkCachingClient {
        let mut mock = MockChunkCachingClient::default();
        let clone_chunks = test_chunks.clone();
        mock.expect_clone().returning(move || mock_chunk_getter(clone_chunks.clone()));
        mock.expect_chunk_get().returning(move |address| test_chunks.get(address));
        mock
    }

    // deterministic, non-repeating data, so chunks do not de-duplicate
    fn test_blob(size: usize) -> Bytes {
        Bytes::from((0..size).map(|i| ((i * 31 + i / 251) % 256) as u8).collect::<Vec<u8>>())
    }

    /// Encrypts `data`, returning the root data map address, the root data map and every chunk by address.
    async fn encrypt(data: Bytes) -> (XorName, DataMap, HashMap<XorName, Bytes>) {
        let (encrypted_chunks, data_map) = ChunkEncrypter::new().encrypt(true, data).await.unwrap();
        let data_map_content = Bytes::from(rmp_serde::to_vec(&data_map).unwrap());
        let data_map_address = compute_address(&data_map_content);
        let mut chunks: HashMap<XorName, Bytes> = encrypted_chunks.into_iter()
            .map(|chunk| (compute_address(&chunk.content), chunk.content))
            .collect();
        chunks.insert(data_map_address, data_map_content);
        (data_map_address, data_map, chunks)
    }

    fn streaming_client(test_chunks: TestChunks) -> StreamingClient {
        StreamingClient::new(mock_chunk_getter(test_chunks), AntTpConfig::parse_from(&["anttp"]))
    }

    fn test_chunks(chunks: HashMap<XorName, Bytes>, missing: &[XorName], failing: &[XorName]) -> TestChunks {
        TestChunks {
            chunks: Arc::new(chunks),
            missing: Arc::new(missing.iter().copied().collect()),
            failing: Arc::new(failing.iter().copied().collect()),
            fail_once: None,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_download_stream_returns_all_data() {
        let data = test_blob(3 * MB);
        let (address, _, chunks) = encrypt(data.clone()).await;
        let client = streaming_client(test_chunks(chunks, &[], &[]));

        let bytes = client.download_stream(&address, 0, 0).await.unwrap();

        assert_eq!(bytes, data);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_download_stream_returns_all_of_a_raw_chunk() {
        // with chunk-streamer < 0.8 a raw (non data map) chunk had a size of 0, so 1 byte was read
        let data = Bytes::from_static(b"raw chunk, not a data map");
        let address = compute_address(&data);
        let client = streaming_client(test_chunks(HashMap::from([(address, data.clone())]), &[], &[]));

        let bytes = client.download_stream(&address, 0, 0).await.unwrap();

        assert_eq!(bytes, data);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_download_stream_is_not_found_when_a_chunk_part_way_through_is_missing() {
        let (address, data_map, chunks) = encrypt(test_blob(3 * MB)).await;
        assert!(!data_map.is_child());
        let middle_chunk = data_map.infos()[1].dst_hash.0;
        let client = streaming_client(test_chunks(chunks, &[middle_chunk], &[]));

        let result = client.download_stream(&address, 0, 0).await;

        assert!(matches!(result, Err(ChunkError::GetError(GetError::RecordNotFound(_)))), "expected an error, got {:?}", result.map(|b| b.len()));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_download_stream_is_a_network_error_when_the_last_chunk_cannot_be_fetched() {
        let (address, data_map, chunks) = encrypt(test_blob(3 * MB)).await;
        let last_chunk = data_map.infos().last().unwrap().dst_hash.0;
        let client = streaming_client(test_chunks(chunks, &[], &[last_chunk]));

        let result = client.download_stream(&address, 0, 0).await;
        assert!(matches!(result, Err(ChunkError::GetError(GetError::NetworkOffline(_)))), "expected a network error, got {:?}", result.map(|b| b.len()));
        // a tail read needs the last chunk too
        let result = client.download_stream(&address, -100, 0).await;
        assert!(matches!(result, Err(ChunkError::GetError(GetError::NetworkOffline(_)))), "expected a network error, got {:?}", result.map(|b| b.len()));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_download_stream_fails_when_the_size_cannot_be_found() {
        // a shrunk data map, so its child data map chunks are fetched to find the size
        let (address, data_map, chunks) = encrypt(test_blob(13 * MB)).await;
        assert!(data_map.is_child());
        // finding the size fails, then opening the stream would succeed: with chunk-streamer < 0.8
        // the size read as 0, so only 1 byte was read without any stream error
        let child_chunk = data_map.infos()[0].dst_hash.0;
        let test_chunks = TestChunks {
            chunks: Arc::new(chunks),
            fail_once: Some((child_chunk, Arc::new(AtomicBool::new(false)))),
            ..TestChunks::default()
        };
        let client = streaming_client(test_chunks);

        let result = client.download_stream(&address, 0, 0).await;

        assert!(matches!(result, Err(ChunkError::GetError(GetError::NetworkOffline(_)))), "expected a network error, got {:?}", result.map(|b| b.len()));
    }

    #[test]
    fn test_get_derived_ranges_without_length() {
        let client = streaming_client(TestChunks::default());
        assert_eq!(client.get_derived_ranges(0, 10, None), (0, 10));
        assert_eq!(client.get_derived_ranges(5, 25, None), (5, 25));
        assert_eq!(client.get_derived_ranges(-5, -2, None), (5, 2));
        assert_eq!(client.get_derived_ranges(i64::MIN, i64::MIN, None), (i64::MIN.unsigned_abs(), i64::MIN.unsigned_abs()));
    }

    #[test]
    fn test_get_derived_ranges_empty_and_single_byte() {
        let client = streaming_client(TestChunks::default());
        for len in [0, 1] {
            assert_eq!(client.get_derived_ranges(0, 0, Some(len)), (0, 0));
            assert_eq!(client.get_derived_ranges(-1, 0, Some(len)), (0, 0));
            assert_eq!(client.get_derived_ranges(-1, -1, Some(len)), (0, 0));
            assert_eq!(client.get_derived_ranges(10, 100, Some(len)), (0, 0));
            assert_eq!(client.get_derived_ranges(i64::MIN, i64::MIN, Some(len)), (0, 0));
        }
    }

    #[test]
    fn test_get_derived_ranges_positive_and_clamped() {
        let client = streaming_client(TestChunks::default());
        assert_eq!(client.get_derived_ranges(0, 0, Some(100)), (0, 99));
        assert_eq!(client.get_derived_ranges(10, 50, Some(100)), (10, 50));
        assert_eq!(client.get_derived_ranges(10, 99, Some(100)), (10, 99));
        assert_eq!(client.get_derived_ranges(10, 150, Some(100)), (10, 99));
        assert_eq!(client.get_derived_ranges(150, 200, Some(100)), (99, 99));
    }

    #[test]
    fn test_get_derived_ranges_negative_offsets() {
        let client = streaming_client(TestChunks::default());
        assert_eq!(client.get_derived_ranges(-10, 0, Some(100)), (89, 99));
        assert_eq!(client.get_derived_ranges(-99, 0, Some(100)), (0, 99));
        assert_eq!(client.get_derived_ranges(-100, 0, Some(100)), (0, 99));
        assert_eq!(client.get_derived_ranges(-200, 0, Some(100)), (0, 99));
        assert_eq!(client.get_derived_ranges(0, -5, Some(100)), (0, 94));
        assert_eq!(client.get_derived_ranges(0, -99, Some(100)), (0, 0));
        assert_eq!(client.get_derived_ranges(0, -100, Some(100)), (0, 99));
        assert_eq!(client.get_derived_ranges(0, -200, Some(100)), (0, 99));
        assert_eq!(client.get_derived_ranges(i64::MIN, i64::MIN, Some(100)), (0, 99));
    }
}
