use actix_web::web::Data;
use ant_core::data::DataChunk;
use async_trait::async_trait;
use indexmap::IndexMap;
use log::{debug, info};
use sha2::Digest;
use tokio::sync::Mutex;
use crate::client::client_harness::ClientHarness;
use crate::client::command::{lock_wallet, Command, CommandLane};
use crate::client::command::error::CommandError;

pub struct CreateChunkCommand {
    id: u128,
    client_harness: Data<Mutex<ClientHarness>>,
    chunk: DataChunk,
}

impl CreateChunkCommand {
    pub fn new(client_harness: Data<Mutex<ClientHarness>>, chunk: DataChunk) -> Self {
        let id = rand::random::<u128>();
        Self { id, client_harness, chunk }
    }
}

const STRUCT_NAME: &'static str = "CreateChunkCommand";

#[async_trait]
impl Command for CreateChunkCommand {    
    async fn execute(&self) -> Result<(), CommandError> {
        let client = self.client_harness.get_ref().lock().await.get_client().await
            .map_err(CommandError::before_payment)?;
        let chunk = &self.chunk.clone();
        let chunk_address_hex = hex::encode(&chunk.address);
        debug!("creating chunk with address [{}] on network", chunk_address_hex);
        // chunk_put quotes, pays and stores in one call, so only refusals raised before paying
        // are retried, and the chunk is never paid for twice
        let _wallet_lock = lock_wallet(&client).await;
        client.chunk_put(chunk.content.clone()).await.map_err(CommandError::from_paid_call)?;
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

    fn lane(&self) -> CommandLane {
        CommandLane::Keyed(self.chunk.address.to_vec())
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