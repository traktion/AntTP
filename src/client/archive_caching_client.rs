use std::mem::size_of;
use std::ops::Range;
use std::sync::Arc;
use ant_core::data::XorName;
use bytes::Bytes;
use foyer::{Cache, CacheBuilder, LfuConfig};
use log::{debug, error, info, warn};
use mockall::mock;
use mockall_double::double;
#[double]
use crate::client::CachingClient;
use crate::client::hybrid_cache_ext::HybridCacheExt;
#[double]
use crate::client::StreamingClient;
use crate::client::{ARCHIVE_CACHE_KEY, ARCHIVE_INDEX_CACHE_KEY};
use crate::error::archive_error::ArchiveError;
use crate::error::chunk_error::ChunkError;
use crate::error::GetError;
use crate::model::archive::Archive;
use crate::model::tar_index_scanner::{ScanResult, TarIndexScanner};

/// Memory-only cache of decoded archive indexes, keyed by archive address and bounded by size.
pub type ArchiveCache = Cache<XorName, Arc<Archive>>;

/// Decoded archive memory budget per `--immutable-memory-cache-size` slot (half of a 4 MiB chunk).
/// At the default of 32 slots this gives 64 MiB; at 0 slots caching is disabled.
pub const ARCHIVE_CACHE_BYTES_PER_SLOT: usize = 2 * 1024 * 1024;

/// Builds a memory-only foyer cache of decoded archives bounded by `capacity_bytes`.
///
/// `0` disables caching via a reject-all filter, as foyer otherwise keeps the newest entry even at
/// capacity 0. Uses a single shard so large archives can use the whole budget instead of a fraction
/// of it; hits only clone an `Arc`.
pub fn build_archive_cache(capacity_bytes: usize) -> ArchiveCache {
    let builder = CacheBuilder::new(capacity_bytes.max(1))
        .with_name("anttp-archive-cache")
        .with_shards(1)
        .with_eviction_config(LfuConfig::default())
        .with_weighter(|_: &XorName, archive: &Arc<Archive>| {
            size_of::<XorName>() + archive.memory_size()
        });
    if capacity_bytes == 0 {
        builder.with_filter(|_: &XorName, _: &Arc<Archive>| false).build()
    } else {
        builder.build()
    }
}

/// Reads at least this many bytes per fetch, adding earlier chunks when the last chunks are small
/// (self-encryption chunk sizes vary and the last chunk can be a few bytes).
const MIN_READ_BYTES: u64 = 64 * 1024;

/// Marker in the header of the first entry of a tar (both POSIX and GNU), and where it is.
const TAR_MAGIC: &[u8] = b"ustar";
const TAR_MAGIC_RANGE: Range<u64> = 257..262;

#[derive(Clone)]
pub struct ArchiveCachingClient {
    caching_client: CachingClient,
    streaming_client: StreamingClient,
    archive_cache: ArchiveCache,
}

mock! {
    pub ArchiveCachingClient {
        pub fn new(caching_client: CachingClient, streaming_client: StreamingClient, archive_cache: ArchiveCache) -> Self;
        pub async fn archive_get(&self, addr: XorName) -> Result<Arc<Archive>, ArchiveError>;
    }
    impl Clone for ArchiveCachingClient {
        fn clone(&self) -> Self;
    }
}

impl ArchiveCachingClient {
    pub fn new(caching_client: CachingClient, streaming_client: StreamingClient, archive_cache: ArchiveCache) -> Self {
        Self { caching_client, streaming_client, archive_cache }
    }

    /// Gets the archive at `addr`, parsed from its archive.tar.idx.
    ///
    /// Returns a shared `Arc<Archive>` from the memory cache when present, falling back to the
    /// serialised entry in the hybrid cache (and then the network) on a miss. Errors are not cached.
    ///
    /// Fails with `GetError::ArchiveIndexUnreadable` if it can't be read enough to know whether it has an
    /// index: its data map, or the end of what is, or may be, a tar. If there is no data at the address,
    /// it fails with `GetError::DataNotFound`. Any other error means that it is not an archive.
    pub async fn archive_get(&self, addr: XorName) -> Result<Arc<Archive>, ArchiveError> {
        if let Some(entry) = self.archive_cache.get(&addr) {
            return Ok(Arc::clone(entry.value()));
        }
        let local_self = self.clone();
        let entry = self.archive_cache.get_or_fetch(&addr, || async move {
            local_self.load_archive(addr).await
        }).await?;
        Ok(Arc::clone(entry.value()))
    }

