use std::future::Future;
use std::io;
use std::time::Duration;
use bytes::Bytes;
use foyer::{HybridCache, HybridCacheEntry, Load};
use log::{debug, warn};
use tokio::sync::Mutex;
use crate::controller::StoreType;

/// The most that is queued for the disk at once by reliable writes: two full chunks. foyer (0.22.6)
/// gathers writes in a 16 MB buffer while the last one is being flushed, and drops those that don't fit.
const MAX_BATCH_SIZE: usize = 9 * 1024 * 1024;
/// foyer writes each entry in whole pages.
const PAGE_SIZE: usize = 4096;
const MAX_ATTEMPTS: u32 = 10;
/// Multiplied by the number of the attempt.
const RETRY_DELAY: Duration = Duration::from_millis(50);
/// foyer never finishes a flush if it has run out of clean blocks (foyer-rs/foyer#1373).
const FLUSH_TIMEOUT: Duration = Duration::from_secs(10);

/// The longest a write to the network waits for the disk cache, including for other writes.
const NETWORK_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// Held while a batch is written, as batches written together could overflow foyer's buffer. It is
/// released between batches, so that a small write doesn't wait for all of a large one.
static DISK_WRITES: Mutex<()> = Mutex::const_new(());

/// Everything AntTP writes to foyer goes through here, so that how it is written can be changed in one place.
///
/// foyer queues disk writes, and silently drops them if they arrive faster than the disk can take
/// them, or if the disk write fails. The older value of the key, if any, is then read from disk again.
/// Use [`Self::insert_reliably`] for anything that must not be lost. Once foyer can report or retry
/// dropped writes itself (foyer-rs/foyer#1334, #1378), only that needs to change.
pub trait HybridCacheExt {
    /// Gets the entry for `key`, calling `fetch` and caching its result only on a miss. As with
    /// [`Self::insert_unverified`], the disk write may be dropped, so it is then fetched again.
    ///
    /// With `HybridCachePolicy::WriteOnInsertion`, foyer's `get_or_fetch` (0.22.6) queues a disk
    /// write for every entry it returns, including memory and disk hits, not just entries it
    /// fetched. Repeated reads of cached data therefore keep rewriting it to the disk cache (#281).
    ///
    /// A plain `get` serves memory and disk hits, as it never writes to disk. Only on a miss does
    /// this fall back to `get_or_fetch`, so concurrent misses still share one fetch, and only
    /// fetched entries are written to disk. If another task caches the key between the two
    /// lookups, `get_or_fetch` returns that entry and may write it once more, which is harmless.
    fn get_or_fetch_once<F, FU>(&self, key: &str, fetch: F)
        -> impl Future<Output = foyer::Result<HybridCacheEntry<String, Vec<u8>>>> + Send
    where
        F: FnOnce() -> FU + Send,
        FU: Future<Output = anyhow::Result<Vec<u8>>> + Send + 'static;

    /// Writes `entries` to memory and disk, and returns once all of them can be read from disk.
    /// Fails if they can't be written, or don't fit in the disk cache. Some may be cached by then.
    ///
    /// Without a disk cache, they are only written to memory.
    fn insert_reliably(&self, entries: Vec<(String, Bytes)>) -> impl Future<Output = io::Result<()>> + Send;

    /// Writes to memory, and to disk unless foyer drops it. Doesn't wait for the disk, so it suits
    /// what can be fetched again.
    fn insert_unverified(&self, key: String, value: Vec<u8>);

    /// Caches a write that was accepted, with [`Self::insert_reliably`]. Returns whether it is on disk.
    ///
    /// Fails if it can't be written with [`StoreType::Disk`], as it is then the only copy. With
    /// [`StoreType::Network`] it is queued already, so an error could make the client pay for it again.
    /// It is then only kept in memory, and the disk may still hold an older value.
    fn insert_accepted(&self, entries: Vec<(String, Bytes)>, store_type: &StoreType) -> impl Future<Output = io::Result<bool>> + Send;

    /// Writes to disk only, unless foyer drops it, or to memory if there is no disk cache. Doesn't
    /// wait for the disk.
    fn insert_on_disk_unverified(&self, key: String, value: Vec<u8>);

