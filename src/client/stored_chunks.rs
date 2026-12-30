use std::time::{Duration, SystemTime, UNIX_EPOCH};
use actix_web::web::Data;
use ant_core::data::XorName;
use foyer::HybridCache;
use log::debug;
use futures_util::{stream, StreamExt};
use crate::client::hybrid_cache_ext::HybridCacheExt;

/// Prefix of the cache keys of the markers
const STORED_CHUNK_CACHE_KEY: &str = "sc";
/// How many markers are read from disk at once.
const CONCURRENT_READS: usize = 32;
const SECONDS_PER_DAY: u64 = 24 * 60 * 60;

/// Remembers which chunks are known to be on the network, so that uploading them again doesn't look
/// them up or quote them (#397).
///
/// Each has a marker in the disk cache, with the time it was confirmed. A cached chunk without one may
/// only be staged (`x-store-type: disk`) or still queued. The cache can lose any entry, so it is chunks
/// on the network that are marked: a lost marker costs a quote, whereas losing the marker of a staged
/// chunk would leave it out of an upload.
///
/// A marker is removed when the network turns out not to have the chunk, so that it can be uploaded again.
#[derive(Clone)]
pub struct StoredChunks {
    /// `None` if nothing is remembered.
    hybrid_cache: Option<Data<HybridCache<String, Vec<u8>>>>,
    /// Tells apart the networks that chunks are on.
    network: String,
    /// No marker is trusted if this is 0.
    max_age: Duration,
}

impl StoredChunks {
    /// Remembers chunks of `network` for `expiry_days`. If that is 0 every chunk is checked, and its marker
    /// removed until the network confirms that it has the chunk. Nothing is remembered without a
    /// disk cache either, as each marker would take the place of a chunk in the memory cache.
    pub fn new(hybrid_cache: Data<HybridCache<String, Vec<u8>>>, network: String, expiry_days: u64) -> Self {
        Self {
            hybrid_cache: hybrid_cache.is_hybrid().then_some(hybrid_cache),
            network,
            max_age: Duration::from_secs(expiry_days.saturating_mul(SECONDS_PER_DAY)),
        }
    }

    /// Remembers nothing, so every chunk is checked on the network.
    pub fn disabled() -> Self {
        Self { hybrid_cache: None, network: String::new(), max_age: Duration::ZERO }
    }

    /// Records that the network has just confirmed that it has the chunk.
    pub fn add(&self, address: &XorName) {
        self.add_at(address, SystemTime::now());
    }

    fn add_at(&self, address: &XorName, confirmed_at: SystemTime) {
        if let Some(hybrid_cache) = &self.hybrid_cache {
            let seconds = confirmed_at.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
            hybrid_cache.insert_on_disk_unverified(self.key(address), seconds.to_be_bytes().to_vec());
        }
    }

    /// Forgets the chunk, as the network does not have it.
    pub fn remove(&self, address: &XorName) {
        if let Some(hybrid_cache) = &self.hybrid_cache {
            hybrid_cache.storage().delete(&self.key(address));
            // foyer brings back what was deleted when it is restarted, but not what was replaced
            self.add_at(address, UNIX_EPOCH);
        }
    }

    pub async fn contains(&self, address: &XorName) -> bool {
        self.confirmed_at(address).await.is_some_and(|confirmed_at| self.is_current(confirmed_at))
    }

    /// When the chunk was confirmed, in seconds since 1970, which is 0 if it was removed since.
    async fn confirmed_at(&self, address: &XorName) -> Option<u64> {
        let value = self.hybrid_cache.as_ref()?.get_from_disk(&self.key(address)).await?;
        <[u8; 8]>::try_from(value.as_slice()).ok().map(u64::from_be_bytes)
    }

    fn is_current(&self, confirmed_at: u64) -> bool {
        // a time in the future, from before the clock was put right, could otherwise never expire
        confirmed_at > 0 && SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
            .checked_sub(confirmed_at)
            .is_some_and(|age| age < self.max_age.as_secs())
    }

    /// Those of `addresses` that are not known to be stored, in the same order. The markers that are too
    /// old are removed, so that they don't count again if the expiry is raised before the chunks are stored.
    pub async fn missing(&self, addresses: Vec<XorName>) -> Vec<XorName> {
        stream::iter(addresses)
            .map(|address| async move {
                match self.confirmed_at(&address).await {
                    Some(confirmed_at) if self.is_current(confirmed_at) => return None,
                    Some(confirmed_at) if confirmed_at > 0 => {
                        debug!("chunk [{}] was confirmed too long ago, so it is checked on the network", hex::encode(address));
                        self.remove(&address);
                    }
                    _ => {}
                }
                Some(address)
            })
            .buffered(CONCURRENT_READS)
            .filter_map(|address| async move { address })
            .collect().await
    }

