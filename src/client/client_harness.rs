use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use actix_web::web::Data;
use ant_core::data::{ChunkCache, Client, ClientConfig, Error};
use evmlib::Network;
use evmlib::wallet::Wallet;
use log::{debug, info, warn};
use crate::client::write_queue::chunk_batcher::ChunkBatcher;
use crate::client::write_queue::queue_store::QueueStore;
use crate::config::anttp_config::AntTpConfig;

pub struct ClientHarness {
    network: Network,
    ant_tp_config: AntTpConfig,
    maybe_client: Option<Data<Client>>,
    last_accessed_time: u64,
    chunk_batcher: Option<Arc<ChunkBatcher>>,
    queue_store: Arc<QueueStore>,
}

impl ClientHarness {
    pub fn new(network: Network, ant_tp_config: AntTpConfig, queue_store: Arc<QueueStore>) -> Self {
        let last_accessed_time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        ClientHarness { network, ant_tp_config, maybe_client: None, last_accessed_time, chunk_batcher: None, queue_store }
    }

    /// The batcher gathering chunk writes into batches paid for in one transaction. Started on
    /// first use, as it needs a running tokio runtime.
    pub fn chunk_batcher(&mut self) -> Arc<ChunkBatcher> {
        let batch_size = self.ant_tp_config.chunk_batch_size;
        let queue_store = self.queue_store.clone();
        self.chunk_batcher.get_or_insert_with(|| Arc::new(ChunkBatcher::start(batch_size, queue_store))).clone()
    }

    pub async fn get_client(&mut self) -> Result<Data<Client>, Error> {
        self.last_accessed_time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        if self.maybe_client.is_none() {
            self.maybe_client = Some(Data::new(self.init_client().await?));
        }
        match self.maybe_client.clone() {
            Some(client) => Ok(client),
            None => Err(Error::Network("Client failure".to_string()))
        }
    }

    /// If the client has been idle for a period, detaches it from the harness and returns it, so
    /// the caller can shut it down with [`shut_down`] once the harness lock is released.
    pub fn try_sleep(&mut self) -> Option<Data<Client>> {
        let current_time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        if let Some(client) = &self.maybe_client && in_use(client) {
            // a command or download still holds the client (e.g. a long upload): dropping it here
            // would make the next caller connect afresh, with too few peers known for writes
            debug!("client in use... staying awake");
            self.last_accessed_time = current_time;
        } else if self.maybe_client.is_some() {
            if current_time - self.last_accessed_time > self.ant_tp_config.idle_disconnect {
                info!("idle timeout exceeded... disconnecting from network");
                return self.maybe_client.take();
            } else {
                debug!("staying awake... current_time: {}, last_accessed_time: {}", current_time, self.last_accessed_time);
            }
        }
        None
    }

    async fn init_client(&self) -> Result<Client, Error> {
        let bootstrap_peers = match ant_core::config::load_bootstrap_peers() {
            Ok(Some(bootstrap_peers)) => bootstrap_peers,
            Ok(None) => return Err(Error::Network("failed to find bootstrap peers".to_string())),
            Err(e) => return Err(Error::Network(format!("failed to load bootstrap peers: {}", e))),
        };

        let client = Client::connect(
            bootstrap_peers.as_slice(),
            ClientConfig::default(),
        ).await?
            .with_chunk_cache(self.chunk_cache())
            .with_evm_network(self.network.clone());

        // wallet is only needed for paid (write) operations; allow read-only use without a key
        let wallet_private_key = self.ant_tp_config.wallet_private_key.as_str();
        if wallet_private_key.is_empty() {
            info!("No wallet private key provided. Client is read-only.");
            return Ok(client);
        }
        match Wallet::new_from_private_key(self.network.clone(), wallet_private_key) {
            Ok(wallet) => Ok(client.with_wallet(wallet)),
            Err(e) => Err(Error::Network(format!("failed to load wallet: {}", e))),
        }
    }

    /// ant-core's own chunk cache, sized by `--ant-core-chunk-cache-size`. The hybrid cache
    /// already caches chunks, so this is kept small to avoid holding chunks in memory twice.
    fn chunk_cache(&self) -> ChunkCache {
        ChunkCache::new(self.ant_tp_config.ant_core_chunk_cache_size)
    }
}

/// Stops the client's P2P node. Dropping the client alone leaves the node running: its background
/// tasks (keep-alives, DHT refreshes) hold it alive until it is stopped, so each reconnect after an
/// idle disconnect would otherwise leave another node, with its connections, behind.
pub async fn shut_down(client: Data<Client>) {
    match client.network().node().shutdown().await {
        Ok(()) => info!("network node shut down"),
        Err(e) => warn!("failed to shut down network node: {}", e),
    }
}

/// Whether anything besides the harness holds the client, i.e. it is still being used.
fn in_use<T>(client: &Data<T>) -> bool {
    std::sync::Arc::strong_count(client) > 1
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use clap::Parser;

    fn harness(args: &[&str]) -> ClientHarness {
        let config = AntTpConfig::try_parse_from([&["anttp"], args].concat()).unwrap();
        ClientHarness::new(Network::ArbitrumOne, config, Arc::new(QueueStore::closed("unused")))
    }

    fn fill(cache: &ChunkCache, count: u8) {
        for i in 0..count {
            cache.put([i; 32], Bytes::from_static(b"chunk"));
        }
    }

    #[test]
    fn test_chunk_cache_defaults_to_one_chunk() {
        let cache = harness(&[]).chunk_cache();
        fill(&cache, 3);
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn test_chunk_cache_uses_configured_size() {
        let cache = harness(&["--ant-core-chunk-cache-size", "2"]).chunk_cache();
        fill(&cache, 3);
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn test_in_use_while_held_elsewhere() {
        let client = Data::new(1u8);
        assert!(!in_use(&client));
        let held = client.clone();
        assert!(in_use(&client));
        drop(held);
        assert!(!in_use(&client));
    }
}
