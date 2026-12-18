use std::fs;
use std::io::ErrorKind;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use actix_web::web::Data;
use async_job::{Job, Schedule};
use async_trait::async_trait;
use foyer::HybridCache;
use crate::config::anttp_config::AntTpConfig;
use tokio::sync::mpsc::error::TrySendError;
use crate::error::{CheckError, CreateError, GetError, UpdateError};
use mockall::mock;
use crate::client::client_harness::ClientHarness;
use crate::client::command::Command;
use crate::client::command::queue::CommandQueue;
use crate::client::write_queue::queue_store::QueueStore;

#[derive(Clone)]
pub struct CachingClient {
    pub client_harness: Data<tokio::sync::Mutex<ClientHarness>>,
    pub ant_tp_config: AntTpConfig,
    pub hybrid_cache: Data<HybridCache<String, Vec<u8>>>,
    pub command_queue: Data<CommandQueue>,
    pub queue_store: Arc<QueueStore>,
}

mock! {
    pub CachingClient {
        pub fn new(client_harness: Data<tokio::sync::Mutex<ClientHarness>>, ant_tp_config: AntTpConfig,
                   hybrid_cache: Data<HybridCache<String, Vec<u8>>>, command_queue: Data<CommandQueue>,
                   queue_store: Arc<QueueStore>) -> Self;
        pub async fn send_create_command(&self, command: Box<dyn Command>) -> Result<u128, CreateError>;
        pub async fn send_update_command(&self, command: Box<dyn Command>) -> Result<u128, UpdateError>;
        pub async fn send_get_command(&self, command: Box<dyn Command>) -> Result<(), GetError>;
        pub async fn send_check_command(&self, command: Box<dyn Command>) -> Result<(), CheckError>;
        pub fn get_hybrid_cache(&self) -> &Data<HybridCache<String, Vec<u8>>>;
        pub fn get_client_harness(&self) -> &Data<tokio::sync::Mutex<ClientHarness>>;
        pub fn get_ant_tp_config(&self) -> &AntTpConfig;
        pub fn get_queue_store(&self) -> &Arc<QueueStore>;
    }
    impl Clone for CachingClient {
        fn clone(&self) -> Self;
    }
    #[async_trait]
    impl Job for CachingClient {
        fn schedule(&self) -> Option<Schedule>;
        async fn handle(&mut self);
    }
 }


#[cfg(not(test))]
#[async_trait]
impl Job for CachingClient {
    fn schedule(&self) -> Option<Schedule> {
        Some("1/10 * * * * *".parse().unwrap())
    }
    async fn handle(&mut self) {
        // release the harness lock before shutting down, so requests aren't held up meanwhile
        let idle_client = self.client_harness.get_ref().lock().await.try_sleep();
        if let Some(client) = idle_client {
            crate::client::client_harness::shut_down(client).await;
        }
    }
}

/// Why a command was not queued.
enum QueueError {
    Save(std::io::Error),
    Full(String),
    Stopped(String),
}

impl From<QueueError> for CreateError {
    fn from(value: QueueError) -> Self {
        match value {
            QueueError::Save(e) => match e.kind() {
                ErrorKind::QuotaExceeded => Self::QueueFull(e.to_string()),
                ErrorKind::FileTooLarge => Self::TooLarge(e.to_string()),
                _ => Self::TemporaryStorage(format!("cannot save the queued write: {}", e)),
            },
            QueueError::Full(reason) => Self::QueueFull(reason),
            QueueError::Stopped(e) => Self::Command(e),
        }
    }
}

impl From<QueueError> for UpdateError {
    fn from(value: QueueError) -> Self {
        match value {
            QueueError::Save(e) => Self::TemporaryStorage(format!("cannot save the queued write: {}", e)),
            QueueError::Full(reason) => Self::QueueFull(reason),
            QueueError::Stopped(e) => Self::Command(e),
        }
    }
}

