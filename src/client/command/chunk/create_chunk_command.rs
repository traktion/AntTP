use std::io;
use std::sync::Arc;
use actix_web::web::Data;
use ant_core::data::DataChunk;
use async_trait::async_trait;
use indexmap::IndexMap;
use log::{debug, info};
use sha2::Digest;
use tokio::sync::Mutex;
use crate::client::client_harness::ClientHarness;
use crate::client::command::{Command, CommandLane};
use crate::client::command::error::CommandError;
use crate::client::queue_store::{QueueStore, SavedCommand, SavedWrite};

pub struct CreateChunkCommand {
    id: u128,
    client_harness: Data<Mutex<ClientHarness>>,
    chunk: DataChunk,
    queue_store: Arc<QueueStore>,
    saved: SavedCommand,
}

impl CreateChunkCommand {
    pub fn new(client_harness: Data<Mutex<ClientHarness>>, chunk: DataChunk, queue_store: Arc<QueueStore>) -> Self {
        let id = rand::random::<u128>();
        let saved = SavedCommand::new(id, SavedWrite::Chunk { address: chunk.address });
        Self { id, client_harness, chunk, queue_store, saved }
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
        let chunk_address_hex = hex::encode(self.chunk.address);
        debug!("creating chunk with address [{}] on network", chunk_address_hex);
        // the chunk joins the next batch, paid for in one transaction; only a chunk that nothing
        // was paid for is sent again, so the chunk is never paid for twice
        batcher.put(client, self.chunk.clone()).await?;
        info!("chunk at address [{}] created successfully", chunk_address_hex);
        Ok(())
    }

    fn action_hash(&self) -> Vec<u8> {
        let mut hasher = sha2::Sha256::new();
        hasher.update(STRUCT_NAME);
        hasher.update(hex::encode(self.chunk.address));
        hasher.finalize().to_ascii_lowercase()
    }

    fn id(&self) -> u128 {
        self.id
    }

    /// Chunks are content-addressed, so they need no order: they run concurrently, which lets
    /// the batcher gather them.
    fn lane(&self) -> CommandLane {
        CommandLane::Unordered
    }

    fn save(&self) -> io::Result<()> {
        self.queue_store.add_command(&self.saved, std::slice::from_ref(&self.chunk))
    }

    fn finished(&self, error: Option<&CommandError>) {
        // an unresolved write stays on disk, along with the batch that paid for it
        if !matches!(error, Some(CommandError::Unresolved(_))) {
            self.queue_store.remove_command(&self.saved);
        }
    }

    fn name(&self) -> String {
        STRUCT_NAME.to_string()
    }

    fn properties(&self) -> IndexMap<String, String> {
        let mut properties = IndexMap::new();
        properties.insert("chunk_address".to_string(), hex::encode(self.chunk.address));
        properties
    }
}