    /// Gets what [`Self::insert_on_disk_unverified`] wrote, if it is still there. A `get` would put it in
    /// the memory cache too, where it would take the place of a chunk.
    fn get_from_disk(&self, key: &str) -> impl Future<Output = Option<Vec<u8>>> + Send;
}

impl HybridCacheExt for HybridCache<String, Vec<u8>> {
    async fn get_or_fetch_once<F, FU>(&self, key: &str, fetch: F) -> foyer::Result<HybridCacheEntry<String, Vec<u8>>>
    where
        F: FnOnce() -> FU + Send,
        FU: Future<Output = anyhow::Result<Vec<u8>>> + Send + 'static,
    {
        if let Some(entry) = self.get(key).await? {
            return Ok(entry);
        }
        self.get_or_fetch(key, fetch).await
    }

    async fn insert_reliably(&self, entries: Vec<(String, Bytes)>) -> io::Result<()> {
        if !self.is_hybrid() {
            entries.into_iter().for_each(|(key, value)| insert_in_memory(self, key, value.to_vec()));
            return Ok(());
        }
        for batch in batches(&entries) {
            write_batch(self, batch).await?;
        }
        // the first batches are evicted by the last if they don't all fit
        match entries.iter().find(|(key, _)| !self.storage().may_contains(key)) {
            Some((key, _)) => Err(io::Error::new(io::ErrorKind::StorageFull,
                format!("[{}] was evicted from the disk cache while the rest was written, so the cache may be too small", key))),
            None => Ok(()),
        }
    }

    fn insert_unverified(&self, key: String, value: Vec<u8>) {
        self.insert(key, value);
    }

    async fn insert_accepted(&self, entries: Vec<(String, Bytes)>, store_type: &StoreType) -> io::Result<bool> {
        if *store_type == StoreType::Disk {
            return self.insert_reliably(entries).await.map(|_| true);
        }
        let written = tokio::time::timeout(NETWORK_WRITE_TIMEOUT, self.insert_reliably(entries.clone())).await
            .unwrap_or_else(|_| Err(io::Error::new(io::ErrorKind::TimedOut, "the disk cache is too slow, or has stopped writing")));
        if let Err(e) = &written {
            warn!("Data sent to the network was not all written to the disk cache, so it may have to be fetched again: {}", e);
            entries.into_iter().for_each(|(key, value)| insert_in_memory(self, key, value.to_vec()));
        }
        Ok(written.is_ok())
    }

    fn insert_on_disk_unverified(&self, key: String, value: Vec<u8>) {
        if !self.is_hybrid() {
            insert_in_memory(self, key, value);
        } else if self.storage_writer(key.clone()).insert(value).is_none() {
            debug!("[{}] was not written to the disk cache", key);
        }
    }

    async fn get_from_disk(&self, key: &str) -> Option<Vec<u8>> {
        if !self.is_hybrid() {
            return self.memory().get(key).map(|entry| entry.value().clone());
        }
        match self.storage().load(key).await {
            Ok(Load::Entry { value, .. }) => Some(value),
            Ok(Load::Piece { piece, .. }) => Some(piece.value().clone()),
            _ => None,
        }
    }
}

/// Only for when there is no disk cache, or it can't be written. The disk could still hold an older
/// value of the key, which would be read once this one is evicted.
fn insert_in_memory(cache: &HybridCache<String, Vec<u8>>, key: String, value: Vec<u8>) {
    cache.memory().insert(key, value);
}

/// Splits `entries` into batches of up to `MAX_BATCH_SIZE`, or of a single entry if it is larger.
fn batches(entries: &[(String, Bytes)]) -> Vec<&[(String, Bytes)]> {
    let mut batches = vec![];
    let (mut start, mut size) = (0, 0);
    for (index, (key, value)) in entries.iter().enumerate() {
        // the extra page is for the header of the entry
        let entry_size = (key.len() + value.len()).next_multiple_of(PAGE_SIZE) + PAGE_SIZE;
        if index > start && size + entry_size > MAX_BATCH_SIZE {
            batches.push(&entries[start..index]);
            (start, size) = (index, 0);
        }
        size += entry_size;
    }
    if start < entries.len() {
        batches.push(&entries[start..]);
    }
    batches
}