impl CachingClient {

    pub fn new(client_harness: Data<tokio::sync::Mutex<ClientHarness>>, ant_tp_config: AntTpConfig,
               hybrid_cache: Data<HybridCache<String, Vec<u8>>>, command_queue: Data<CommandQueue>,
               queue_store: Arc<QueueStore>) -> Self {
        let cache_dir = ant_tp_config.clone().map_cache_directory;
        CachingClient::create_tmp_dir(cache_dir.clone());

        Self {
            client_harness, ant_tp_config, hybrid_cache, command_queue, queue_store
        }
    }

    pub fn get_hybrid_cache(&self) -> &Data<HybridCache<String, Vec<u8>>> {
        &self.hybrid_cache
    }

    pub fn get_client_harness(&self) -> &Data<tokio::sync::Mutex<ClientHarness>> {
        &self.client_harness
    }

    pub fn get_ant_tp_config(&self) -> &AntTpConfig {
        &self.ant_tp_config
    }

    /// Where queued writes are kept on disk until they finish.
    pub fn get_queue_store(&self) -> &Arc<QueueStore> {
        &self.queue_store
    }

    fn create_tmp_dir(cache_dir: String) {
        if !fs::exists(cache_dir.clone()).unwrap() {
            fs::create_dir_all(cache_dir.clone()).unwrap_or_default()
        }
    }

    /// Saves a command to disk and queues it, and returns its ID. Either both happen or neither
    /// does, even if the caller goes away meanwhile (e.g. the client disconnects).
    async fn save_and_queue(&self, command: Box<dyn Command>) -> Result<u128, QueueError> {
        // waits for room first, so that nothing is saved if the caller gives up
        let slot = if self.queue_store.resuming.load(Ordering::Relaxed) {
            // nothing runs until the saved writes can, so there may be no room for a long time
            self.command_queue.try_reserve().map_err(|e| match e {
                TrySendError::Full(_) => QueueError::Full("earlier writes are waiting to be resumed, e.g. for the network".to_string()),
                TrySendError::Closed(_) => QueueError::Stopped("command queue has stopped".to_string()),
            })?
        } else {
            self.command_queue.reserve().await.map_err(|e| QueueError::Stopped(e.to_string()))?
        };
        // not cancelled along with the caller
        tokio::spawn(async move {
            let (command, saved) = tokio::task::spawn_blocking(move || {
                let saved = command.save();
                (command, saved)
            }).await.map_err(|e| QueueError::Save(e.into()))?;
            saved.map_err(QueueError::Save)?;
            Ok(slot.send(command))
        }).await.map_err(|e| QueueError::Save(e.into()))?
    }

    /// Saves and queues a command that creates data on the network, and returns its ID.
    pub async fn send_create_command(&self, command: Box<dyn Command>) -> Result<u128, CreateError> {
        Ok(self.save_and_queue(command).await?)
    }

    /// Saves and queues a command that updates data on the network, and returns its ID.
    pub async fn send_update_command(&self, command: Box<dyn Command>) -> Result<u128, UpdateError> {
        Ok(self.save_and_queue(command).await?)
    }

    pub async fn send_get_command(&self, command: Box<dyn Command>) -> Result<(), GetError> {
        self.command_queue.send(command).await?;
        Ok(())
    }

    pub async fn send_check_command(&self, command: Box<dyn Command>) -> Result<(), CheckError> {
        self.command_queue.send(command).await?;
        Ok(())
    }
}

