use std::io;
use std::sync::Arc;
use actix_web::web::Data;
use ant_core::data::{pointer_address, Error, MlDsaPublicKey, MlDsaSecretKey, Pointer, PointerTarget, PointerTargetKind, FINAL_COUNTER};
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

/// Publishes the final state of a pointer, after which it can never change.
///
/// A pointer target hands the address over to that pointer for good (`pointer_sign_transfer`,
/// which requires the recipient to exist and the whole close group to answer). Any other
/// target freezes the pointer at that target.
///
/// Signing happens before payment, so failures while signing are retried (e.g. while the
/// recipient pointer is still replicating). A failed payment is not retried, so a write is
/// never paid for twice; a store that falls short after paying is retried with the same proof.
pub struct FinalizePointerCommand {
    id: u128,
    client_harness: Data<Mutex<ClientHarness>>,
    secret_key: MlDsaSecretKey,
    owner: MlDsaPublicKey,
    target: PointerTarget,
    write: PaidPointerWrite,
}

impl FinalizePointerCommand {
    /// `pointer` is the wanted state, signed from what is known locally. It is saved to disk, and
    /// replaced once the record that follows the network's current state is signed.
    pub fn new(client_harness: Data<Mutex<ClientHarness>>, secret_key: MlDsaSecretKey, pointer: &Pointer, queue_store: Arc<QueueStore>) -> Self {
        let id = rand::random::<u128>();
        let write = PaidPointerWrite::new(id, PointerAction::Finalize, pointer, queue_store);
        Self { id, client_harness, secret_key, owner: pointer.owner().clone(), target: pointer.target(), write }
    }

    fn address_hex(&self) -> String {
        hex::encode(pointer_address(&self.owner))
    }

    fn is_transfer(&self) -> bool {
        self.target.kind() == Some(PointerTargetKind::Pointer)
    }
}

/// Errors raised before payment: retry unless the pointer can never take this state.
fn pre_payment_error(error: Error) -> CommandError {
    match error {
        Error::PointerFinal(_) | Error::PointerForked(_) => CommandError::Unrecoverable(error.to_string()),
        _ => CommandError::Recoverable(error.to_string()),
    }
}

const STRUCT_NAME: &'static str = "FinalizePointerCommand";

#[async_trait]
impl Command for FinalizePointerCommand {
    async fn execute(&self) -> Result<(), CommandError> {
        let client = self.client_harness.get_ref().lock().await.get_client().await
            .map_err(CommandError::before_payment)?;
        let pointer_address_hex = self.address_hex();
        debug!("finalizing pointer at [{}] async", pointer_address_hex);

        // A retry after a paid store fell short reuses the paid record instead of signing again.
        self.write.put(&client, || async {
            if self.is_transfer() {
                client.pointer_sign_transfer(&self.secret_key, &self.owner, self.target.address).await
                    .map_err(pre_payment_error)
            } else {
                let address = pointer_address(&self.owner);
                match client.pointer_get(&address).await.map_err(pre_payment_error)? {
                    Some(current) if current.is_terminal() => {
                        return Err(CommandError::Unrecoverable(format!("pointer [{}] is already final", pointer_address_hex)));
                    }
                    Some(current) => current.finalize(&self.secret_key, self.target),
                    None => Pointer::sign(&self.secret_key, &self.owner, FINAL_COUNTER, self.target),
                }.map_err(|e| CommandError::Unrecoverable(format!("cannot sign final pointer: {}", e)))
            }
        }).await?;
        info!("pointer at address [{}] finalized successfully to target [{}]", pointer_address_hex, hex::encode(self.target.address));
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

    fn may_be_paid(&self) -> bool {
        self.write.may_be_paid()
    }

    fn order(&self) -> u64 {
        self.write.order()
    }

    /// A transfer needs the recipient pointer on the network, so it waits for any write to
    /// the recipient sent before it (e.g. a PNR personal pointer created with its resolver).
    fn depends_on(&self) -> Option<Vec<u8>> {
        self.is_transfer().then(|| self.target.address.to_vec())
    }

    fn needs(&self) -> Option<Vec<u8>> {
        if self.is_transfer() { None } else { self.write.target() }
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