/// Writes `batch` until all of it is on disk. Other writes, such as of chunks read from the network,
/// share foyer's buffer, so some may be dropped even though the batch fits.
async fn write_batch(cache: &HybridCache<String, Vec<u8>>, batch: &[(String, Bytes)]) -> io::Result<()> {
    let _turn = DISK_WRITES.lock().await;
    let mut missing: Vec<&(String, Bytes)> = batch.iter().collect();
    for attempt in 1..=MAX_ATTEMPTS {
        for (key, value) in &missing {
            cache.insert(key.clone(), value.to_vec());
        }
        tokio::time::timeout(FLUSH_TIMEOUT, cache.storage().wait()).await.map_err(|_| {
            warn!("The disk cache has stopped writing. If this continues after a restart, stop AntTP and delete the files in its cache directory");
            io::Error::new(io::ErrorKind::TimedOut, "the disk cache has stopped writing")
        })?;
        let mut still_missing = vec![];
        for entry in missing {
            if !is_on_disk(cache, entry).await {
                still_missing.push(entry);
            }
        }
        missing = still_missing;
        if missing.is_empty() {
            return Ok(());
        }
        debug!("[{}] of [{}] entries were not written to the disk cache on attempt [{}]", missing.len(), batch.len(), attempt);
        if attempt < MAX_ATTEMPTS {
            tokio::time::sleep(RETRY_DELAY * attempt).await;
        }
    }
    Err(io::Error::other(format!("[{}] could not be written to the disk cache", missing[0].0)))
}

/// Whether the disk holds this value, rather than an older one. A `Load::Piece` is only queued.
async fn is_on_disk(cache: &HybridCache<String, Vec<u8>>, (key, value): &(String, Bytes)) -> bool {
    match cache.storage().load(key).await {
        Ok(Load::Entry { value: on_disk, .. }) => on_disk == *value,
        Ok(_) => false,
        Err(e) => {
            warn!("cannot read [{}] back from the disk cache: {}", key, e);
            false
        }
    }
}

#[cfg(test)]
pub(crate) mod test_utils {
    use std::path::Path;
    use foyer::{BlockEngineConfig, DeviceBuilder, FsDeviceBuilder, HybridCache, HybridCacheBuilder, HybridCachePolicy, PsyncIoEngineConfig, RejectAll, StorageFilter};

