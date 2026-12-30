use std::sync::{Arc, OnceLock};
use std::time::Duration;
use actix_web::dev::ServerHandle;
use actix_web::web::Data;
use foyer::HybridCache;
use log::{info, warn};
use tokio::sync::{Mutex, OnceCell};
use tokio_util::sync::CancellationToken;
use crate::client::client_harness::{shut_down, ClientHarness};
use crate::client::task_group::TaskGroup;
use crate::client::write_queue::queue_store::QueueStore;

/// How long gRPC calls that are running may take to finish once AntTP is stopping.
#[cfg(not(grpc_disabled))]
pub const GRPC_STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// What an AntTP server runs or holds open besides its HTTP listeners. It is filled in as the server
/// starts, so that whatever was started can be stopped, even if the rest fails to start.
#[derive(Default)]
pub struct Background {
    /// The private admin API, if it has a port.
    pub admin_server: OnceLock<ServerHandle>,
    /// The gRPC server.
    pub listeners: TaskGroup,
    /// The command executor and the idle disconnect.
    pub commands: TaskGroup,
    pub queue_store: OnceLock<Arc<QueueStore>>,
    /// The network client, and what to cancel to stop it from connecting.
    pub network: OnceLock<(Data<Mutex<ClientHarness>>, CancellationToken)>,
    pub hybrid_cache: OnceLock<Data<HybridCache<String, Vec<u8>>>>,
    stopped: OnceCell<()>,
}

impl Background {
    /// Stops everything, and releases the queue and cache directories, so that another server can use
    /// them. Network writes that have not finished stay in the queue directory, and are resumed by
    /// the next start. Returns once this is done, even if it was called elsewhere.
    pub async fn stop(&self) {
        self.stopped.get_or_init(|| self.stop_all()).await;
    }

    async fn stop_all(&self) {
        if let Some(admin_server) = self.admin_server.get() {
            // changes are saved in one step, so the only requests this cuts short are lookups, and those that
            // wait for a change to the contacts
            admin_server.stop(false).await;
        }
        self.listeners.stop().await;
        // commands go before the tasks they wait for, or they would take those stopping for a failure
        self.commands.stop().await;
        if let Some(queue_store) = self.queue_store.get() {
            queue_store.stop().await;
        }
        if let Some((client_harness, stopping)) = self.network.get() {
            // first, as the harness is locked for as long as it is connecting
            stopping.cancel();
            let client = client_harness.lock().await.take_client();
            if let Some(client) = client {
                shut_down(client).await;
            }
        }
        if let Some(hybrid_cache) = self.hybrid_cache.get() && let Err(e) = hybrid_cache.close().await {
            warn!("failed to close the cache: {}", e);
        }
        info!("Background tasks stopped");
    }
}
