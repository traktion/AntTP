use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;
use ant_core::data::client::batch::paid_proof_has_expired;
use ant_core::data::{Client, Error, Pointer};
use async_trait::async_trait;
use evmlib::wallet::journal::SignedPayment;
use log::{debug, info, warn};
use crate::client::command::CommandContext;
use crate::client::command::command_details::Stage;
use crate::client::command::error::CommandError;
use crate::client::write_queue::payment_journal::{FollowUps, quote_payment, quotes_are_fresh, settle, PaymentChain, PaymentError, PaymentJournal};
use crate::client::write_queue::queue_store::{PointerAction, PointerPayment, QueueStore, SavedCommand, SavedPointer, SavedWrite};

/// Pays for and stores a signed pointer in steps, saving each one to the queue store, so the
/// pointer is never paid for twice:
///
/// 1. sign the record and quote its state (no wallet lock, nothing paid)
/// 2. pay the quote under the wallet lock, following up any payment signed earlier
/// 3. store the pointer with the paid proof (no wallet lock)
///
/// A retry carries on from the step that failed: once a payment is signed, the same record is
/// stored with that payment, without signing or paying again.
pub struct PaidPointerWrite {
    queue_store: Arc<QueueStore>,
    /// Identifies the command on disk. Its write is replaced by `pointer` when saved.
    command: SavedCommand,
    pointer: Mutex<SavedPointer>,
}

impl PaidPointerWrite {
    pub fn new(id: u128, action: PointerAction, pointer: &Pointer, queue_store: Arc<QueueStore>) -> Self {
        let pointer = SavedPointer { action, record: pointer.to_bytes(), payment: None };
        let command = SavedCommand::new(id, SavedWrite::Pointer(pointer.clone()));
        Self { queue_store, command, pointer: Mutex::new(pointer) }
    }

    /// Carries on with a write saved by an earlier run.
    pub fn resume(command: SavedCommand, mut pointer: SavedPointer, queue_store: Arc<QueueStore>) -> Self {
        if pointer.payment.as_ref().is_some_and(|payment| payment.transaction.is_none()) {
            // quoted, but nothing was paid, so start over
            pointer.payment = None;
        }
        Self { queue_store, command, pointer: Mutex::new(pointer) }
    }

    /// Whether a payment was signed for the record, so that it must be stored with that payment.
    pub fn may_be_paid(&self) -> bool {
        self.payment().is_some_and(|payment| payment.transaction.is_some())
    }

    /// Whether the record is paid for, and only has to be stored.
    pub fn is_paid(&self) -> bool {
        self.payment().is_some_and(|payment| payment.proof.is_some())
    }

    /// Saves the write to disk. Blocks, so call it from the blocking pool.
    pub fn save(&self) -> io::Result<()> {
        self.queue_store.add_command(&self.command, &[])
    }

    /// Deletes the write from disk, unless it failed after paying, or possibly paying. A write that
    /// can never be stored must be abandoned first (see [`Self::abandon`]).
    pub fn finished(&self, error: Option<&CommandError>) {
        match error {
            Some(_) if self.may_be_paid() =>
                warn!("pointer write [{}] is paid for, or may be, but is not stored: keeping it on disk", self.command.id),
            Some(_) => self.queue_store.remove_command(&self.command),
            None => self.queue_store.complete_command(&self.command),
        }
    }

