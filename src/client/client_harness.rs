use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use actix_web::web::Data;
use ant_core::data::{ChunkCache, Client, ClientConfig, Error};
use evmlib::wallet::Wallet;
use futures_util::FutureExt;
use log::{debug, info, warn};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use crate::client::stored_chunks::StoredChunks;
use crate::client::task_group::TaskGroup;
use crate::client::write_queue::chunk_batcher::ChunkBatcher;
use crate::client::write_queue::queue_store::QueueStore;
use crate::config::anttp_config::AntTpConfig;
use crate::config::target_network::TargetNetwork;

pub struct ClientHarness {
    network: TargetNetwork,
    ant_tp_config: AntTpConfig,
    maybe_client: Option<Data<Client>>,
    /// A connection being made. It is a task of its own, as dropping it part way would leave the P2P
    /// node running: if whoever asked for the client goes away, the next one waits for it instead.
    connecting: Option<JoinHandle<Result<Client, Error>>>,
    last_accessed_time: u64,
    chunk_batcher: Option<Arc<ChunkBatcher>>,
    queue_store: Arc<QueueStore>,
    /// Set once AntTP stops, after which it never connects again.
    stopping: CancellationToken,
    stored_chunks: StoredChunks,
}

/// How often to check whether the client is idle.
const IDLE_CHECK_INTERVAL: Duration = Duration::from_secs(10);

/// The longest to wait for the P2P node to shut down.
const SHUT_DOWN_TIMEOUT: Duration = Duration::from_secs(10);

impl ClientHarness {
    pub fn new(network: impl Into<TargetNetwork>, ant_tp_config: AntTpConfig, queue_store: Arc<QueueStore>) -> Self {
        let last_accessed_time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        ClientHarness {
            network: network.into(), ant_tp_config, maybe_client: None, connecting: None, last_accessed_time, chunk_batcher: None, queue_store,
            stopping: CancellationToken::new(), stored_chunks: StoredChunks::disabled(),
        }
    }

    /// Remembers in `stored_chunks` which chunks are on the network, so they are not quoted again.
    pub fn with_stored_chunks(mut self, stored_chunks: StoredChunks) -> Self {
        self.stored_chunks = stored_chunks;
        self
    }

    pub fn stored_chunks(&self) -> &StoredChunks {
        &self.stored_chunks
    }

    /// The batcher gathering chunk writes into batches paid for in one transaction. Started on
    /// first use, as it needs a running tokio runtime.
    pub fn chunk_batcher(&mut self) -> Arc<ChunkBatcher> {
        let batch_size = self.ant_tp_config.chunk_batch_size;
        let queue_store = self.queue_store.clone();
        let stored_chunks = self.stored_chunks.clone();
        self.chunk_batcher.get_or_insert_with(|| Arc::new(ChunkBatcher::start(batch_size, queue_store, stored_chunks))).clone()
    }

    pub async fn get_client(&mut self) -> Result<Data<Client>, Error> {
        self.last_accessed_time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        if self.stopping.is_cancelled() {
            return Err(Self::stopped());
        }
        if self.maybe_client.is_none() {
            let connecting = self.connecting.get_or_insert_with(|| tokio::spawn(Self::connect(self.network.clone(), self.ant_tp_config.clone())));
            // not waited for once AntTP stops, as connecting can take a while: see `disconnect`
            let connected = self.stopping.run_until_cancelled(connecting).await.ok_or_else(Self::stopped)?;
            self.connecting = None;
            let client = connected.map_err(|e| Error::Network(format!("failed to connect: {}", e)))??;
            self.maybe_client = Some(Data::new(client));
        }
        match self.maybe_client.clone() {
            Some(client) => Ok(client),
            None => Err(Error::Network("Client failure".to_string()))
        }
    }

    fn stopped() -> Error {
        Error::Network("AntTP has stopped".to_string())
    }

    /// Cancel this to stop connecting, for good. It can be done while the harness is locked.
    pub fn stopping(&self) -> CancellationToken {
        self.stopping.clone()
    }