#[cfg(test)]
#[async_trait]
impl Job for CachingClient {
    fn schedule(&self) -> Option<Schedule> {
        Some("1/10 * * * * *".parse().unwrap())
    }
    async fn handle(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use foyer::HybridCacheBuilder;
    use clap::Parser;
    use evmlib::Network::ArbitrumOne;
    use tokio::sync::mpsc;
    use tempfile::tempdir;
    use crate::client::command::registry::CommandRegistry;

    fn command_queue(sender: mpsc::Sender<Box<dyn Command>>) -> Data<CommandQueue> {
        Data::new(CommandQueue::new(sender, Arc::new(CommandRegistry::new(100)), 4))
    }

    async fn create_mock_caching_client() -> (MockCachingClient, mpsc::Receiver<Box<dyn Command>>) {
        let (_tx, rx) = mpsc::channel(100);
        let client = MockCachingClient::default();
        (client, rx)
    }

    #[tokio::test]
    async fn test_new_creates_cache_dir() {
        let temp_dir = tempdir().unwrap();
        let cache_path = temp_dir.path().join("test_cache");
        let cache_dir_str = cache_path.to_str().unwrap().to_string();

        let ant_tp_config = AntTpConfig::parse_from(&[
            "anttp",
            "--map-cache-directory",
            &cache_dir_str
        ]);

        let (tx, _) = mpsc::channel(1);
        let queue_store = Arc::new(QueueStore::open(temp_dir.path().join("queue"), 1024));
        let client_harness = ClientHarness::new(ArbitrumOne, ant_tp_config.clone(), queue_store.clone());
        let hybrid_cache = HybridCacheBuilder::new().memory(1024).storage().build().await.unwrap();

        let ctx = MockCachingClient::new_context();
        ctx.expect()
            .returning(|_client_harness, config, _hybrid_cache, _command_executor, _queue_store| {
                let cache_dir = config.clone().map_cache_directory;
                CachingClient::create_tmp_dir(cache_dir.clone());
                MockCachingClient::default()
            });

        let _client = MockCachingClient::new(
            Data::new(tokio::sync::Mutex::new(client_harness)),
            ant_tp_config,
            Data::new(hybrid_cache),
            command_queue(tx),
            queue_store,
        );

        assert!(cache_path.exists());
    }

    /// Takes a while to save, and counts how often it was.
    struct SlowCommand {
        saves: Arc<std::sync::atomic::AtomicUsize>,
        can_save: bool,
    }

    #[async_trait]
    impl Command for SlowCommand {
        async fn execute(&self, _: &crate::client::command::CommandContext) -> Result<(), crate::client::command::error::CommandError> { Ok(()) }
        fn action_hash(&self) -> Vec<u8> { vec![] }
        fn id(&self) -> u128 { 0 }
        fn save(&self) -> std::io::Result<()> {
            std::thread::sleep(std::time::Duration::from_millis(100));
            self.saves.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.can_save { Ok(()) } else { Err(std::io::Error::other("disk full")) }
        }
    }

    /// A caching client with room for one command.
    async fn caching_client(directory: &tempfile::TempDir) -> (CachingClient, mpsc::Receiver<Box<dyn Command>>) {
        let cache_dir = directory.path().join("cache").to_string_lossy().into_owned();
        let config = AntTpConfig::parse_from(&["anttp", "--map-cache-directory", &cache_dir]);
        let queue_store = Arc::new(QueueStore::open(directory.path().join("queue"), 1024));
        let client_harness = Data::new(tokio::sync::Mutex::new(ClientHarness::new(ArbitrumOne, config.clone(), queue_store.clone())));
        let hybrid_cache = Data::new(HybridCacheBuilder::new().memory(1024).storage().build().await.unwrap());
        let (sender, receiver) = mpsc::channel(1);
        (CachingClient::new(client_harness, config, hybrid_cache, command_queue(sender), queue_store), receiver)
    }

    #[tokio::test]
    async fn test_command_is_saved_and_queued_together_if_the_caller_goes_away() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        use std::time::Duration;
        let directory = tempdir().unwrap();
        let (client, mut receiver) = caching_client(&directory).await;
        let saves = Arc::new(AtomicUsize::new(0));
        let command = || Box::new(SlowCommand { saves: saves.clone(), can_save: true });

        // gives up while saving: the command is still queued
        assert!(tokio::time::timeout(Duration::from_millis(20), client.send_create_command(command())).await.is_err());
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!((saves.load(SeqCst), receiver.len()), (1, 1));

        // gives up while the queue is full: the command is neither saved nor queued
        assert!(tokio::time::timeout(Duration::from_millis(20), client.send_create_command(command())).await.is_err());
        receiver.recv().await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!((saves.load(SeqCst), receiver.len()), (1, 0));
    }

