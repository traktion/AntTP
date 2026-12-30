use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use actix_web::web::Data;
use ant_core::data::XorName;
use bytes::Bytes;
use foyer::{HybridCache, Load};
use crate::client::hybrid_cache_ext::HybridCacheExt;
use futures_util::future::BoxFuture;
use futures_util::{Stream, StreamExt};
use log::debug;
use tiny_keccak::{Hasher, Sha3};
use tokio::sync::watch;
use tokio::task::AbortHandle;
use crate::error::chunk_error::ChunkError;
use crate::error::GetStreamError;
use crate::service::file_service::FileService;

/// Prefix of the cache keys of content hashes
const CONTENT_HASH_CACHE_KEY: &str = "ch";

/// Bytes of a file, as they are downloaded.
pub type ContentStream = Pin<Box<dyn Stream<Item = Result<Bytes, ChunkError>> + Send>>;

/// Streams `size` bytes of the data at an address, from `offset`.
pub type ContentSource = Arc<dyn Fn(XorName, u64, u64) -> BoxFuture<'static, Result<ContentStream, ChunkError>> + Send + Sync>;

/// SHA3-256 of a file's content, as in its `xorname`, or the error that stopped it being downloaded.
pub type HashResult = Result<[u8; 32], ChunkError>;

/// A file in an archive, whose content is hashed.
#[derive(Debug, Clone)]
pub struct ArchiveFile {
    pub archive_address: XorName,
    pub path: String,
    /// Address of the data holding the file, and where the file is within it
    pub data_address: XorName,
    pub offset: u64,
    pub size: u64,
}

impl ArchiveFile {
    /// Archives never change, so the hash of a path in one never goes out of date.
    fn cache_key(&self) -> String {
        format!("{}{}/{}", CONTENT_HASH_CACHE_KEY, hex::encode(self.archive_address), self.path)
    }
}

/// SHA3-256 of content that is already in memory.
pub fn content_hash(content: &[u8]) -> [u8; 32] {
    let mut sha3 = Sha3::v256();
    sha3.update(content);
    let mut hash = [0u8; 32];
    sha3.finalize(&mut hash);
    hash
}

/// Hashes the content of files in archives, so that it can be checked against their `xorname`.
///
/// Requests for the same file share one hashing task, which stops once no request is waiting for it.
/// Hashes are kept in the disk cache, or in the memory cache if there is no disk cache, so that a
/// file is not hashed again. This is best effort: a file is hashed again if its hash was not kept.
#[derive(Clone)]
pub struct ContentHashService {
    hybrid_cache: Data<HybridCache<String, Vec<u8>>>,
    source: ContentSource,
    hashing: Arc<Mutex<HashMap<String, (u64, Weak<Hashing>)>>>,
    next_id: Arc<AtomicU64>,
}

impl ContentHashService {
    pub fn new(hybrid_cache: Data<HybridCache<String, Vec<u8>>>, source: ContentSource) -> Self {
        ContentHashService { hybrid_cache, source, hashing: Arc::new(Mutex::new(HashMap::new())), next_id: Arc::new(AtomicU64::new(0)) }
    }

    pub fn from_file_service(hybrid_cache: Data<HybridCache<String, Vec<u8>>>, file_service: FileService) -> Self {
        let source: ContentSource = Arc::new(move |data_address, offset, size| {
            let file_service = file_service.clone();
            Box::pin(async move {
                let stream = file_service.download_data_stream(data_address, offset, size).await?;
                Ok(Box::pin(stream.map(|item| item.map_err(ChunkError::from))) as ContentStream)
            })
        });
        Self::new(hybrid_cache, source)
    }

    /// The hash of the file, if it is known, without hashing it.
    pub async fn known_hash(&self, file: &ArchiveFile) -> Option<[u8; 32]> {
        let key = file.cache_key();
        let hashed = self.in_progress(&key).and_then(|hashing| match hashing.result() {
            Some(Ok(hash)) => Some(hash),
            _ => None,
        });
        match hashed {
            Some(hash) => Some(hash),
            None => Self::load(&self.hybrid_cache, &key).await,
        }
    }

