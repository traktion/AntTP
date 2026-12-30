use std::ops::Range;
use ant_core::data::XorName;
use bytes::Bytes;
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

/// Reads at least this many bytes per fetch, adding earlier chunks when the last chunks are small
/// (self-encryption chunk sizes vary and the last chunk can be a few bytes).
const MIN_READ_BYTES: u64 = 64 * 1024;

/// Marker in the header of the first entry of a tar (both POSIX and GNU), and where it is.
const TAR_MAGIC: &[u8] = b"ustar";
const TAR_MAGIC_RANGE: Range<u64> = 257..262;

#[derive(Clone)]
pub struct ArchiveCachingClient {
    caching_client: CachingClient,
    streaming_client: StreamingClient
}

mock! {
    pub ArchiveCachingClient {
        pub fn new(caching_client: CachingClient, streaming_client: StreamingClient) -> Self;
        pub async fn archive_get(&self, addr: XorName) -> Result<Archive, ArchiveError>;
    }
    impl Clone for ArchiveCachingClient {
        fn clone(&self) -> Self;
    }
}

impl ArchiveCachingClient {
    pub fn new(caching_client: CachingClient, streaming_client: StreamingClient) -> Self {
        Self { caching_client, streaming_client }
    }

    /// Gets the archive at `addr`, parsed from its archive.tar.idx.
    ///
    /// Fails with `GetError::ArchiveIndexUnreadable` if it can't be read enough to know whether it has an
    /// index: its data map, or the end of what is, or may be, a tar. If there is no data at the address,
    /// it fails with `GetError::DataNotFound`. Any other error means that it is not an archive.
    pub async fn archive_get(&self, addr: XorName) -> Result<Archive, ArchiveError> {
        let local_self = self.clone();
        let cache_key = format!("{}{}", ARCHIVE_CACHE_KEY, hex::encode(addr));
        let cache_entry = self.caching_client.get_hybrid_cache().get_ref().get_or_fetch_once(&cache_key.clone(), || async move {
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
        }).await?;
        info!("retrieved archive for [{}] from hybrid cache", hex::encode(addr));
        match rmp_serde::from_slice(cache_entry.value()) {
            Ok(archive) => Ok(archive),
            Err(err) => {
                warn!("Failed to deserialize archive for [{}] from hybrid cache: {:?}. Evicting and retrying...", hex::encode(addr), err);
                self.caching_client.get_hybrid_cache().get_ref().remove(&cache_key);
                Box::pin(self.archive_get(addr)).await
            }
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

    async fn create_test_client(streaming_client: StreamingClient) -> ArchiveCachingClient {
        let cache = Data::new(HybridCacheBuilder::new().memory(1024 * 1024).storage().build().await.unwrap());
        let mut caching_client = CachingClient::default();
        caching_client.expect_get_hybrid_cache().return_const(cache.clone());
        caching_client.expect_clone().returning(move || {
            let mut caching_client = CachingClient::default();
            caching_client.expect_get_hybrid_cache().return_const(cache.clone());
            caching_client
        });
        let streaming_client = Arc::new(streaming_client);
        let mut shared_client = StreamingClient::default();
        shared_client.expect_clone().returning(move || share(streaming_client.clone()));
        ArchiveCachingClient::new(caching_client, shared_client)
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

    fn is_unreadable(result: &Result<Archive, ArchiveError>) -> bool {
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
}