    /// A cache with a disk cache in `directory`, which refuses every write if `is_broken`.
    pub(crate) async fn disk_cache(directory: &Path, disk_mb: usize, is_broken: bool) -> HybridCache<String, Vec<u8>> {
        let device = FsDeviceBuilder::new(directory).with_capacity(disk_mb * 1024 * 1024).build().unwrap();
        let filter = if is_broken { StorageFilter::new().with_condition(RejectAll) } else { StorageFilter::new() };
        HybridCacheBuilder::new().with_policy(HybridCachePolicy::WriteOnInsertion).with_flush_on_close(false).memory(4).storage()
            .with_io_engine_config(PsyncIoEngineConfig::new())
            .with_engine_config(BlockEngineConfig::new(device).with_admission_filter(filter))
            .build().await.unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use foyer::HybridCacheBuilder;
    use crate::client::hybrid_cache_ext::test_utils::disk_cache;

    const CHUNK: usize = 4 * 1024 * 1024;

    fn chunks(prefix: &str, count: usize) -> Vec<(String, Bytes)> {
        (0..count).map(|i| (format!("{prefix}{i}"), Bytes::from(vec![i as u8; CHUNK]))).collect()
    }

    async fn count_on_disk(cache: &HybridCache<String, Vec<u8>>, entries: &[(String, Bytes)]) -> usize {
        let mut count = 0;
        for entry in entries {
            count += is_on_disk(cache, entry).await as usize;
        }
        count
    }

    #[tokio::test]
    async fn test_large_write_is_on_disk_and_survives_a_restart() {
        let directory = tempfile::tempdir().unwrap();
        let entries = chunks("a", 15);
        let cache = disk_cache(directory.path(), 256, false).await;
        cache.insert_reliably(entries.clone()).await.unwrap();
        assert_eq!(count_on_disk(&cache, &entries).await, 15);
        cache.close().await.unwrap();

        let reopened = disk_cache(directory.path(), 256, false).await;
        assert_eq!(count_on_disk(&reopened, &entries).await, 15);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_writes_at_the_same_time_are_all_on_disk() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Arc::new(disk_cache(directory.path(), 512, false).await);
        // as when chunks are read from the network meanwhile
        let is_done = Arc::new(AtomicBool::new(false));
        let reads = tokio::spawn({
            let (cache, is_done) = (cache.clone(), is_done.clone());
            async move {
                for i in 0.. {
                    if is_done.load(Ordering::Relaxed) || i == 40 { break; }
                    cache.insert_unverified(format!("read{i}"), vec![1; CHUNK]);
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        });
        let mut writes: Vec<_> = ["a", "b", "c"].map(|prefix| chunks(prefix, 8)).into_iter().collect();
        writes.push(vec![("small".to_string(), Bytes::from_static(b"small"))]);
        let tasks: Vec<_> = writes.iter().cloned().map(|entries| {
            let cache = cache.clone();
            tokio::spawn(async move { cache.insert_reliably(entries).await })
        }).collect();
        for task in tasks {
            task.await.unwrap().unwrap();
        }
        is_done.store(true, Ordering::Relaxed);
        reads.await.unwrap();
        for entries in &writes {
            assert_eq!(count_on_disk(&cache, entries).await, entries.len());
        }
    }

    #[tokio::test]
    async fn test_write_that_does_not_fit_on_disk_fails() {
        let directory = tempfile::tempdir().unwrap();
        let cache = disk_cache(directory.path(), 64, false).await;
        let error = cache.insert_reliably(chunks("a", 20)).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::StorageFull, "{}", error);
        // later writes aren't affected
        cache.insert_reliably(chunks("b", 2)).await.unwrap();
    }

    #[tokio::test]
    async fn test_write_that_the_disk_refuses_fails() {
        let directory = tempfile::tempdir().unwrap();
        let cache = disk_cache(directory.path(), 64, true).await;
        assert!(cache.insert_reliably(vec![("a".to_string(), Bytes::from_static(b"a"))]).await.is_err());
    }

    #[tokio::test]
    async fn test_older_value_on_disk_is_not_taken_for_the_new_one() {
        let directory = tempfile::tempdir().unwrap();
        let cache = disk_cache(directory.path(), 64, false).await;
        let [old, new] = ["old", "new"].map(|value| ("key".to_string(), Bytes::from(value)));
        cache.insert_reliably(vec![old.clone()]).await.unwrap();
        assert!(is_on_disk(&cache, &old).await && !is_on_disk(&cache, &new).await);
        cache.insert_reliably(vec![new.clone()]).await.unwrap();
        assert!(is_on_disk(&cache, &new).await);
    }

    #[tokio::test]
    async fn test_write_without_a_disk_cache_is_kept_in_memory() {
        let cache = HybridCacheBuilder::new().memory(16).storage().build().await.unwrap();
        cache.insert_reliably(vec![("a".to_string(), Bytes::from_static(b"a"))]).await.unwrap();
        assert_eq!(cache.get("a").await.unwrap().unwrap().value(), b"a");
    }

    #[tokio::test(start_paused = true)]
    async fn test_network_write_does_not_wait_long_for_the_disk() {
        let directory = tempfile::tempdir().unwrap();
        let cache = disk_cache(directory.path(), 64, false).await;
        // as when the write before it is stuck
        let _turn = DISK_WRITES.lock().await;
        let entry = ("key".to_string(), Bytes::from_static(b"new"));
        assert!(!cache.insert_accepted(vec![entry], &StoreType::Network).await.unwrap());
        assert_eq!(cache.get("key").await.unwrap().unwrap().value(), b"new");
    }

    #[test]
    fn test_batches_fit_in_the_buffer_of_foyer() {
        let sizes = |entries: &[(String, Bytes)]| batches(entries).iter().map(|batch| batch.len()).collect::<Vec<_>>();
        assert_eq!(sizes(&[]), Vec::<usize>::new());
        assert_eq!(sizes(&chunks("a", 5)), [2, 2, 1]);
        assert_eq!(sizes(&[("a".to_string(), Bytes::from(vec![0; 3 * CHUNK])), ("b".to_string(), Bytes::new())]), [1, 1]);
        // small entries take up whole pages
        let small: Vec<_> = (0..3000).map(|i| (i.to_string(), Bytes::from_static(b"a"))).collect();
        assert_eq!(sizes(&small), [1152, 1152, 696]);
    }
}
