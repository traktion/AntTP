use std::io;
use std::sync::Arc;
use actix_web::web::Data;
use ant_core::data::{pointer_address, MlDsaPublicKey, MlDsaSecretKey, Pointer, PointerTarget};
use async_trait::async_trait;
use indexmap::IndexMap;
use log::{debug, info};
use sha2::Digest;
use tokio::sync::Mutex;
use crate::client::client_harness::ClientHarness;
use crate::client::command::error::CommandError;
use crate::client::command::Command;
use crate::client::command::pointer::paid_pointer_write::PaidPointerWrite;
use crate::client::write_queue::queue_store::{PointerAction, QueueStore};

pub struct UpdatePointerCommand {
    id: u128,
    client_harness: Data<Mutex<ClientHarness>>,
    secret_key: MlDsaSecretKey,
    owner: MlDsaPublicKey,
    target: PointerTarget,
    write: PaidPointerWrite,
}

impl UpdatePointerCommand {
    /// `pointer` is the wanted state, signed from what is known locally. It is saved to disk, and
    /// replaced once the record that follows the network's current state is signed.
    pub fn new(client_harness: Data<Mutex<ClientHarness>>, secret_key: MlDsaSecretKey, pointer: &Pointer, queue_store: Arc<QueueStore>) -> Self {
        let id = rand::random::<u128>();
        let write = PaidPointerWrite::new(id, PointerAction::Update, pointer, queue_store);
        Self { id, client_harness, secret_key, owner: pointer.owner().clone(), target: pointer.target(), write }
    }

    fn address_hex(&self) -> String {
        hex::encode(pointer_address(&self.owner))
    }
}

const STRUCT_NAME: &'static str = "UpdatePointerCommand";

#[async_trait]
impl Command for UpdatePointerCommand {
    async fn execute(&self) -> Result<(), CommandError> {
        let client = self.client_harness.get_ref().lock().await.get_client().await
            .map_err(CommandError::before_payment)?;
        let pointer_address_hex = self.address_hex();
        debug!("updating pointer at [{}] async", pointer_address_hex);
        // signing reads the network before anything is paid, so transient failures are retried.
        // A retry after a paid store fell short reuses the paid record instead of signing again.
        self.write.put(&client, || async {
            client.pointer_sign_update(&self.secret_key, &self.owner, self.target).await
                .map_err(CommandError::before_payment)
        }).await?;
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

    fn key(&self) -> Option<Vec<u8>> {
        Some(pointer_address(&self.owner).to_vec())
    }

    fn depends_on(&self) -> Option<Vec<u8>> {
        self.write.target_pointer()
    }

    fn needs(&self) -> Option<Vec<u8>> {
        self.write.target_content()
    }

    fn may_be_paid(&self) -> bool {
        self.write.may_be_paid()
    }

    fn order(&self) -> u64 {
        self.write.order()
    }

    fn save(&self) -> io::Result<()> {
        self.write.save()
    }

    fn finished(&self, error: Option<&CommandError>) {
        self.write.finished(error);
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