    async fn load_archive(&self, addr: XorName) -> anyhow::Result<Arc<Archive>> {
        self.load_archive_inner(addr, true).await
    }

    async fn load_archive_inner(&self, addr: XorName, allow_retry: bool) -> anyhow::Result<Arc<Archive>> {
        let local_self = self.clone();
        let cache_key = format!("{}{}", ARCHIVE_CACHE_KEY, hex::encode(addr));
        let cache_entry = self.caching_client.get_hybrid_cache().get_ref().get_or_fetch_once(&cache_key, || async move {
            debug!("searching for archive at address [{}]", hex::encode(addr));
            match local_self.archive_index_get(&addr).await {
                Ok(bytes) => {
                    debug!("found archive at [{}]", hex::encode(addr));
                    rmp_serde::to_vec(&Archive::build_from_tar(&addr, bytes))
                        .map_err(|e| anyhow::anyhow!("Failed to serialize archive for [{}]: {}", hex::encode(addr), e))
                },
                Err(err @ (GetError::ArchiveIndexUnreadable(_) | GetError::DataNotFound(_))) => {
                    error!("Failed to retrieve archive at [{}]: {}", hex::encode(addr), err);
                    Err(anyhow::Error::new(err))
                },
                Err(err) => {
                    error!("Failed to retrieve archive at [{}] from hybrid cache: {:?}", hex::encode(addr), err);
                    Err(anyhow::anyhow!("Failed to retrieve archive at [{}] from hybrid cache: {:?}", hex::encode(addr), err))
                },
            }
        }).await.map_err(Self::unwrap_foyer_error)?;
        info!("retrieved archive for [{}] from hybrid cache", hex::encode(addr));
        match rmp_serde::from_slice::<Archive>(cache_entry.value()) {
            Ok(archive) => Ok(Arc::new(archive)),
            Err(err) if allow_retry => {
                warn!("Failed to deserialize archive for [{}] from hybrid cache: {:?}. Evicting and retrying...", hex::encode(addr), err);
                self.caching_client.get_hybrid_cache().get_ref().remove(&cache_key);
                Box::pin(self.load_archive_inner(addr, false)).await
            }
            Err(err) => {
                error!("Failed to deserialize archive for [{}] from hybrid cache after retry: {:?}", hex::encode(addr), err);
                self.caching_client.get_hybrid_cache().get_ref().remove(&cache_key);
                Err(anyhow::anyhow!("Failed to deserialize archive for [{}] from hybrid cache: {:?}", hex::encode(addr), err))
            }
        }
    }

    /// Preserves `ArchiveIndexUnreadable` and `DataNotFound` across the outer `archive_cache` fetch
    /// so `From<foyer::Error> for GetError` can downcast them.
    fn unwrap_foyer_error(err: foyer::Error) -> anyhow::Error {
        match err.downcast_ref::<GetError>() {
            Some(unread @ (GetError::ArchiveIndexUnreadable(_) | GetError::DataNotFound(_))) => {
                anyhow::Error::new(unread.clone())
            }
            _ => err.into(),
        }
    }

    /// Gets the raw archive.tar.idx content of the archive at `addr`.
    async fn archive_index_get(&self, addr: &XorName) -> Result<Bytes, GetError> {
        let local_streaming_client = self.streaming_client.clone();
        let local_address = *addr;
        let cache_entry = self.caching_client.get_hybrid_cache().get_ref().get_or_fetch_once(&format!("{}{}", ARCHIVE_INDEX_CACHE_KEY, hex::encode(local_address)), || async move {
            Self::find_tar_index(&local_streaming_client, &local_address).await
        }).await?;
        info!("retrieved archive index for [{}] from hybrid cache", hex::encode(addr));
        Ok(Bytes::from(cache_entry.value().to_vec()))
    }

