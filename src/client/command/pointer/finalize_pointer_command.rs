use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};
use actix_web::web::Data;
use ant_core::data::{pointer_address, Client, Error, MlDsaPublicKey, MlDsaSecretKey, Pointer, PointerTarget, PointerTargetKind, FINAL_COUNTER};
use async_trait::async_trait;
use log::{debug, info};
use sha2::Digest;
use tokio::sync::Mutex;
use tokio::time::sleep;
use crate::client::client_harness::ClientHarness;
use crate::client::command::error::CommandError;
use crate::client::command::{Command, CommandContext, CommandLane};
use crate::client::command::command_details::{CommandPayload, Stage};
use crate::client::command::pointer::paid_pointer_write::PaidPointerWrite;
use crate::client::command::pointer::resume_pointer_command::{check_recipient, check_state};
use crate::client::write_queue::queue_store::{PointerAction, QueueStore};

/// Publishes the final state of a pointer, after which it can never change.
///
/// A pointer target hands the address over to that pointer for good (`pointer_sign_transfer`,
/// which requires the recipient to exist and the whole close group to answer). Any other
/// target freezes the pointer at that target.
///
/// If the write that creates the recipient is in the queue of this AntTP, the transfer is signed and
/// paid for along with it, but only stored once the recipient is on the network. A transfer can't be
/// taken back, so the close group is asked whether the pointer is final both before paying,
/// when every peer has to answer, and before storing. If someone else made it final in between, the payment is lost.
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

    fn is_transfer(&self) -> bool {
        self.target.kind() == Some(PointerTargetKind::Pointer)
    }

    /// Whether the recipient is written by a command in the queue, or one that failed and is kept.
    fn recipient_is_queued(&self) -> bool {
        self.is_transfer() && self.write.is_content_pointer_queued(&self.target.address)
    }

    /// Signs the transfer to a pointer that may not exist yet. As the queued write points it to
    /// content, the transfer can't lead back here.
    async fn sign_early(&self, client: &Client) -> Result<Pointer, CommandError> {
        if self.target.address == pointer_address(&self.owner) {
            return Err(CommandError::Unrecoverable("the pointer would be handed over to itself".to_string()));
        }
        let record = Pointer::sign(&self.secret_key, &self.owner, FINAL_COUNTER, self.target)
            .map_err(|e| CommandError::Unrecoverable(format!("cannot sign final pointer: {}", e)))?;
        if check_not_final(client, &record, true).await? {
            return Err(CommandError::Unrecoverable(format!("pointer [{}] is already final", self.address_hex())));
        }
        Ok(record)
    }

    /// Checks that a transfer that is paid for can still be made, and that its recipient is on the
    /// network. The write that creates the recipient is waited for, for as long as it takes.
    async fn check_before_storing(&self, ctx: &CommandContext, client: &Client, record: Pointer) -> Result<(), CommandError> {
        if !self.is_transfer() {
            return Ok(());
        }
        ctx.wait_for_earlier(&self.target.address).await;
        ctx.stage(Stage::Storing);
        let started = Instant::now();
        loop {
            match check_recipient(client, &record.address(), &self.target.address).await {
                // it may still be replicating
                Err(CommandError::Recoverable(_)) if started.elapsed() < RECIPIENT_TIMEOUT => sleep(RECIPIENT_INTERVAL).await,
                outcome => break outcome?,
            }
        }
        // An earlier attempt may have stored it on some peers, in which case it is stored again. Not
        // every peer has to answer, as they all did before it was paid for.
        check_not_final(client, &record, false).await.map(|_| ())
    }

    fn address_hex(&self) -> String {
        hex::encode(pointer_address(&self.owner))
    }
}

/// Asks the whole close group whether the pointer of the final `record` can still take it, and returns
/// whether it already has. Fails if the pointer is final with another target or, if `must_check_all`
/// is set, if a peer did not answer.
async fn check_not_final(client: &Client, record: &Pointer, must_check_all: bool) -> Result<bool, CommandError> {
    let address = record.address();
    let finality = client.pointer_finality(&address).await.map_err(pre_payment_error)?;
    let current = client.pointer_get(&address).await.map_err(pre_payment_error)?;
    check_state(PointerAction::Finalize, record, current.as_ref(), &finality, must_check_all)
}

/// Errors raised before payment: retry unless the pointer can never take this state.
fn pre_payment_error(error: Error) -> CommandError {
    match error {
        Error::PointerFinal(_) | Error::PointerForked(_) => CommandError::Unrecoverable(error.to_string()),
        _ => CommandError::Recoverable(error.to_string()),
    }
}

/// How long to wait for the recipient of a transfer to replicate, on each attempt.
const RECIPIENT_TIMEOUT: Duration = Duration::from_secs(30);
const RECIPIENT_INTERVAL: Duration = Duration::from_secs(1);

const STRUCT_NAME: &'static str = "FinalizePointerCommand";

#[async_trait]
impl Command for FinalizePointerCommand {
    async fn execute(&self, ctx: &CommandContext) -> Result<(), CommandError> {
        let client = self.client_harness.get_ref().lock().await.get_client().await
            .map_err(CommandError::before_payment)?;
        let pointer_address_hex = self.address_hex();
        debug!("finalizing pointer at [{}] async", pointer_address_hex);

        // A retry after a paid store fell short reuses the paid record instead of signing again.
        self.write.put_checked(ctx, &client, || async {
            if self.recipient_is_queued() && ctx.is_earlier_pending(&self.target.address) {
                self.sign_early(&client).await
            } else if self.is_transfer() {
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
        }, |record| self.check_before_storing(ctx, &client, record)).await?;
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

    /// A transfer needs the recipient pointer on the network, so it waits for any write to the
    /// recipient sent before it, unless it can be paid for along with that write (e.g. a PNR
    /// personal pointer created with its resolver).
    fn depends_on(&self) -> Vec<Vec<u8>> {
        if self.is_transfer() && !self.recipient_is_queued() {
            vec![self.target.address.to_vec()]
        } else {
            vec![]
        }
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
