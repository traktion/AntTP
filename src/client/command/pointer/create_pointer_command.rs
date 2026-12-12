use actix_web::web::Data;
use ant_core::data::{pointer_address, MlDsaPublicKey, MlDsaSecretKey, PointerTarget};
use async_trait::async_trait;
use indexmap::IndexMap;
use log::{debug, info};
use sha2::Digest;
use tokio::sync::Mutex;
use crate::client::client_harness::ClientHarness;
use crate::client::command::error::CommandError;
use crate::client::command::{Command, CommandLane};
use crate::client::command::pointer::paid_pointer_write::PaidPointerWrite;

pub struct CreatePointerCommand {
    id: u128,
    client_harness: Data<Mutex<ClientHarness>>,
    secret_key: MlDsaSecretKey,
    owner: MlDsaPublicKey,
    target: PointerTarget,
    write: PaidPointerWrite,
}

impl CreatePointerCommand {
    pub fn new(client_harness: Data<Mutex<ClientHarness>>, secret_key: MlDsaSecretKey, owner: MlDsaPublicKey, target: PointerTarget) -> Self {
        let id = rand::random::<u128>();
        Self { id, client_harness, secret_key, owner, target, write: PaidPointerWrite::new() }
    }

    fn address_hex(&self) -> String {
        hex::encode(pointer_address(&self.owner))
    }
}

const STRUCT_NAME: &'static str = "CreatePointerCommand";

#[async_trait]
impl Command for CreatePointerCommand {
    async fn execute(&self) -> Result<(), CommandError> {
        let client = self.client_harness.get_ref().lock().await.get_client().await
            .map_err(CommandError::before_payment)?;
        let pointer_address_hex = self.address_hex();
        debug!("creating pointer at [{}] async", pointer_address_hex);
        // signing reads the network before anything is paid, so transient failures are retried.
        // A retry after a paid store fell short reuses the paid record instead of signing again.
        self.write.put(&client, || async {
            client.pointer_sign_create(&self.secret_key, &self.owner, self.target).await
                .map_err(CommandError::before_payment)
        }).await?;
        info!("pointer at address [{}] created successfully", pointer_address_hex);
        Ok(())
    }

    fn action_hash(&self) -> Vec<u8> {
        let mut hasher = sha2::Sha256::new();
        hasher.update(STRUCT_NAME);
        hasher.update(self.address_hex());
        hasher.update(self.target.to_bytes());
        hasher.finalize().to_ascii_lowercase()
    }

    fn id(&self) -> u128 {
        self.id
    }

    fn lane(&self) -> CommandLane {
        CommandLane::Keyed(pointer_address(&self.owner).to_vec())
    }

    fn name(&self) -> String {
        STRUCT_NAME.to_string()
    }

    fn properties(&self) -> IndexMap<String, String> {
        let mut properties = IndexMap::new();
        properties.insert("address".to_string(), self.address_hex());
        properties.insert("target".to_string(), hex::encode(self.target.address));
        properties
    }
}