    /// Finds the latest archive.tar.idx at the end of the tar and returns its data.
    ///
    /// Reads whole chunks backwards from the end of the data, so the index is usually found with
    /// a single chunk fetch. Earlier chunks are only fetched when the index spans them.
    ///
    /// If a read fails, the start of the data is read too, to tell a tar, which may have an index,
    /// from other data, which can't.
    async fn find_tar_index(streaming_client: &StreamingClient, addr: &XorName) -> anyhow::Result<Vec<u8>> {
        let addr_hex = hex::encode(addr);
        let chunk_ranges = streaming_client.get_chunk_ranges(addr).await
            .map_err(|e| match e {
                ChunkError::GetError(GetError::RecordNotFound(reason)) => GetError::DataNotFound(reason),
                e => GetError::ArchiveIndexUnreadable(e.to_string()),
            })?;
        let file_size = chunk_ranges.last().map_or(0, |range| range.end);
        let mut scanner = TarIndexScanner::new(file_size)
            .map_err(|reason| anyhow::anyhow!("No archive.tar.idx found for [{}]: {}", addr_hex, reason))?;

        let mut next_chunk = chunk_ranges.len();
        loop {
            match scanner.scan() {
                ScanResult::Found(index_range) => {
                    info!("retrieved archive index for [{}] at range [{:?}] from network - storing in hybrid cache", addr_hex, index_range);
                    return Ok(scanner.slice(index_range).to_vec());
                },
                ScanResult::NotArchive(reason) => {
                    debug!("no archive.tar.idx found for [{}]: {}", addr_hex, reason);
                    return Err(anyhow::anyhow!("No archive.tar.idx found for [{}]: {}", addr_hex, reason));
                },
                ScanResult::NeedMore => {
                    let read_range = Self::next_read_range(&chunk_ranges, &mut next_chunk, scanner.buf_start())
                        .ok_or_else(|| anyhow::anyhow!("No archive.tar.idx found for [{}]: no more data to read", addr_hex))?;
                    match Self::read_range(streaming_client, addr, &read_range).await {
                        Ok(bytes) => scanner.push_front(&bytes),
                        Err(err) if Self::may_be_tar(streaming_client, addr).await =>
                            return Err(anyhow::Error::new(GetError::ArchiveIndexUnreadable(err.to_string()))),
                        Err(err) => return Err(err),
                    }
                },
            }
        }
    }

    /// Whether the data starts with a tar header, or its start can't be read.
    async fn may_be_tar(streaming_client: &StreamingClient, addr: &XorName) -> bool {
        Self::read_range(streaming_client, addr, &TAR_MAGIC_RANGE).await.map_or(true, |bytes| bytes == TAR_MAGIC)
    }

    /// Returns the range of whole chunks to read next, ending at `buf_start`.
    fn next_read_range(chunk_ranges: &[Range<u64>], next_chunk: &mut usize, buf_start: u64) -> Option<Range<u64>> {
        let mut start = buf_start;
        while *next_chunk > 0 && (start == buf_start || buf_start - start < MIN_READ_BYTES) {
            *next_chunk -= 1;
            start = start.min(chunk_ranges[*next_chunk].start);
        }
        (start < buf_start).then_some(start..buf_start)
    }

