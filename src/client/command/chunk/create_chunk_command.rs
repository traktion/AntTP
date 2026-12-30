use std::io;
use std::sync::{Arc, Mutex as StdMutex};
use actix_web::web::Data;
use ant_core::data::{DataChunk, XorName};
use async_trait::async_trait;
use log::{debug, info};
use sha2::Digest;
use tokio::sync::Mutex;
use crate::client::client_harness::ClientHarness;
use crate::client::command::{Command, CommandContext, CommandLane};
use crate::client::command::command_details::CommandPayload;
use crate::client::command::error::CommandError;
use crate::client::write_queue::queue_store::{QueueStore, SavedCommand, SavedWrite};

/// Stores a chunk. Its content is only kept on disk while it is queued.
pub struct CreateChunkCommand {
    id: u128,
    client_harness: Data<Mutex<ClientHarness>>,
    address: XorName,
    size: u64,
    /// The chunk, until it is saved.
    unsaved: StdMutex<Option<DataChunk>>,
    queue_store: Arc<QueueStore>,
    saved: SavedCommand,
}

impl CreateChunkCommand {
    pub fn new(client_harness: Data<Mutex<ClientHarness>>, chunk: DataChunk, queue_store: Arc<QueueStore>) -> Self {
        let id = rand::random::<u128>();
        let size = chunk.content.len() as u64;
        let saved = SavedCommand::new(id, SavedWrite::Chunk { address: chunk.address, size });
        Self { id, client_harness, address: chunk.address, size, unsaved: StdMutex::new(Some(chunk)), queue_store, saved }
    }

    /// Carries on with a write saved by an earlier run.
    pub fn resume(id: u128, client_harness: Data<Mutex<ClientHarness>>, address: XorName, size: u64, saved: SavedCommand, queue_store: Arc<QueueStore>) -> Self {
        Self { id, client_harness, address, size, unsaved: StdMutex::new(None), queue_store, saved }
    }
}

const STRUCT_NAME: &'static str = "CreateChunkCommand";

#[async_trait]
impl Command for CreateChunkCommand {
    async fn execute(&self, ctx: &CommandContext) -> Result<(), CommandError> {
        ctx.progress(0, 1);
        let batcher = self.client_harness.get_ref().lock().await.chunk_batcher();
        if batcher.to_upload(vec![self.address]).await.is_empty() {
            ctx.progress(1, 1);
            info!("chunk at address [{}] is already on the network", hex::encode(self.address));
            return Ok(());
        }
        let chunk = self.queue_store.load_chunk(self.address).await?;
        let client = self.client_harness.get_ref().lock().await.get_client().await.map_err(CommandError::before_payment)?;
        let chunk_address_hex = hex::encode(self.address);
        debug!("creating chunk with address [{}] on network", chunk_address_hex);
        // the chunk joins the next batch, paid for in one transaction; only a chunk that nothing
        // was paid for is sent again, so the chunk is never paid for twice
        batcher.put(ctx, client, chunk).await?;
        ctx.progress(1, 1);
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

    /// Chunks are content-addressed, so they need no order: they run concurrently, which lets
    /// the batcher gather them.
    fn lane(&self) -> CommandLane {
        CommandLane::Unordered
    }

    fn save(&self) -> io::Result<()> {
        let chunk = self.unsaved.lock().unwrap().take();
        self.queue_store.add_command(&self.saved, chunk.as_slice())
    }

    /// The last error may not tell, e.g. if the network could not be reached after a restart.
    fn may_be_paid(&self) -> bool {
        self.queue_store.unfinished.get(&self.address).is_some()
    }

    fn finished(&self, error: Option<&CommandError>) {
        // an unresolved write stays on disk, along with the batch that paid for it
        let unresolved = matches!(error, Some(CommandError::Unresolved(_))) || self.may_be_paid();
        match error {
            None => self.queue_store.complete_command(&self.saved),
            Some(_) if unresolved => self.queue_store.keep_command(&self.saved),
            Some(_) => self.queue_store.remove_command(&self.saved),
        }
    }

    fn name(&self) -> String {
        STRUCT_NAME.to_string()
    }

    fn payload(&self) -> CommandPayload {
        CommandPayload {
            address: Some(hex::encode(self.address)),
            size: (self.size > 0).then_some(self.size),
            chunks: Some(1),
            ..Default::default()
        }
    }
}