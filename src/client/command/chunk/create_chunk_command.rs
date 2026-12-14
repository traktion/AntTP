use std::io;
use std::sync::{Arc, Mutex as StdMutex};
use actix_web::web::Data;
use ant_core::data::{DataChunk, XorName};
use async_trait::async_trait;
use indexmap::IndexMap;
use log::{debug, info};
use sha2::Digest;
use tokio::sync::Mutex;
use crate::client::client_harness::ClientHarness;
use crate::client::command::Command;
use crate::client::command::error::CommandError;
use crate::client::write_queue::queue_store::{QueueStore, SavedCommand, SavedWrite};

/// Stores a chunk. Its content is only kept on disk while it is queued.
pub struct CreateChunkCommand {
    id: u128,
    client_harness: Data<Mutex<ClientHarness>>,
    address: XorName,
    /// The chunk, until it is saved.
    unsaved: StdMutex<Option<DataChunk>>,
    queue_store: Arc<QueueStore>,
    saved: SavedCommand,
}

impl CreateChunkCommand {
    pub fn new(client_harness: Data<Mutex<ClientHarness>>, chunk: DataChunk, queue_store: Arc<QueueStore>) -> Self {
        let id = rand::random::<u128>();
        let saved = SavedCommand::new(id, SavedWrite::Chunk { address: chunk.address });
        Self { id, client_harness, address: chunk.address, unsaved: StdMutex::new(Some(chunk)), queue_store, saved }
    }

    /// Carries on with a write saved by an earlier run.
    pub fn resume(id: u128, client_harness: Data<Mutex<ClientHarness>>, address: XorName, saved: SavedCommand, queue_store: Arc<QueueStore>) -> Self {
        Self { id, client_harness, address, unsaved: StdMutex::new(None), queue_store, saved }
    }
}

const STRUCT_NAME: &'static str = "CreateChunkCommand";

#[async_trait]
impl Command for CreateChunkCommand {    
    async fn execute(&self) -> Result<(), CommandError> {
        let (client, batcher) = {
            let mut client_harness = self.client_harness.get_ref().lock().await;
            let client = client_harness.get_client().await.map_err(CommandError::before_payment)?;
            (client, client_harness.chunk_batcher())
        };
        let chunk_address_hex = hex::encode(self.address);
        debug!("creating chunk with address [{}] on network", chunk_address_hex);
        // the chunk joins the next batch, paid for in one transaction; only a chunk that nothing
        // was paid for is sent again, so the chunk is never paid for twice
        batcher.put(client, self.address).await?;
        info!("chunk at address [{}] created successfully", chunk_address_hex);
        Ok(())
    }

    fn action_hash(&self) -> Vec<u8> {
        let mut hasher = sha2::Sha256::new();
        hasher.update(STRUCT_NAME);
        hasher.update(hex::encode(self.address));
        hasher.finalize().to_ascii_lowercase()
    }

    fn id(&self) -> u128 {
        self.id
    }

    /// Chunks are content-addressed, so they need no order: they run at once, which lets the
    /// batcher gather them.
    fn key(&self) -> Option<Vec<u8>> {
        None
    }

    fn stores(&self) -> Option<Vec<u8>> {
        Some(self.address.to_vec())
    }

    fn chunk_count(&self) -> usize {
        1
    }

    fn may_be_paid(&self) -> bool {
        self.queue_store.unfinished.get(&self.address).is_some()
    }

    fn order(&self) -> u64 {
        self.saved.order
    }

    fn save(&self) -> io::Result<()> {
        let chunk = self.unsaved.lock().unwrap().take();
        self.queue_store.add_command(&self.saved, chunk.as_slice())
    }

    fn finished(&self, error: Option<&CommandError>) {
        // an unresolved write stays on disk, along with the batch that paid for it. The last error may
        // not tell, e.g. if the network could not be reached after a restart.
        let unresolved = matches!(error, Some(CommandError::Unresolved(_))) || self.queue_store.unfinished.get(&self.address).is_some();
        match error {
            None => self.queue_store.complete_command(&self.saved),
            Some(_) if unresolved => self.queue_store.keep_command(&self.saved),
            Some(_) => self.queue_store.remove_command(&self.saved),
        }
    }

    fn name(&self) -> String {
        STRUCT_NAME.to_string()
    }

    fn properties(&self) -> IndexMap<String, String> {
        let mut properties = IndexMap::new();
        properties.insert("chunk_address".to_string(), hex::encode(self.address));
        properties
    }
}