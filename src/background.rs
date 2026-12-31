use std::sync::{Arc, Mutex as SyncMutex, OnceLock};
use actix_web::dev::ServerHandle;
use actix_web::web::Data;
use foyer::HybridCache;
use log::{info, warn};
use tokio::sync::{Mutex, OnceCell};
use tokio_util::sync::CancellationToken;
use crate::client::client_harness::{disconnect, ClientHarness};
use crate::client::task_group::TaskGroup;
use crate::client::write_queue::queue_store::QueueStore;

/// How long gRPC calls that are running may take to finish once AntTP is stopping.
#[cfg(not(grpc_disabled))]
pub const GRPC_STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Whether the HTTP server is still starting, listening, or stopping.
#[derive(Default)]
enum HttpState {
    #[default]
    Starting,
    Running(ServerHandle),
    Stopping,
}

/// What an AntTP server runs or holds open besides its HTTP listeners. It is filled in as the server
/// starts, so that whatever was started can be stopped, even if the rest fails to start or is stopped
/// during startup.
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
    /// Tracks whether the HTTP server is starting, running, or stopping.
    http_server: SyncMutex<HttpState>,
    /// Cancelled when `stop_server` asks this server to stop, so startup can end early.
    stopping: CancellationToken,
    /// Cancelled once `run` has finished stopping everything and releasing all resources.
    done: CancellationToken,
    stopped: OnceCell<()>,
}

impl Background {
    /// Whether `stop_server` has asked this server to stop.
    pub fn is_stopping(&self) -> bool {
        self.stopping.is_cancelled()
    }

    /// Token cancelled when `stop_server` asks this server to stop.
    pub fn stopping(&self) -> &CancellationToken {
        &self.stopping
    }

    /// Records the HTTP server handle once it starts listening. Returns `false` if `stop_server`
    /// already asked this server to stop, in which case the caller must stop the HTTP server
    /// itself and not mark it ready.
    pub fn set_running(&self, handle: ServerHandle) -> bool {
        let mut state = self.http_server.lock().unwrap_or_else(|e| e.into_inner());
        match *state {
            HttpState::Starting => {
                *state = HttpState::Running(handle);
                true
            }
            HttpState::Running(_) | HttpState::Stopping => false,
        }
    }

    /// Signals that the server has finished unwinding and stopping all of its resources.
    pub fn mark_done(&self) {
        self.done.cancel();
    }

    /// Asks this server to stop—whether it is still starting or already listening—and waits until
    /// nothing is left running.
    pub async fn request_stop(&self) {
        let handle = {
            let mut state = self.http_server.lock().unwrap_or_else(|e| e.into_inner());
            self.stopping.cancel();
            match std::mem::replace(&mut *state, HttpState::Stopping) {
                HttpState::Running(handle) => Some(handle),
                HttpState::Starting | HttpState::Stopping => None,
            }
        };
        if let Some(handle) = handle {
            // first, so that gRPC takes no more calls while HTTP requests finish
            self.listeners.start_stopping();
            info!("Stopping Actix server gracefully...");
            handle.stop(true).await;
            info!("Actix server stopped");
        }
        self.done.cancelled().await;
    }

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
            disconnect(client_harness).await;
        }
        if let Some(hybrid_cache) = self.hybrid_cache.get() && let Err(e) = hybrid_cache.close().await {
            warn!("failed to close the cache: {}", e);
        }
        info!("Background tasks stopped");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::{App, HttpServer};
    use std::time::Duration;

    #[tokio::test]
    async fn test_request_stop_during_startup_cancels_and_waits_for_done() {
        let background = Arc::new(Background::default());
        assert!(!background.is_stopping());

        let stopper = tokio::spawn({
            let background = background.clone();
            async move { background.request_stop().await }
        });

        tokio::time::timeout(Duration::from_secs(5), background.stopping().cancelled())
            .await
            .expect("stopping token should be cancelled");
        assert!(background.is_stopping());
        assert!(!stopper.is_finished(), "request_stop must wait until mark_done is called");

        background.mark_done();
        tokio::time::timeout(Duration::from_secs(5), stopper)
            .await
            .expect("request_stop should finish after mark_done")
            .unwrap();
    }

    #[actix_web::test]
    async fn test_set_running_rejected_after_request_stop() {
        let background = Arc::new(Background::default());
        let stopper = actix_web::rt::spawn({
            let background = background.clone();
            async move { background.request_stop().await }
        });

        background.stopping().cancelled().await;

        let server = HttpServer::new(|| App::new()).disable_signals().bind("127.0.0.1:0").unwrap().run();
        assert!(!background.set_running(server.handle()), "set_running must fail once stopping");
        let (_, result) = tokio::join!(server.handle().stop(false), server);
        result.unwrap();

        background.mark_done();
        stopper.await.unwrap();
    }

    #[actix_web::test]
    async fn test_request_stop_stops_running_http_server_and_waits_for_done() {
        let background = Arc::new(Background::default());
        let server = HttpServer::new(|| App::new()).disable_signals().bind("127.0.0.1:0").unwrap().run();
        assert!(background.set_running(server.handle()));

        let runner = actix_web::rt::spawn({
            let background = background.clone();
            async move {
                server.await.unwrap();
                background.stop().await;
                background.mark_done();
            }
        });

        tokio::time::timeout(Duration::from_secs(5), background.request_stop())
            .await
            .expect("request_stop should stop running server and wait for cleanup");
        runner.await.unwrap();
    }
}