    fn key(&self, address: &XorName) -> String {
        format!("{}{}-{}", STORED_CHUNK_CACHE_KEY, self.network, hex::encode(address))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use foyer::HybridCacheBuilder;
    use crate::client::hybrid_cache_ext::test_utils::disk_cache;

    const A: XorName = [1; 32];
    const B: XorName = [2; 32];
    const C: XorName = [3; 32];

    async fn cache(directory: &tempfile::TempDir) -> Data<HybridCache<String, Vec<u8>>> {
        Data::new(disk_cache(directory.path(), 64, false).await)
    }

    #[tokio::test]
    async fn test_only_confirmed_chunks_are_stored() {
        let directory = tempfile::tempdir().unwrap();
        let cache = cache(&directory).await;
        let stored = StoredChunks::new(cache.clone(), "one".to_string(), 30);
        // staged, but not on the network
        cache.insert_reliably(vec![(hex::encode(A), vec![1].into())]).await.unwrap();
        stored.add(&B);

        assert!(!stored.contains(&A).await);
        assert!(stored.contains(&B).await);
        assert_eq!(stored.missing(vec![C, B, A]).await, vec![C, A]);
        // still there once it is written
        cache.storage().wait().await;
        assert!(stored.contains(&B).await);
        assert_eq!(cache.memory().usage(), 1, "markers must not take the place of chunks in memory");
    }

    #[tokio::test]
    async fn test_staging_a_stored_chunk_keeps_its_marker() {
        let directory = tempfile::tempdir().unwrap();
        let cache = cache(&directory).await;
        let stored = StoredChunks::new(cache.clone(), "one".to_string(), 30);
        stored.add(&A);
        cache.insert_reliably(vec![(hex::encode(A), vec![1].into())]).await.unwrap();
        assert!(stored.contains(&A).await);
    }

    #[tokio::test]
    async fn test_each_network_has_its_own_markers() {
        let directory = tempfile::tempdir().unwrap();
        let cache = cache(&directory).await;
        StoredChunks::new(cache.clone(), "two".to_string(), 30).add(&A);
        assert!(!StoredChunks::new(cache, "one".to_string(), 30).contains(&A).await);
    }

    #[tokio::test]
    async fn test_markers_expire() {
        let directory = tempfile::tempdir().unwrap();
        let stored = StoredChunks::new(cache(&directory).await, "one".to_string(), 2);
        let days = |days: u64| Duration::from_secs(days * SECONDS_PER_DAY);
        stored.add_at(&A, SystemTime::now() - days(1));
        stored.add_at(&B, SystemTime::now() - days(2));
        stored.add_at(&C, SystemTime::now() + days(1));
        assert!(stored.contains(&A).await);
        assert!(!stored.contains(&B).await);
        assert!(!stored.contains(&C).await, "a time in the future is not to be trusted");
    }

    #[tokio::test]
    async fn test_a_removed_marker_stays_removed_after_a_restart() {
        let directory = tempfile::tempdir().unwrap();
        for removed in [false, true] {
            let cache = cache(&directory).await;
            let stored = StoredChunks::new(cache.clone(), "one".to_string(), 30);
            stored.add(&A);
            stored.add(&B);
            cache.storage().wait().await;
            if removed {
                stored.remove(&A);
                assert!(!stored.contains(&A).await);
            }
            cache.close().await.unwrap();
            drop((stored, cache));

            let reopened = self::cache(&directory).await;
            let stored = StoredChunks::new(reopened.clone(), "one".to_string(), 30);
            assert_eq!(stored.contains(&A).await, !removed);
            assert!(stored.contains(&B).await);
            reopened.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn test_a_removed_chunk_can_be_added_again() {
        let directory = tempfile::tempdir().unwrap();
        // however long markers last
        let stored = StoredChunks::new(cache(&directory).await, "one".to_string(), u64::MAX);
        stored.add(&A);
        stored.remove(&A);
        assert_eq!(stored.missing(vec![A]).await, vec![A]);
        stored.add(&A);
        assert!(stored.missing(vec![A]).await.is_empty());
    }

    #[tokio::test]
    async fn test_checking_every_chunk_leaves_no_old_markers() {
        let directory = tempfile::tempdir().unwrap();
        let cache = cache(&directory).await;
        let stored = StoredChunks::new(cache.clone(), "one".to_string(), 30);
        [A, B, C].iter().for_each(|address| stored.add(address));

        let checking = StoredChunks::new(cache, "one".to_string(), 0);
        assert_eq!(checking.missing(vec![A, B]).await, vec![A, B]);
        // only one of them is stored before the upload fails
        checking.add(&A);
        assert_eq!(checking.missing(vec![A]).await, vec![A], "it is still checked each time");
        checking.add(&A);

        // back to the default: the chunk that was not stored must not be skipped
        assert_eq!(stored.missing(vec![A, B, C]).await, vec![B]);
    }

    #[tokio::test]
    async fn test_nothing_is_remembered_without_a_disk_cache() {
        let in_memory = Data::new(HybridCacheBuilder::new().memory(4).storage().build().await.unwrap());
        let stored = StoredChunks::new(in_memory.clone(), "one".to_string(), 30);
        stored.add(&A);
        assert!(!stored.contains(&A).await);
        assert_eq!(in_memory.memory().usage(), 0);
    }

    #[tokio::test]
    async fn test_a_marker_that_cannot_be_written_means_not_stored() {
        let directory = tempfile::tempdir().unwrap();
        let broken = Data::new(disk_cache(directory.path(), 64, true).await);
        let stored = StoredChunks::new(broken.clone(), "one".to_string(), 30);
        stored.add(&A);
        broken.storage().wait().await;
        assert!(!stored.contains(&A).await);
    }
}