    async fn read_range(streaming_client: &StreamingClient, addr: &XorName, range: &Range<u64>) -> anyhow::Result<Bytes> {
        let addr_hex = hex::encode(addr);
        let expected = (range.end - range.start) as usize;
        // download_stream treats range_to as inclusive, with 0 meaning the end of the data
        let range_to = if range.end > 1 { range.end as i64 - 1 } else { 0 };
        let bytes = streaming_client.download_stream(addr, range.start as i64, range_to).await
            .map_err(|e| anyhow::anyhow!("Failed to download range [{:?}] for [{}] from network {:?}", range, addr_hex, e))?;
        if bytes.len() != expected {
            return Err(anyhow::anyhow!("Wrong length read for range [{:?}] of [{}]: got [{}] bytes", range, addr_hex, bytes.len()));
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::sync::{Arc, Mutex};
    use std::sync::atomic::{AtomicBool, Ordering};
    use actix_web::web::Data;
    use foyer::HybridCacheBuilder;
    use futures_util::FutureExt;
    use saorsa_pqc::ml_dsa_65;
    use tar::{Builder, Header};
    use crate::model::archive::FileSigner;

    /// Builds an archive with `files` signed entries, as `ArchiveService::rebuild_with_index` does.
    /// Above 100 files, dummy signatures of the real ML-DSA-65 length are used, as signing in debug
    /// builds is slow and index parsing does not verify signatures.
    fn build_archive(files: usize) -> (Vec<u8>, String) {
        let mut tar = Vec::new();
        {
            let mut builder = Builder::new(&mut tar);
            for i in 0..files {
                let data = format!("content of file {}", i);
                let mut header = Header::new_gnu();
                header.set_size(data.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder.append_data(&mut header, format!("dir/file{}.txt", i), data.as_bytes()).unwrap();
            }
            builder.finish().unwrap();
        }
        let index = if files <= 100 {
            let (_, app_private_key) = ml_dsa_65().generate_keypair().unwrap();
            Archive::index(&mut Cursor::new(&tar), Some(&FileSigner { secret_key: app_private_key, document: Some("ef".repeat(32)) }), &[]).unwrap()
        } else {
            let mut archive = tar::Archive::new(Cursor::new(&tar));
            archive.entries().unwrap().map(|entry| {
                let entry = entry.unwrap();
                format!("{} {} {} {} {} {}\n", entry.path().unwrap().display(), entry.raw_file_position(), entry.size(), "ab".repeat(32), "cd".repeat(3309), "ef".repeat(32))
            }).collect()
        };
        tar.truncate(tar.len() - 1024); // drop end-of-archive blocks, then append the index
        {
            let mut builder = Builder::new(&mut tar);
            let mut header = Header::new_gnu();
            header.set_size(index.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, "archive.tar.idx", index.as_bytes()).unwrap();
            builder.finish().unwrap();
        }
        (tar, index)
    }

    /// Splits `len` bytes into chunks of `chunk_size`, with the remainder in the last chunk.
    fn chunk_ranges(len: u64, chunk_size: u64) -> Vec<Range<u64>> {
        (0..len.div_ceil(chunk_size)).map(|i| i * chunk_size..((i + 1) * chunk_size).min(len)).collect()
    }

    type Reads = Arc<Mutex<Vec<(i64, i64)>>>;

    /// Mocks a streaming client serving `data`, recording each range read.
    fn mock_streaming_client(data: Vec<u8>, ranges: Vec<Range<u64>>, overshoot: usize) -> (StreamingClient, Reads) {
        let reads = Arc::new(Mutex::new(Vec::new()));
        let local_reads = reads.clone();
        let data = Bytes::from(data);
        let mut streaming_client = StreamingClient::default();
        streaming_client.expect_get_chunk_ranges().returning(move |_| Ok(ranges.clone()));
        streaming_client.expect_download_stream().returning(move |_, from, to| {
            local_reads.lock().unwrap().push((from, to));
            let end = if to == 0 { data.len() } else { (to as usize + 1 + overshoot).min(data.len()) };
            Ok(data.slice(from as usize..end))
        });
        (streaming_client, reads)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_find_tar_index_reproduces_issue_245() {
        // 3 signed entries already exceed the old 20 KB window
        let (tar, index) = build_archive(3);
        assert!(index.len() > 20480 - 512 - 1024);
        let (streaming_client, _) = mock_streaming_client(tar.clone(), chunk_ranges(tar.len() as u64, 4_190_208), 0);
        let found = ArchiveCachingClient::find_tar_index(&streaming_client, &XorName::default()).await.unwrap();
        assert_eq!(found, index.as_bytes());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_find_tar_index_large_indexes() {
        for files in [10, 100, 1000] {
            let (tar, index) = build_archive(files);
            let (streaming_client, reads) = mock_streaming_client(tar.clone(), chunk_ranges(tar.len() as u64, 4_190_208), 0);
            let found = ArchiveCachingClient::find_tar_index(&streaming_client, &XorName::default()).await.unwrap();
            assert_eq!(found, index.as_bytes(), "files: {}", files);

            let archive = Archive::build_from_tar(&XorName::default(), Bytes::from(found));
            assert_eq!(archive.vec().len(), files);
            let last = archive.vec().last().unwrap();
            assert_eq!(last.path, format!("dir/file{}.txt", files - 1));
            assert_eq!(&tar[last.offset as usize..(last.offset + last.size) as usize], format!("content of file {}", files - 1).as_bytes());
            // index fits in the last chunk(s): one read; 1000 files (~6.7 MB) needs one more
            assert_eq!(reads.lock().unwrap().len(), if files == 1000 { 2 } else { 1 }, "files: {}", files);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_find_tar_index_reads_whole_chunks() {
        let (tar, index) = build_archive(100);
        let len = tar.len() as u64;
        // last chunk is tiny, so it is read together with the chunk before it
        let ranges = vec![0..len - 200_005, len - 200_005..len - 5, len - 5..len];
        let (streaming_client, reads) = mock_streaming_client(tar, ranges, 0);
        let found = ArchiveCachingClient::find_tar_index(&streaming_client, &XorName::default()).await.unwrap();
        assert_eq!(found, index.as_bytes());
        let reads = reads.lock().unwrap();
        assert_eq!(reads[0], ((len - 200_005) as i64, (len - 1) as i64));
        assert_eq!(reads[1], (0, (len - 200_006) as i64));
        assert_eq!(reads.len(), 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_find_tar_index_wrong_length_read_errors() {
        // a stream returning bytes past the range end would misplace the index, so it is an error
        let (tar, _) = build_archive(100);
        let ranges = chunk_ranges(tar.len() as u64, 100_000);
        let (streaming_client, _) = mock_streaming_client(tar, ranges, 50_000);
        assert!(ArchiveCachingClient::find_tar_index(&streaming_client, &XorName::default()).await.is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_find_tar_index_not_tar_skips_download() {
        let ranges = vec![0..1000, 1000..2000, 2000..3001];
        let mut streaming_client = StreamingClient::default();
        streaming_client.expect_get_chunk_ranges().returning(move |_| Ok(ranges.clone()));
        streaming_client.expect_download_stream().never();
        assert!(ArchiveCachingClient::find_tar_index(&streaming_client, &XorName::default()).await.is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_find_tar_index_tar_without_index() {
        let mut tar = Vec::new();
        {
            let mut builder = Builder::new(&mut tar);
            let data = vec![7u8; 10_000];
            let mut header = Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_cksum();
            builder.append_data(&mut header, "video.bin", &data[..]).unwrap();
            builder.finish().unwrap();
        }
        let (streaming_client, reads) = mock_streaming_client(tar.clone(), chunk_ranges(tar.len() as u64, 4_190_208), 0);
        assert!(ArchiveCachingClient::find_tar_index(&streaming_client, &XorName::default()).await.is_err());
        assert_eq!(reads.lock().unwrap().len(), 1);
    }

    /// Mocks a streaming client serving `data` as chunks of 4,096 bytes, where any read of a byte at or
    /// after `missing_from` fails, unless `is_restored`.
    fn mock_missing_chunks(data: Vec<u8>, missing_from: usize, is_restored: Arc<AtomicBool>) -> StreamingClient {
        let data = Bytes::from(data);
        let ranges = chunk_ranges(data.len() as u64, 4096);
        let mut streaming_client = StreamingClient::default();
        streaming_client.expect_get_chunk_ranges().returning(move |_| Ok(ranges.clone()));
        streaming_client.expect_download_stream().returning(move |_, from, to| {
            let end = if to == 0 { data.len() } else { to as usize + 1 };
            if end > missing_from && !is_restored.load(Ordering::Relaxed) {
                Err(GetError::RecordNotFound("chunk not found: 572e".to_string()).into())
            } else {
                Ok(data.slice(from as usize..end))
            }
        });
        streaming_client
    }

    fn mock_caching_client(hybrid_cache: Data<foyer::HybridCache<String, Vec<u8>>>) -> CachingClient {
        let mut caching_client = CachingClient::default();
        let hybrid_cache_for_clone = hybrid_cache.clone();
        caching_client.expect_get_hybrid_cache().return_const(hybrid_cache);
        caching_client.expect_clone().returning(move || mock_caching_client(hybrid_cache_for_clone.clone()));
        caching_client
    }

    async fn create_test_client_with_cache(
        streaming_client: StreamingClient,
        hybrid_cache: Data<foyer::HybridCache<String, Vec<u8>>>,
        archive_cache: ArchiveCache,
    ) -> ArchiveCachingClient {
        let caching_client = mock_caching_client(hybrid_cache);
        let streaming_client = Arc::new(streaming_client);
        let mut shared_client = StreamingClient::default();
        shared_client.expect_clone().returning(move || share(streaming_client.clone()));
        ArchiveCachingClient::new(caching_client, shared_client, archive_cache)
    }

    async fn create_test_client(streaming_client: StreamingClient) -> ArchiveCachingClient {
        let cache = Data::new(HybridCacheBuilder::new().memory(1024 * 1024).storage().build().await.unwrap());
        create_test_client_with_cache(streaming_client, cache, build_archive_cache(64 * 1024 * 1024)).await
    }

    /// A mock that passes its calls on to `streaming_client`, as mocks can't be cloned.
    fn share(streaming_client: Arc<StreamingClient>) -> StreamingClient {
        let mut shared_client = StreamingClient::default();
        let (ranges_client, download_client, clone_client) = (streaming_client.clone(), streaming_client.clone(), streaming_client);
        shared_client.expect_get_chunk_ranges().returning(move |addr| ranges_client.get_chunk_ranges(addr).now_or_never().unwrap());
        shared_client.expect_download_stream().returning(move |addr, from, to| download_client.download_stream(addr, from, to).now_or_never().unwrap());
        shared_client.expect_clone().returning(move || share(clone_client.clone()));
        shared_client
    }

    fn is_unreadable(result: &Result<Arc<Archive>, ArchiveError>) -> bool {
        matches!(result, Err(ArchiveError::GetError(GetError::ArchiveIndexUnreadable(_))))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_archive_get_unreadable_index_is_not_cached() {
        let (tar, _) = build_archive(3);
        let missing_from = tar.len() - 10;
        let is_restored = Arc::new(AtomicBool::new(false));
        let client = create_test_client(mock_missing_chunks(tar, missing_from, is_restored.clone())).await;

        let result = client.archive_get(XorName::default()).await;
        assert!(is_unreadable(&result));
        assert!(result.err().unwrap().to_string().contains("chunk not found: 572e"));

        is_restored.store(true, Ordering::Relaxed);
        assert_eq!(client.archive_get(XorName::default()).await.unwrap().vec().len(), 3);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_archive_get_unreadable_index_spanning_chunks() {
        // the end can be read, but not all of the index: the reads go backwards, so fail on an earlier chunk
        let (tar, _) = build_archive(100);
        let len = tar.len();
        let data = Bytes::from(tar);
        let ranges = chunk_ranges(len as u64, 100_000);
        let last_start = ranges.last().unwrap().start as i64;
        let mut streaming_client = StreamingClient::default();
        streaming_client.expect_get_chunk_ranges().returning(move |_| Ok(ranges.clone()));
        streaming_client.expect_download_stream().returning(move |_, from, to| {
            if to < 100_000 || to >= last_start {
                Ok(data.slice(from as usize..to as usize + 1))
            } else {
                Err(GetError::NetworkOffline("connection reset".to_string()).into())
            }
        });
        assert!(is_unreadable(&create_test_client(streaming_client).await.archive_get(XorName::default()).await));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_archive_get_not_unreadable() {
        let (tar, _) = build_archive(3);
        let len = tar.len();
        let mut plain_tar = tar.clone();
        plain_tar.truncate(512 * 3 * 2); // the entries, without the index
        plain_tar.extend([0; 1024]);
        let plain_len = plain_tar.len();
        let never = Arc::new(AtomicBool::new(false));
        for (case, data, missing_from) in [
            ("complete tar without an index", plain_tar, plain_len),
            ("data that is not a tar, with a missing end", vec![7u8; len], len - 10),
        ] {
            let result = create_test_client(mock_missing_chunks(data, missing_from, never.clone())).await.archive_get(XorName::default()).await;
            assert!(result.is_err() && !is_unreadable(&result), "{}", case);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_archive_get_data_that_cannot_be_read_is_not_taken_for_a_plain_file() {
        let (tar, _) = build_archive(3);
        let never = Arc::new(AtomicBool::new(false));
        assert!(is_unreadable(&create_test_client(mock_missing_chunks(tar, 0, never)).await.archive_get(XorName::default()).await));

        for (error, is_missing) in [(GetError::NetworkOffline("connection reset".to_string()), false), (GetError::RecordNotFound("no data map".to_string()), true)] {
            let mut streaming_client = StreamingClient::default();
            streaming_client.expect_get_chunk_ranges().returning(move |_| Err(error.clone().into()));
            let result = create_test_client(streaming_client).await.archive_get(XorName::default()).await;
            assert_eq!(is_unreadable(&result), !is_missing);
            assert_eq!(matches!(result, Err(ArchiveError::GetError(GetError::DataNotFound(_)))), is_missing);
        }
    }

    #[test]
    fn test_next_read_range() {
        let ranges = vec![0..100_000, 100_000..200_000, 200_000..200_010];
        let mut next_chunk = ranges.len();
        assert_eq!(ArchiveCachingClient::next_read_range(&ranges, &mut next_chunk, 200_010), Some(100_000..200_010));
        assert_eq!(ArchiveCachingClient::next_read_range(&ranges, &mut next_chunk, 100_000), Some(0..100_000));
        assert_eq!(ArchiveCachingClient::next_read_range(&ranges, &mut next_chunk, 0), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_archive_get_returns_cached_arc_without_redecoding() {
        let (tar, _) = build_archive(5);
        let (streaming_client, reads) = mock_streaming_client(tar.clone(), chunk_ranges(tar.len() as u64, 4_190_208), 0);
        let hybrid_cache = Data::new(HybridCacheBuilder::new().memory(1024).storage().build().await.unwrap());
        let archive_cache = build_archive_cache(64 * 1024 * 1024);
        let client = create_test_client_with_cache(streaming_client, hybrid_cache.clone(), archive_cache).await;
        let addr = [1u8; 32];

        let first = client.archive_get(addr).await.unwrap();
        assert_eq!(first.vec().len(), 5);
        assert_eq!(reads.lock().unwrap().len(), 1);

        // Even if the serialised hybrid-cache entry is removed, the decoded Arc is served directly.
        hybrid_cache.remove(&format!("{}{}", ARCHIVE_CACHE_KEY, hex::encode(addr)));
        let second = client.archive_get(addr).await.unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(reads.lock().unwrap().len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_archive_cache_evicts_by_size_and_redecodes_from_hybrid_cache() {
        let (tar, index) = build_archive(10);
        let sample = Archive::build_from_tar(&[0u8; 32], Bytes::from(index));
        let entry_weight = size_of::<XorName>() + sample.memory_size();
        // Room for 1 archive comfortably, but not 3.
        let archive_cache = build_archive_cache(entry_weight + entry_weight / 2);
        let hybrid_cache = Data::new(HybridCacheBuilder::new().memory(1024).storage().build().await.unwrap());
        let (streaming_client, reads) = mock_streaming_client(tar.clone(), chunk_ranges(tar.len() as u64, 4_190_208), 0);
        let client = create_test_client_with_cache(streaming_client, hybrid_cache, archive_cache.clone()).await;

        let addrs = [[1u8; 32], [2u8; 32], [3u8; 32]];
        let mut initial = Vec::new();
        for addr in addrs {
            initial.push(client.archive_get(addr).await.unwrap());
        }
        assert_eq!(reads.lock().unwrap().len(), 3);

        // At least one archive must have been evicted to stay within the byte limit.
        let evicted_idx = addrs.iter().position(|addr| archive_cache.get(addr).is_none())
            .expect("expected at least one archive to be evicted");

        // Re-fetching the evicted archive decodes a fresh Arc from the hybrid cache without hitting the network.
        let redecoded = client.archive_get(addrs[evicted_idx]).await.unwrap();
        assert!(!Arc::ptr_eq(&initial[evicted_idx], &redecoded));
        assert_eq!(redecoded.vec().len(), 10);
        assert_eq!(reads.lock().unwrap().len(), 3);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_archive_cache_disabled_does_not_keep_decoded_index_in_memory() {
        let (tar, _) = build_archive(3);
        let (streaming_client, reads) = mock_streaming_client(tar.clone(), chunk_ranges(tar.len() as u64, 4_190_208), 0);
        let hybrid_cache = Data::new(HybridCacheBuilder::new().memory(1024).storage().build().await.unwrap());
        let archive_cache = build_archive_cache(0);
        let client = create_test_client_with_cache(streaming_client, hybrid_cache, archive_cache.clone()).await;
        let addr = [2u8; 32];

        let first = client.archive_get(addr).await.unwrap();
        assert!(archive_cache.get(&addr).is_none());
        let second = client.archive_get(addr).await.unwrap();
        assert!(archive_cache.get(&addr).is_none());
        assert!(!Arc::ptr_eq(&first, &second));
        // Still served from the hybrid cache behind it, not re-fetched from the network.
        assert_eq!(reads.lock().unwrap().len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_archive_get_rebuilds_old_serialized_format_from_hybrid_cache() {
        let (tar, index) = build_archive(3);
        let (streaming_client, reads) = mock_streaming_client(tar.clone(), chunk_ranges(tar.len() as u64, 4_190_208), 0);
        let hybrid_cache = Data::new(HybridCacheBuilder::new().memory(1024).storage().build().await.unwrap());
        let addr = [3u8; 32];
        // Simulate an older disk cache containing the old (HashMap, Vec) MessagePack layout under `ar`
        // and the raw index under `tar`.
        let legacy: (std::collections::HashMap<String, Vec<u8>>, Vec<u8>) = (std::collections::HashMap::new(), vec![]);
        hybrid_cache.insert(format!("{}{}", ARCHIVE_CACHE_KEY, hex::encode(addr)), rmp_serde::to_vec(&legacy).unwrap());
        hybrid_cache.insert(format!("{}{}", ARCHIVE_INDEX_CACHE_KEY, hex::encode(addr)), index.into_bytes());

        let client = create_test_client_with_cache(streaming_client, hybrid_cache, build_archive_cache(64 * 1024 * 1024)).await;
        let archive = client.archive_get(addr).await.unwrap();
        assert_eq!(archive.vec().len(), 3);
        assert_eq!(reads.lock().unwrap().len(), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_archive_get_data_not_found_is_not_cached() {
        let (tar, _) = build_archive(3);
        let data = Bytes::from(tar);
        let ranges = chunk_ranges(data.len() as u64, 4_190_208);
        let available = Arc::new(AtomicBool::new(false));
        let available_ranges = available.clone();
        let mut streaming_client = StreamingClient::default();
        streaming_client.expect_get_chunk_ranges().returning(move |_| {
            if available_ranges.load(Ordering::Relaxed) {
                Ok(ranges.clone())
            } else {
                Err(GetError::RecordNotFound("no data map".to_string()).into())
            }
        });
        streaming_client.expect_download_stream().returning(move |_, from, to| {
            let end = if to == 0 { data.len() } else { to as usize + 1 };
            Ok(data.slice(from as usize..end))
        });

        let client = create_test_client(streaming_client).await;
        assert!(matches!(client.archive_get(XorName::default()).await, Err(ArchiveError::GetError(GetError::DataNotFound(_)))));
        available.store(true, Ordering::Relaxed);
        assert_eq!(client.archive_get(XorName::default()).await.unwrap().vec().len(), 3);
    }
}
