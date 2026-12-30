use std::time::{Duration, SystemTime, UNIX_EPOCH};
use actix_web::web::Data;
use ant_core::data::XorName;
use evmlib::Network;
use foyer::HybridCache;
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
#[derive(Clone)]
pub struct StoredChunks {
    /// `None` if nothing is remembered.
    hybrid_cache: Option<Data<HybridCache<String, Vec<u8>>>>,
    /// Payments are made on the network that the chunks are on, so this tells networks apart.
    network: String,
    max_age: Duration,
}

impl StoredChunks {
    /// Remembers chunks for `expiry_days`, or not at all if that is 0. Nothing is remembered without a
    /// disk cache either, as each marker would take the place of a chunk in the memory cache.
    pub fn new(hybrid_cache: Data<HybridCache<String, Vec<u8>>>, network: &Network, expiry_days: u64) -> Self {
        Self {
            hybrid_cache: (expiry_days > 0 && hybrid_cache.is_hybrid()).then_some(hybrid_cache),
            network: network.identifier().to_string(),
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

    pub async fn contains(&self, address: &XorName) -> bool {
        let Some(hybrid_cache) = &self.hybrid_cache else { return false };
        let Some(value) = hybrid_cache.get_from_disk(&self.key(address)).await else { return false };
        let Ok(seconds) = <[u8; 8]>::try_from(value.as_slice()) else { return false };
        // a time in the future, from before the clock was put right, could otherwise never expire
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
            .checked_sub(u64::from_be_bytes(seconds))
            .is_some_and(|age| age < self.max_age.as_secs())
    }

    /// Those of `addresses` that are not known to be stored, in the same order.
    pub async fn missing(&self, addresses: Vec<XorName>) -> Vec<XorName> {
        stream::iter(addresses)
            .map(|address| async move { (!self.contains(&address).await).then_some(address) })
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
        let stored = StoredChunks::new(cache.clone(), &Network::ArbitrumOne, 30);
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
        let stored = StoredChunks::new(cache.clone(), &Network::ArbitrumOne, 30);
        stored.add(&A);
        cache.insert_reliably(vec![(hex::encode(A), vec![1].into())]).await.unwrap();
        assert!(stored.contains(&A).await);
    }

    #[tokio::test]
    async fn test_each_network_has_its_own_markers() {
        let directory = tempfile::tempdir().unwrap();
        let cache = cache(&directory).await;
        StoredChunks::new(cache.clone(), &Network::ArbitrumSepoliaTest, 30).add(&A);
        assert!(!StoredChunks::new(cache, &Network::ArbitrumOne, 30).contains(&A).await);
    }

    #[tokio::test]
    async fn test_markers_expire() {
        let directory = tempfile::tempdir().unwrap();
        let stored = StoredChunks::new(cache(&directory).await, &Network::ArbitrumOne, 2);
        let days = |days: u64| Duration::from_secs(days * SECONDS_PER_DAY);
        stored.add_at(&A, SystemTime::now() - days(1));
        stored.add_at(&B, SystemTime::now() - days(2));
        stored.add_at(&C, SystemTime::now() + days(1));
        assert!(stored.contains(&A).await);
        assert!(!stored.contains(&B).await);
        assert!(!stored.contains(&C).await, "a time in the future is not to be trusted");
    }

    #[tokio::test]
    async fn test_nothing_is_remembered_if_turned_off_or_without_a_disk_cache() {
        let directory = tempfile::tempdir().unwrap();
        let cache = cache(&directory).await;
        StoredChunks::new(cache.clone(), &Network::ArbitrumOne, 30).add(&A);
        assert!(!StoredChunks::new(cache, &Network::ArbitrumOne, 0).contains(&A).await);

        let in_memory = Data::new(HybridCacheBuilder::new().memory(4).storage().build().await.unwrap());
        let stored = StoredChunks::new(in_memory.clone(), &Network::ArbitrumOne, 30);
        stored.add(&A);
        assert!(!stored.contains(&A).await);
        assert_eq!(in_memory.memory().usage(), 0);
    }

    #[tokio::test]
    async fn test_a_marker_that_cannot_be_written_means_not_stored() {
        let directory = tempfile::tempdir().unwrap();
        let broken = Data::new(disk_cache(directory.path(), 64, true).await);
        let stored = StoredChunks::new(broken.clone(), &Network::ArbitrumOne, 30);
        stored.add(&A);
        broken.storage().wait().await;
        assert!(!stored.contains(&A).await);
    }
}
