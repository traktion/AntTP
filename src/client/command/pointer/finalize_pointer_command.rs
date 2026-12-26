use std::io;
use std::sync::Arc;
use actix_web::web::Data;
use ant_core::data::{pointer_address, MlDsaPublicKey, MlDsaSecretKey, Pointer, PointerTarget, FINAL_COUNTER};
use async_trait::async_trait;
use log::{debug, info};
use sha2::Digest;
use tokio::sync::Mutex;
use crate::client::client_harness::ClientHarness;
use crate::client::command::error::CommandError;
use crate::client::command::{Command, CommandContext, CommandLane};
use crate::client::command::command_details::CommandPayload;
use crate::client::command::pointer::paid_pointer_write::PaidPointerWrite;
use crate::client::command::pointer::resume_pointer_command::is_stored;
use crate::client::write_queue::queue_store::{PointerAction, QueueStore};

/// Publishes the final state of a pointer, after which it can never change.
///
/// A pointer target hands the address over to that pointer for good. Any other target freezes the
/// pointer at that target.
///
/// A transfer can be paid for along with the write that creates its recipient, but is only stored
/// once the recipient is on the network (see [`PaidPointerWrite::put`]). As it can't be taken back,
/// the close group is asked whether the pointer is final both before paying, when every peer has to
/// answer, and before storing. If someone else made it final in between, the payment is lost.
///
/// Signing happens before payment, so failures while signing are retried. A failed payment is not
/// retried, so a write is never paid for twice; a store that falls short after paying is retried
/// with the same proof.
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
}

const STRUCT_NAME: &'static str = "FinalizePointerCommand";

#[async_trait]
impl Command for FinalizePointerCommand {
    async fn execute(&self, ctx: &CommandContext) -> Result<(), CommandError> {
        let client = self.client_harness.get_ref().lock().await.get_client().await
            .map_err(CommandError::before_payment)?;
        let pointer_address_hex = self.address_hex();
        debug!("finalizing pointer at [{}] async", pointer_address_hex);

        // A retry after a paid store fell short reuses the paid record instead of signing again.
        self.write.put(ctx, &client, || async {
            let record = Pointer::sign(&self.secret_key, &self.owner, FINAL_COUNTER, self.target)
                .map_err(|e| CommandError::Unrecoverable(format!("cannot sign final pointer: {}", e)))?;
            if is_stored(&client, PointerAction::Finalize, &record, record.transferred_to().is_some()).await? {
                return Err(CommandError::Unrecoverable(format!("pointer [{}] is already final", pointer_address_hex)));
            }
            Ok(record)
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

    fn lane(&self) -> CommandLane {
        CommandLane::Keyed(pointer_address(&self.owner).to_vec())
    }

    fn save(&self) -> io::Result<()> {
        self.write.save()
    }

    fn may_be_paid(&self) -> bool {
        self.write.may_be_paid()
    }

    fn finished(&self, error: Option<&CommandError>) {
        self.write.finished(error);
    }

    fn name(&self) -> String {
        STRUCT_NAME.to_string()
    }

    fn payload(&self) -> CommandPayload {
        CommandPayload {
            address: Some(self.address_hex()),
            target: Some(hex::encode(self.target.address)),
            ..Default::default()
        }
    }
}