    /// If the client has been idle for a period, detaches it from the harness and returns it, so
    /// the caller can shut it down with [`shut_down`] once the harness lock is released.
    pub fn try_sleep(&mut self) -> Option<Data<Client>> {
        let current_time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        if let Some(connected) = self.connecting.as_mut().and_then(FutureExt::now_or_never) {
            // whoever asked for it has gone away
            self.connecting = None;
            self.maybe_client = connected.ok().and_then(Result::ok).map(Data::new);
        }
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

    async fn connect(network: TargetNetwork, ant_tp_config: AntTpConfig) -> Result<Client, Error> {
        let client = match &network.devnet {
            Some(devnet) => Client::connect_multiaddrs(
                &devnet.bootstrap_peers,
                ClientConfig { allow_loopback: devnet.allow_loopback, ..ClientConfig::default() },
            ).await?,
            None => Self::connect_to_public_network().await?,
        }
            .with_chunk_cache(Self::chunk_cache(&ant_tp_config))
            .with_evm_network(network.evm_network.clone());

        // wallet is only needed for paid (write) operations; allow read-only use without a key
        let wallet_private_key = ant_tp_config.wallet_private_key.as_str();
        if wallet_private_key.is_empty() {
            info!("No wallet private key provided. Client is read-only.");
            return Ok(client);
        }
        match Wallet::new_from_private_key(network.evm_network.clone(), wallet_private_key) {
            Ok(wallet) => Ok(client.with_wallet(wallet)),
            Err(e) => Err(Error::Network(format!("failed to load wallet: {}", e))),
        }
    }

    async fn connect_to_public_network() -> Result<Client, Error> {
        let bootstrap_peers = match ant_core::config::load_bootstrap_peers() {
            Ok(Some(bootstrap_peers)) => bootstrap_peers,
            Ok(None) => return Err(Error::Network("failed to find bootstrap peers".to_string())),
            Err(e) => return Err(Error::Network(format!("failed to load bootstrap peers: {}", e))),
        };

        Client::connect(bootstrap_peers.as_slice(), ClientConfig::default()).await
    }

    /// ant-core's own chunk cache, sized by `--ant-core-chunk-cache-size`. The hybrid cache
    /// already caches chunks, so this is kept small to avoid holding chunks in memory twice.
    fn chunk_cache(ant_tp_config: &AntTpConfig) -> ChunkCache {
        ChunkCache::new(ant_tp_config.ant_core_chunk_cache_size)
    }
}

/// Waits until the devnet's peers and payment chain both answer, for up to `timeout`. Connecting
/// succeeds even if no peer answers, so an unreachable devnet would otherwise go unnoticed.
pub async fn check_devnet(client_harness: &Mutex<ClientHarness>, wallet: &Wallet, timeout: Duration) -> Result<(), String> {
    let find_peers = async {
        let client = client_harness.lock().await.get_client().await.map_err(|e| format!("cannot connect to the devnet: {}", e))?;
        while !client.network().health().await.write_ready {
            sleep(Duration::from_millis(500)).await;
        }
        Ok::<(), String>(())
    };
    let find_chain = async {
        wallet.balance_of_tokens().await.map_err(|e| format!("cannot use the devnet's payment chain: {}", e))
    };
    tokio::try_join!(
        async { tokio::time::timeout(timeout, find_peers).await
            .map_err(|_| format!("too few of the devnet's peers answered within {:?}", timeout))? },
        async { tokio::time::timeout(timeout, find_chain).await
            .map_err(|_| format!("the devnet's payment chain did not answer within {:?}", timeout))? },
    )?;
    Ok(())
}

/// Stops the client's P2P node. Dropping the client alone leaves the node running: its background
/// tasks (keep-alives, DHT refreshes) hold it alive until it is stopped, so each reconnect after an
/// idle disconnect would otherwise leave another node, with its connections, behind.
pub async fn shut_down(client: Data<Client>) {
    wait_for_shut_down(tokio::spawn(async move { shut_down_node(&client).await })).await;
}

async fn shut_down_node(client: &Client) {
    match client.network().node().shutdown().await {
        Ok(()) => info!("network node shut down"),
        Err(e) => warn!("failed to shut down network node: {}", e),
    }
}

/// Waits for a node to shut down, but not for too long. It carries on if it takes longer, as it would
/// otherwise be left half running.
async fn wait_for_shut_down(shutting_down: JoinHandle<()>) {
    if tokio::time::timeout(SHUT_DOWN_TIMEOUT, shutting_down).await.is_err() {
        warn!("network node has not shut down within {:?}, and is left to finish", SHUT_DOWN_TIMEOUT);
    }
}

/// Disconnects from the network for good, including from a connection that is still being made.
/// [`ClientHarness::stopping`] must have been cancelled.
pub async fn disconnect(client_harness: &Mutex<ClientHarness>) {
    let (client, connecting) = {
        let mut client_harness = client_harness.lock().await;
        (client_harness.maybe_client.take(), client_harness.connecting.take())
    };
    if let Some(client) = client {
        shut_down(client).await;
    }
    if let Some(connecting) = connecting {
        wait_for_shut_down(tokio::spawn(async move {
            if let Ok(Ok(client)) = connecting.await {
                shut_down_node(&client).await;
            }
        })).await;
    }
}

/// Disconnects from the network whenever the client has been idle for a while, until `tasks` stop.
pub async fn disconnect_when_idle(client_harness: Data<Mutex<ClientHarness>>, tasks: TaskGroup) {
    loop {
        tokio::select! {
            _ = tasks.stopping() => return,
            _ = sleep(IDLE_CHECK_INTERVAL) => {}
        }
        // release the harness lock before shutting down, so requests aren't held up meanwhile
        let idle_client = tokio::select! {
            // the harness is locked for as long as it is connecting, which can take a while
            _ = tasks.stopping() => return,
            mut client_harness = client_harness.lock() => client_harness.try_sleep(),
        };
        if let Some(client) = idle_client {
            shut_down(client).await;
        }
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
    use evmlib::Network;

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
        let cache = ClientHarness::chunk_cache(&harness(&[]).ant_tp_config);
        fill(&cache, 3);
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn test_chunk_cache_uses_configured_size() {
        let cache = ClientHarness::chunk_cache(&harness(&["--ant-core-chunk-cache-size", "2"]).ant_tp_config);
        fill(&cache, 3);
        assert_eq!(cache.len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn test_idle_check_stops_while_the_harness_is_connecting() {
        let harness = Data::new(Mutex::new(harness(&[])));
        let _connecting = harness.lock().await;
        let tasks = TaskGroup::default();
        tasks.spawn_to_end(disconnect_when_idle(harness.clone(), tasks.clone()));
        // long enough for the check to be waiting for the harness
        sleep(IDLE_CHECK_INTERVAL * 2).await;
        tokio::time::timeout(Duration::from_secs(1), tasks.stop()).await.expect("must not wait for the harness");
    }

    #[tokio::test]
    async fn test_stopped_harness_does_not_connect() {
        let mut harness = harness(&[]);
        harness.stopping().cancel();
        let error = harness.get_client().await.err().unwrap();
        assert!(error.to_string().contains("AntTP has stopped"), "{}", error);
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