    /// Starts hashing the file, or joins the hashing of it that is in progress.
    pub fn hash(&self, file: &ArchiveFile) -> HashWaiter {
        let key = file.cache_key();
        let mut hashing = self.hashing.lock().unwrap();
        if let Some(existing) = hashing.get(&key).and_then(|(_, weak)| weak.upgrade()) {
            return HashWaiter(existing);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = watch::channel(None);
        let task = tokio::spawn(Self::hash_and_store(self.source.clone(), self.hybrid_cache.clone(), file.clone(), key.clone(), sender));
        let waiter = Arc::new(Hashing { key: key.clone(), id, hashing: self.hashing.clone(), result: receiver, task: task.abort_handle() });
        hashing.insert(key, (id, Arc::downgrade(&waiter)));
        HashWaiter(waiter)
    }

    fn in_progress(&self, key: &str) -> Option<HashWaiter> {
        let hashing = self.hashing.lock().unwrap();
        hashing.get(key).and_then(|(_, weak)| weak.upgrade()).map(HashWaiter)
    }

    async fn hash_and_store(source: ContentSource, hybrid_cache: Data<HybridCache<String, Vec<u8>>>, file: ArchiveFile, key: String, sender: watch::Sender<Option<HashResult>>) {
        // another request may have hashed it since it was looked for
        if let Some(hash) = Self::load(&hybrid_cache, &key).await {
            let _ = sender.send(Some(Ok(hash)));
            return;
        }
        debug!("hashing [{}] of archive [{}]", file.path, hex::encode(file.archive_address));
        let result = Self::hash_content(&source, &file).await;
        if let Ok(hash) = &result {
            Self::store(&hybrid_cache, key, hash);
        }
        let _ = sender.send(Some(result));
    }

    async fn hash_content(source: &ContentSource, file: &ArchiveFile) -> HashResult {
        let mut sha3 = Sha3::v256();
        // a size of 0 would be taken as the size of all the data, so an empty file is not downloaded
        if file.size > 0 {
            let mut stream = source(file.data_address, file.offset, file.size).await?;
            let mut length = 0u64;
            while let Some(bytes) = stream.next().await {
                let bytes = bytes?;
                length += bytes.len() as u64;
                sha3.update(&bytes);
            }
            if length != file.size {
                return Err(GetStreamError::BadReceiver(format!("[{}] of [{}] bytes of [{}] were received", length, file.size, file.path)).into());
            }
        }
        let mut hash = [0u8; 32];
        sha3.finalize(&mut hash);
        Ok(hash)
    }

    /// The memory cache counts entries, not bytes, so a hash would take the place of a chunk.
    /// The hash is kept on disk only, unless there is no disk cache.
    fn store(hybrid_cache: &HybridCache<String, Vec<u8>>, key: String, hash: &[u8; 32]) {
        hybrid_cache.insert_on_disk_unverified(key, hash.to_vec());
    }

    /// A `get` would put the hash in the memory cache too, so the disk cache is read directly.
    async fn load(hybrid_cache: &HybridCache<String, Vec<u8>>, key: &String) -> Option<[u8; 32]> {
        let value = if hybrid_cache.is_hybrid() {
            match hybrid_cache.storage().load(key).await {
                Ok(Load::Entry { value, .. }) => Some(value),
                Ok(Load::Piece { piece, .. }) => Some(piece.value().clone()),
                _ => None,
            }
        } else {
            hybrid_cache.memory().get(key).map(|entry| entry.value().clone())
        };
        value.and_then(|value| <[u8; 32]>::try_from(value.as_slice()).ok())
    }
}

/// Hashing of a file, which stops when the last request waiting for it goes.
struct Hashing {
    key: String,
    id: u64,
    hashing: Arc<Mutex<HashMap<String, (u64, Weak<Hashing>)>>>,
    result: watch::Receiver<Option<HashResult>>,
    task: AbortHandle,
}

impl Drop for Hashing {
    fn drop(&mut self) {
        self.task.abort();
        // another request may have started hashing the file again since
        let mut hashing = self.hashing.lock().unwrap();
        if hashing.get(&self.key).is_some_and(|(id, _)| *id == self.id) {
            hashing.remove(&self.key);
        }
    }
}

/// A request waiting for a file to be hashed. Hashing stops once every waiter is dropped.
#[derive(Clone)]
pub struct HashWaiter(Arc<Hashing>);

impl HashWaiter {
    /// Waits for the file to be hashed.
    pub async fn hash(&self) -> HashResult {
        let mut result = self.0.result.clone();
        match result.wait_for(Option::is_some).await {
            Ok(result) => result.clone().expect("hash result is set"),
            Err(_) => Err(GetStreamError::BadReceiver("hashing stopped before it finished".to_string()).into()),
        }
    }

    /// The result, if hashing has finished.
    pub fn result(&self) -> Option<HashResult> {
        self.0.result.borrow().clone()
    }

    /// Keeps hashing going until it finishes or fails, once this request is done, so that a later
    /// request can get the result. A large file may take many minutes to download.
    pub fn finish_in_background(self) {
        if self.result().is_some() {
            return;
        }
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = self.hash().await;
            });
        }
    }
}