    /// Stores the pointer `sign` produces, paying for it first, showing `ctx` each step. If an earlier
    /// attempt signed a payment, the record it was for is stored instead and `sign` is not called.
    pub async fn put<F, Fut>(&self, ctx: &CommandContext, client: &Client, sign: F) -> Result<(), CommandError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Pointer, CommandError>>,
    {
        if self.payment().is_none() {
            // nothing is paid yet, so transient failures are retried
            ctx.stage(Stage::Quoting);
            let record = sign().await?;
            let plan = client.prepare_pointer_payment(&record).await.map_err(CommandError::before_payment)?;
            let mut pointer = self.pointer.lock().unwrap();
            pointer.record = record.to_bytes();
            pointer.payment = Some(PointerPayment { plan, transaction: None, proof: None });
        }

        let proof = match self.payment().and_then(|payment| payment.proof) {
            Some(proof) => proof,
            None => {
                let wallet = client.wallet()
                    .ok_or_else(|| CommandError::Unrecoverable("wallet not configured: cannot pay for pointer".to_string()))?;
                self.pay_and_follow_up(ctx, wallet.as_ref(), || wallet.lock()).await?
            }
        };
        if paid_proof_has_expired(&proof, SystemTime::now()) == Some(true) {
            self.abandon();
            return Err(CommandError::Unrecoverable("pointer was paid for too long ago to store: not paying again".to_string()));
        }

        let record = self.pointer.lock().unwrap().record.clone();
        let record = Pointer::from_bytes(&record)
            .map_err(|e| CommandError::Unrecoverable(format!("cannot read signed pointer: {}", e)))?;
        ctx.stage(Stage::Storing);
        client.pointer_put_paid(&record, proof).await.map_err(|error| {
            let error = Self::store_error(error);
            if matches!(error, CommandError::Unrecoverable(_)) {
                self.abandon();
            }
            error
        })?;
        debug!("pointer [{}] stored", hex::encode(record.address()));
        Ok(())
    }

    /// Pays for the quoted record, and keeps following the payment up until its outcome is known.
    /// `lock` takes the wallet lock, which is not held between follow-ups.
    async fn pay_and_follow_up<G, F: Future<Output = G>>(&self, ctx: &CommandContext, chain: &impl PaymentChain, lock: impl Fn() -> F) -> Result<Vec<u8>, CommandError> {
        let mut follow_ups = FollowUps::new();
        loop {
            // a payment signed earlier is followed up rather than made
            ctx.stage(if self.may_be_paid() { Stage::CheckingPayment } else { Stage::Paying });
            let result = {
                let _wallet_lock = lock().await;
                self.pay(chain).await
            };
            match result {
                Err(CommandError::Unresolved(reason)) => {
                    // a payment that was never sent, and now is too old to be, has nothing to wait for
                    let is_stale = self.payment().is_some_and(|payment| !quotes_are_fresh(&[payment.plan]));
                    warn!("{} ({})", reason, if is_stale { "too old to be of use: giving up for now" } else { "checking again" });
                    if is_stale || !follow_ups.wait().await {
                        return Err(CommandError::Unresolved(reason));
                    }
                }
                result => return result,
            }
        }
    }

    /// Gives up on a payment for a record that can never be stored.
    pub fn abandon(&self) {
        self.pointer.lock().unwrap().payment = None;
    }

    /// Pays for the quoted record, or follows up the payment already signed for it. Returns the
    /// proof of payment, or an unresolved error if it is not known yet whether the payment was made.
    /// The caller must hold the wallet lock.
    async fn pay(&self, chain: &impl PaymentChain) -> Result<Vec<u8>, CommandError> {
        let plan = self.payment().ok_or_else(|| CommandError::Recoverable("pointer is not quoted".to_string()))?.plan;
        let plans = std::slice::from_ref(&plan);
        let receipt = settle(chain, &quote_payment(plans), &mut PointerJournal(self)).await.map_err(|error| match error {
            PaymentError::NotPaid { reason, retry } => {
                // start over, as the record may be out of date by the next attempt
                self.abandon();
                let message = format!("pointer not paid for: {}", reason);
                if retry { CommandError::Recoverable(message) } else { CommandError::Unrecoverable(message) }
            }
            PaymentError::Unknown(reason) => CommandError::Unresolved(format!("pointer payment outcome not known yet: {}", reason)),
        })?;
        info!("paid for pointer state [{}] in transaction [{}] ({} atto)", hex::encode(plan.address), receipt.transaction_hash, receipt.amount);

        let transactions: HashMap<_, _> = plan.payment.quotes.iter().map(|quote| (quote.quote_hash, receipt.transaction_hash)).collect();
        let proof = plan.proof(&transactions)
            .map_err(|error| CommandError::Unrecoverable(format!("cannot build pointer payment proof: {}", error)))?;
        if let Some(payment) = &mut self.pointer.lock().unwrap().payment {
            payment.proof = Some(proof.clone());
        }
        if let Err(e) = self.save_progress().await {
            // the saved transaction is enough to get the proof again
            warn!("cannot save the proof of payment for pointer state [{}]: {}", hex::encode(plan.address), e);
        }
        Ok(proof)
    }

