use std::future::Future;

use foyer::{HybridCache, HybridCacheEntry};

/// Reads through the hybrid cache without writing cache hits back to disk.
///
/// With `HybridCachePolicy::WriteOnInsertion`, foyer's `get_or_fetch` (0.22.6) queues a disk
/// write for every entry it returns, including memory and disk hits, not just entries it
/// fetched. Repeated reads of cached data therefore keep rewriting it to the disk cache (#281).
pub trait HybridCacheExt {
    /// Gets the entry for `key`, calling `fetch` and caching its result only on a miss.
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
}
