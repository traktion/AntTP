use actix_web::web::Data;
use ant_core::data::{pointer_address, MlDsaPublicKey, MlDsaSecretKey, PointerTarget};
use async_trait::async_trait;
use indexmap::IndexMap;
use log::{debug, info};
use sha2::Digest;
use tokio::sync::Mutex;
use crate::client::client_harness::ClientHarness;
use crate::client::command::error::CommandError;
use crate::client::command::Command;

pub struct UpdatePointerCommand {
    id: u128,
    client_harness: Data<Mutex<ClientHarness>>,
    secret_key: MlDsaSecretKey,
    owner: MlDsaPublicKey,
    target: PointerTarget,
}

impl UpdatePointerCommand {
    pub fn new(client_harness: Data<Mutex<ClientHarness>>, secret_key: MlDsaSecretKey, owner: MlDsaPublicKey, target: PointerTarget) -> Self {
        let id = rand::random::<u128>();
        Self { id, client_harness, secret_key, owner, target }
    }

    fn address_hex(&self) -> String {
        hex::encode(pointer_address(&self.owner))
    }
}

const STRUCT_NAME: &'static str = "UpdatePointerCommand";

#[async_trait]
impl Command for UpdatePointerCommand {
    async fn execute(&self) -> Result<(), CommandError> {
        let client = self.client_harness.get_ref().lock().await.get_client().await?;
        let pointer_address_hex = self.address_hex();
        debug!("updating pointer at [{}] async", pointer_address_hex);
        client.pointer_update(&self.secret_key, &self.owner, self.target).await?;
        info!("pointer at address [{}] updated successfully", pointer_address_hex);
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