    fn payment(&self) -> Option<PointerPayment> {
        self.pointer.lock().unwrap().payment.clone()
    }

    async fn save_progress(&self) -> io::Result<()> {
        let write = SavedWrite::Pointer(self.pointer.lock().unwrap().clone());
        let command = SavedCommand { write, ..self.command.clone() };
        self.queue_store.run(move |store| store.save_command(&command)).await
    }

    /// Classifies an error from storing an already paid record. A retry reuses the proof, so
    /// transient failures are retried. Only a pointer that moved past this state can never be
    /// stored; after any other error, the write is kept as the proof may still be of use.
    fn store_error(error: Error) -> CommandError {
        match error {
            Error::Network(_)
            | Error::Timeout(_)
            | Error::InsufficientPeers(_)
            | Error::CloseGroupShortfall(_)
            // a node's own condition, e.g. a full disk
            | Error::RemotePut { .. } => CommandError::Recoverable(error.to_string()),
            Error::PointerFinal(_)
            | Error::PointerForked(_)
            | Error::InvalidData(_) => CommandError::Unrecoverable(error.to_string()),
            _ => CommandError::Unresolved(error.to_string()),
        }
    }
}

/// Keeps the signed transaction with the pointer write it pays for.
struct PointerJournal<'a>(&'a PaidPointerWrite);