/// Body of a response sent before the content was hashed. Once all of it is sent, hashing carries
/// on until it finishes, but if the client goes away first, it stops unless other requests wait for it.
pub struct HashingBody<S> {
    inner: S,
    waiter: Option<HashWaiter>,
    finished: bool,
}

impl<S> HashingBody<S> {
    pub fn new(inner: S, waiter: Option<HashWaiter>) -> Self {
        HashingBody { inner, waiter, finished: false }
    }
}

impl<S: Stream + Unpin> Stream for HashingBody<S> {
    type Item = S::Item;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let poll = self.inner.poll_next_unpin(cx);
        if let Poll::Ready(None) = poll {
            self.finished = true;
        }
        poll
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

impl<S> Drop for HashingBody<S> {
    fn drop(&mut self) {
        if let Some(waiter) = self.waiter.take() && self.finished {
            waiter.finish_in_background();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;
    use foyer::{BlockEngineConfig, FsDeviceBuilder, HybridCacheBuilder, PsyncIoEngineConfig, DeviceBuilder};
    use futures_util::stream;
    use crate::error::GetError;

    const CONTENT: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";

    fn file(path: &str, size: u64) -> ArchiveFile {
        ArchiveFile { archive_address: [1; 32], path: path.to_string(), data_address: [2; 32], offset: 10, size }
    }

    /// Serves CONTENT in two parts, after `delay`, counting the downloads started and dropped.
    #[derive(Clone, Default)]
    struct FakeSource {
        started: Arc<AtomicUsize>,
        dropped: Arc<AtomicUsize>,
    }

    struct CountDrop(Arc<AtomicUsize>);
    impl Drop for CountDrop {
        fn drop(&mut self) { self.0.fetch_add(1, Ordering::SeqCst); }
    }

    impl FakeSource {
        fn source(&self, delay: Duration, fail: bool) -> ContentSource {
            let fake = self.clone();
            Arc::new(move |_, _, _| {
                fake.started.fetch_add(1, Ordering::SeqCst);
                let dropped = CountDrop(fake.dropped.clone());
                Box::pin(async move {
                    let _dropped = dropped;
                    tokio::time::sleep(delay).await;
                    if fail {
                        return Err(GetError::NetworkOffline("offline".to_string()).into());
                    }
                    let parts = vec![Ok(Bytes::from_static(&CONTENT[..10])), Ok(Bytes::from_static(&CONTENT[10..]))];
                    Ok(Box::pin(stream::iter(parts)) as ContentStream)
                })
            })
        }
    }

    async fn memory_cache() -> Data<HybridCache<String, Vec<u8>>> {
        Data::new(HybridCacheBuilder::new().memory(16).storage().build().await.unwrap())
    }

    fn content_hash() -> [u8; 32] {
        xor_name::XorName::from_content(CONTENT).0
    }

    #[tokio::test]
    async fn test_hash_is_of_the_content_and_is_remembered() {
        let fake = FakeSource::default();
        let service = ContentHashService::new(memory_cache().await, fake.source(Duration::ZERO, false));
        let file = file("data.txt", CONTENT.len() as u64);

        assert_eq!(service.known_hash(&file).await, None);
        assert_eq!(service.hash(&file).hash().await.unwrap(), content_hash());
        assert_eq!(service.known_hash(&file).await, Some(content_hash()));
        assert_eq!(service.hash(&file).hash().await.unwrap(), content_hash());
        assert_eq!(fake.started.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_empty_file_is_not_downloaded() {
        let fake = FakeSource::default();
        let service = ContentHashService::new(memory_cache().await, fake.source(Duration::ZERO, false));

        assert_eq!(service.hash(&file("empty.txt", 0)).hash().await.unwrap(), xor_name::XorName::from_content(b"").0);
        assert_eq!(fake.started.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn test_short_content_is_an_error() {
        let fake = FakeSource::default();
        let service = ContentHashService::new(memory_cache().await, fake.source(Duration::ZERO, false));

        assert!(service.hash(&file("data.txt", CONTENT.len() as u64 + 1)).hash().await.is_err());
    }

    #[tokio::test]
    async fn test_download_error_is_returned_and_not_remembered() {
        let fake = FakeSource::default();
        let service = ContentHashService::new(memory_cache().await, fake.source(Duration::ZERO, true));
        let file = file("data.txt", CONTENT.len() as u64);

        assert!(matches!(service.hash(&file).hash().await, Err(ChunkError::GetError(GetError::NetworkOffline(_)))));
        assert_eq!(service.known_hash(&file).await, None);
    }

    #[tokio::test]
    async fn test_requests_for_the_same_file_share_one_task() {
        let fake = FakeSource::default();
        let service = ContentHashService::new(memory_cache().await, fake.source(Duration::from_millis(50), false));
        let file = file("data.txt", CONTENT.len() as u64);

        let first = service.hash(&file);
        let second = service.hash(&file);
        let (first, second) = tokio::join!(first.hash(), second.hash());
        assert_eq!(first.unwrap(), content_hash());
        assert_eq!(second.unwrap(), content_hash());
        assert_eq!(fake.started.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn test_hashing_stops_when_nobody_waits() {
        let fake = FakeSource::default();
        let service = ContentHashService::new(memory_cache().await, fake.source(Duration::from_secs(10), false));
        let file = file("data.txt", CONTENT.len() as u64);

        let waiter = service.hash(&file);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(fake.started.load(Ordering::SeqCst), 1);
        drop(waiter);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(fake.dropped.load(Ordering::SeqCst), 1);
        assert!(service.in_progress(&file.cache_key()).is_none());

        // and is started again when next asked for
        assert_eq!(service.hash(&file).hash().await.unwrap(), content_hash());
        assert_eq!(fake.started.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn test_hashing_in_the_background_carries_on_until_it_finishes() {
        let fake = FakeSource::default();
        let service = ContentHashService::new(memory_cache().await, fake.source(Duration::from_secs(600), false));
        let file = file("data.txt", CONTENT.len() as u64);

        service.hash(&file).finish_in_background();
        tokio::time::sleep(Duration::from_secs(599)).await;
        assert_eq!(service.known_hash(&file).await, None);
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(service.known_hash(&file).await, Some(content_hash()));
        assert_eq!(fake.started.load(Ordering::SeqCst), 1);
        // and then it is done
        assert!(service.in_progress(&file.cache_key()).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn test_hashing_in_the_background_ends_when_the_download_fails() {
        let fake = FakeSource::default();
        let service = ContentHashService::new(memory_cache().await, fake.source(Duration::from_secs(600), true));
        let file = file("data.txt", CONTENT.len() as u64);

        service.hash(&file).finish_in_background();
        tokio::time::sleep(Duration::from_secs(601)).await;
        assert!(service.in_progress(&file.cache_key()).is_none());
        assert_eq!(service.known_hash(&file).await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn test_body_sent_carries_on_but_body_dropped_does_not() {
        let fake = FakeSource::default();
        let service = ContentHashService::new(memory_cache().await, fake.source(Duration::from_secs(600), false));

        let sent = file("sent.txt", CONTENT.len() as u64);
        let mut body = HashingBody::new(stream::iter(vec![1, 2]), Some(service.hash(&sent)));
        while body.next().await.is_some() {}
        drop(body);

        let dropped = file("dropped.txt", CONTENT.len() as u64);
        let mut body = HashingBody::new(stream::iter(vec![1, 2]), Some(service.hash(&dropped)));
        body.next().await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        drop(body);

        tokio::time::sleep(Duration::from_secs(600)).await;
        assert_eq!(service.known_hash(&sent).await, Some(content_hash()));
        assert_eq!(service.known_hash(&dropped).await, None);
        assert_eq!(fake.started.load(Ordering::SeqCst), 2);
        assert_eq!(fake.dropped.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn test_hash_is_kept_on_disk_but_not_in_memory() {
        let directory = tempfile::tempdir().unwrap();
        let device = FsDeviceBuilder::new(directory.path()).with_capacity(16 * 1024 * 1024).build().unwrap();
        let hybrid_cache = Data::new(HybridCacheBuilder::new().memory(16).storage()
            .with_io_engine_config(PsyncIoEngineConfig::new())
            .with_engine_config(BlockEngineConfig::new(device))
            .build().await.unwrap());
        let fake = FakeSource::default();
        let service = ContentHashService::new(hybrid_cache.clone(), fake.source(Duration::ZERO, false));
        let file = file("data.txt", CONTENT.len() as u64);

        service.hash(&file).hash().await.unwrap();
        hybrid_cache.storage().wait().await;

        assert!(hybrid_cache.memory().get(&file.cache_key()).is_none());
        let reloaded = ContentHashService::new(hybrid_cache, fake.source(Duration::ZERO, false));
        assert_eq!(reloaded.known_hash(&file).await, Some(content_hash()));
        assert_eq!(fake.started.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_hash_is_not_kept_without_a_cache() {
        let hybrid_cache = Data::new(HybridCacheBuilder::new().memory(16)
            .with_filter(|_: &String, _: &Vec<u8>| false).storage().build().await.unwrap());
        let fake = FakeSource::default();
        let service = ContentHashService::new(hybrid_cache, fake.source(Duration::ZERO, false));
        let file = file("data.txt", CONTENT.len() as u64);

        assert_eq!(service.hash(&file).hash().await.unwrap(), content_hash());
        assert_eq!(service.known_hash(&file).await, None);
    }
}