    #[tokio::test]
    async fn test_command_that_cannot_be_saved_is_refused() {
        let directory = tempdir().unwrap();
        let (client, receiver) = caching_client(&directory).await;
        let command = Box::new(SlowCommand { saves: Default::default(), can_save: false });
        assert!(matches!(client.send_create_command(command).await, Err(CreateError::TemporaryStorage(_))));
        assert_eq!(receiver.len(), 0);
    }

    #[tokio::test]
    async fn test_writes_are_refused_rather_than_stuck_while_none_can_run() {
        let directory = tempdir().unwrap();
        let (client, _receiver) = caching_client(&directory).await;
        client.queue_store.resuming.store(true, Ordering::Relaxed);
        let command = || Box::new(SlowCommand { saves: Default::default(), can_save: true });
        client.send_create_command(command()).await.unwrap();
        let refused = std::time::Duration::from_secs(5);
        assert!(matches!(tokio::time::timeout(refused, client.send_create_command(command())).await.unwrap(), Err(CreateError::QueueFull(_))));
        assert!(matches!(tokio::time::timeout(refused, client.send_update_command(command())).await.unwrap(), Err(UpdateError::QueueFull(_))));
    }

    #[test]
    fn test_writes_with_no_room_get_their_own_status() {
        use actix_web::ResponseError;
        let status = |kind| CreateError::from(QueueError::Save(std::io::Error::from(kind))).status_code().as_u16();
        assert_eq!(status(ErrorKind::QuotaExceeded), 503);
        assert_eq!(status(ErrorKind::FileTooLarge), 413);
        assert_eq!(status(ErrorKind::PermissionDenied), 507);
    }

    #[tokio::test]
    async fn test_job_schedule() {
        let (mut client, _rx) = create_mock_caching_client().await;
        client.expect_schedule().returning(|| Some("1/10 * * * * *".parse().unwrap()));
        assert!(client.schedule().is_some());
    }

    #[tokio::test]
    async fn test_job_handle() {
        let (mut client, _rx) = create_mock_caching_client().await;
        client.expect_handle().returning(|| ());
        // This should not panic and should at least lock the harness
        client.handle().await;
    }

    #[tokio::test]
    async fn test_send_commands() {
        let (mut client, _rx) = create_mock_caching_client().await;

        client.expect_send_create_command().returning(|_| Ok(0));
        client.expect_send_update_command().returning(|_| Ok(0));
        client.expect_send_get_command().returning(|_| Ok(()));
        client.expect_send_check_command().returning(|_| Ok(()));

        struct MockCommand;
        #[async_trait]
        impl Command for MockCommand {
            async fn execute(&self, _: &crate::client::command::CommandContext) -> Result<(), crate::client::command::error::CommandError> {
                Ok(())
            }
            fn action_hash(&self) -> Vec<u8> { vec![] }
            fn id(&self) -> u128 { 0 }
        }

        // Test send_create_command
        let res = client.send_create_command(Box::new(MockCommand)).await;
        assert!(res.is_ok());

        // Test send_update_command
        let res = client.send_update_command(Box::new(MockCommand)).await;
        assert!(res.is_ok());

        // Test send_get_command
        let res = client.send_get_command(Box::new(MockCommand)).await;
        assert!(res.is_ok());

        // Test send_check_command
        let res = client.send_check_command(Box::new(MockCommand)).await;
        assert!(res.is_ok());
    }
}