#[async_trait]
impl PaymentJournal for PointerJournal<'_> {
    fn transaction(&self) -> Option<SignedPayment> {
        self.0.payment()?.transaction
    }

    async fn save(&mut self, transaction: Option<SignedPayment>) -> Result<(), String> {
        if let Some(payment) = &mut self.0.pointer.lock().unwrap().payment {
            payment.transaction = transaction;
        }
        self.0.save_progress().await.map_err(|e| e.to_string())
    }

    fn quotes_are_fresh(&self) -> bool {
        self.0.payment().is_some_and(|payment| quotes_are_fresh(&[payment.plan]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ant_core::data::{ml_dsa_65, PointerTarget, PointerTargetKind};
    use evmlib::wallet::journal::PaymentStatus;
    use crate::client::write_queue::payment_journal::tests::{confirmed, kill_at_each_step, plan, transaction, CrashingChain, FakeChain};

    fn pointer() -> Pointer {
        let (owner, secret_key) = ml_dsa_65().generate_keypair_from_seed(&[1u8; 32]);
        Pointer::create(&secret_key, &owner, PointerTarget::new(PointerTargetKind::Chunk, [2u8; 32])).unwrap()
    }

    /// A pointer write that is saved and quoted, but not paid for.
    fn quoted_write(store: &Arc<QueueStore>) -> PaidPointerWrite {
        let write = PaidPointerWrite::new(1, PointerAction::Update, &pointer(), store.clone());
        write.save().unwrap();
        let plan = plan(pointer().state_id(), SystemTime::now());
        write.pointer.lock().unwrap().payment = Some(PointerPayment { plan, transaction: None, proof: None });
        write
    }

    fn saved_pointer(store: &QueueStore) -> SavedPointer {
        match store.commands().pop().expect("no saved command").write {
            SavedWrite::Pointer(pointer) => pointer,
            write => panic!("not a pointer: {:?}", write),
        }
    }

    #[test]
    fn test_pointer_is_paid_for_once_if_killed_at_any_step() {
        let pay = async |directory: &std::path::Path, chain: &CrashingChain| {
            let write = quoted_write(&Arc::new(QueueStore::open(directory, 1024)));
            write.pay(chain).await.unwrap();
            chain.reached("paid");
        };
        kill_at_each_step("client::command::pointer::paid_pointer_write::tests::test_pointer_is_paid_for_once_if_killed_at_any_step", pay, async |directory, chain, step| {
            let store = Arc::new(QueueStore::open(directory, 1024));
            let command = store.resumable().pop().unwrap();
            let saved = saved_pointer(&store);
            let write = PaidPointerWrite::resume(command, saved, store.clone());
            assert_eq!(write.may_be_paid(), !["signing", "signed"].contains(&step), "at step [{}]", step);
            if !write.may_be_paid() {
                let plan = plan(pointer().state_id(), SystemTime::now());
                write.pointer.lock().unwrap().payment = Some(PointerPayment { plan, transaction: None, proof: None });
            }
            assert_eq!(write.payment().unwrap().proof.is_some(), step == "paid");
            if step != "paid" {
                write.pay(chain).await.unwrap();
            }
            write.finished(None);
            assert!(store.commands().is_empty());
        });
    }

    #[tokio::test]
    async fn test_saved_write_holds_the_signed_record_but_not_the_key() {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(QueueStore::open(directory.path(), 1024));
        let write = quoted_write(&store);
        write.pay(&FakeChain::new(vec![], vec![confirmed(30)])).await.unwrap();

        let saved = saved_pointer(&store);
        assert_eq!(Pointer::from_bytes(&saved.record).unwrap().state_id(), pointer().state_id());
        assert!(saved.payment.unwrap().proof.is_some());

        let (_, secret_key) = ml_dsa_65().generate_keypair_from_seed(&[1u8; 32]);
        // the first 32 bytes of the secret key are also in the public key, the next 32 are not
        let secret = secret_key.to_bytes()[32..64].to_vec();
        // byte arrays are saved as lists of numbers, after a 3 byte length
        let encoded = rmp_serde::to_vec(&secret).unwrap()[3..].to_vec();
        for file in std::fs::read_dir(directory.path().join("commands")).unwrap() {
            let content = std::fs::read(file.unwrap().path()).unwrap();
            for secret in [&secret, &encoded] {
                assert!(!content.windows(secret.len()).any(|window| window == secret), "secret key written to disk");
            }
        }
    }

    #[tokio::test]
    async fn test_unclear_payment_is_saved_and_followed_up() {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(QueueStore::open(directory.path(), 1024));
        let write = quoted_write(&store);
        let chain = FakeChain::new(vec![Err("connection reset")], vec![confirmed(30)]);

        let error = write.pay(&chain).await.unwrap_err();
        assert!(matches!(error, CommandError::Unresolved(_)));
        assert!(saved_pointer(&store).payment.unwrap().transaction.is_some());
        // giving up must not lose track of the payment
        write.finished(Some(&error));
        assert_eq!(store.commands().len(), 1);
        // whatever the last error was, e.g. failing to connect
        write.finished(Some(&CommandError::Unrecoverable("no bootstrap peers".to_string())));
        assert_eq!(store.commands().len(), 1);

        assert!(write.pay(&chain).await.is_ok());
        assert_eq!(*chain.prepared.lock().unwrap(), 1, "must not sign a second payment");
        write.finished(None);
        assert!(store.commands().is_empty());
    }

    /// A context for a running command, with ID 1.
    fn running_context() -> (Arc<crate::client::command::registry::CommandRegistry>, CommandContext) {
        use async_trait::async_trait;
        use crate::client::command::Command;
        use crate::client::command::command_details::{CommandQueuePosition, CommandState, QueueType};
        use crate::client::command::registry::CommandRegistry;
        struct Running;
        #[async_trait]
        impl Command for Running {
            async fn execute(&self, _: &CommandContext) -> Result<(), CommandError> { Ok(()) }
            fn action_hash(&self) -> Vec<u8> { vec![] }
            fn id(&self) -> u128 { 1 }
        }
        let registry = Arc::new(CommandRegistry::new(10));
        registry.register(&Running, CommandQueuePosition { queue_type: QueueType::Keyed, lane: 1 }, false);
        registry.set_state(1, CommandState::RUNNING);
        (registry.clone(), CommandContext::new(registry, 1))
    }

    #[tokio::test]
    async fn test_used_nonce_is_followed_up_until_the_outcome_is_final() {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(QueueStore::open(directory.path(), 1024));
        let write = quoted_write(&store);
        // the payment took a nonce that was already used: not known to be unpaid until that is final
        let chain = FakeChain::new(
            vec![Err("nonce too low"), Err("nonce too low"), Err("nonce too low")],
            vec![Ok(PaymentStatus::Pending), Ok(PaymentStatus::Pending), Ok(PaymentStatus::Replaced { transaction_hash: [1; 32].into() })],
        );
        let (registry, ctx) = running_context();
        tokio::time::pause();
        let error = write.pay_and_follow_up(&ctx, &chain, || async {}).await.unwrap_err();
        assert!(matches!(error, CommandError::Recoverable(_)), "safe to start over: {:?}", error);
        assert_eq!(registry.get(1).unwrap().stage(), Some(Stage::CheckingPayment));
        assert_eq!(chain.broadcast_numbers(), vec![1, 1, 1], "must only send the first payment");
        assert!(write.payment().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn test_payment_too_old_to_send_is_not_waited_for() {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(QueueStore::open(directory.path(), 1024));
        let write = quoted_write(&store);
        let plan = plan(pointer().state_id(), SystemTime::now() - std::time::Duration::from_secs(25 * 60 * 60));
        // signed by an earlier run, which stopped before sending it
        write.pointer.lock().unwrap().payment = Some(PointerPayment { plan, transaction: Some(transaction(7)), proof: None });
        let chain = FakeChain::new(vec![], vec![]);
        let started = tokio::time::Instant::now();
        assert!(matches!(write.pay_and_follow_up(&CommandContext::detached(), &chain, || async {}).await, Err(CommandError::Unresolved(_))));
        assert!(started.elapsed() < std::time::Duration::from_secs(60), "must not hold up other writes");
        assert!(chain.broadcast_numbers().is_empty() && write.may_be_paid());
    }

    #[tokio::test]
    async fn test_pointer_that_can_never_be_stored_is_not_kept() {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(QueueStore::open(directory.path(), 1024));
        let write = quoted_write(&store);
        write.pay(&FakeChain::new(vec![], vec![confirmed(30)])).await.unwrap();
        assert!(write.may_be_paid());
        write.abandon();
        assert!(!write.may_be_paid());
        write.finished(Some(&CommandError::Unrecoverable("moved".to_string())));
        assert!(store.commands().is_empty());
    }

    #[tokio::test]
    async fn test_refused_payment_starts_over_and_is_not_kept() {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(QueueStore::open(directory.path(), 1024));
        let write = quoted_write(&store);
        let chain = FakeChain { prepare_error: Some("no funds".to_string()), ..Default::default() };

        let error = write.pay(&chain).await.unwrap_err();
        assert!(matches!(error, CommandError::Unrecoverable(_)));
        assert!(write.payment().is_none());
        write.finished(Some(&error));
        assert!(store.commands().is_empty());
    }

    #[test]
    fn test_store_error_retries_transient_errors() {
        for error in [
            Error::Network("down".to_string()),
            Error::Timeout("slow".to_string()),
            Error::InsufficientPeers("few".to_string()),
            Error::CloseGroupShortfall("stored on 2 of 5 peers".to_string()),
        ] {
            assert!(matches!(PaidPointerWrite::store_error(error), CommandError::Recoverable(_)));
        }
    }

    #[test]
    fn test_store_error_does_not_retry_definite_errors() {
        for error in [
            Error::PointerFinal("final".to_string()),
            Error::PointerForked("forked".to_string()),
            Error::InvalidData("moved".to_string()),
        ] {
            assert!(matches!(PaidPointerWrite::store_error(error), CommandError::Unrecoverable(_)));
        }
        let refused = PaidPointerWrite::store_error(Error::Payment("refused".to_string()));
        assert!(matches!(refused, CommandError::Unresolved(_)));
    }
}
