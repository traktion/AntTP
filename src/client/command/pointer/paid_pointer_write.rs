use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;
use ant_core::data::client::batch::paid_proof_has_expired;
use ant_core::data::{Client, Error, Pointer, PointerTargetKind, XorName};
use log::{debug, info, warn};
use crate::client::command::CommandContext;
use crate::client::command::command_details::Stage;
use crate::client::command::error::CommandError;
use crate::client::write_queue::payment_batcher;
use crate::client::write_queue::payment_journal::{FollowUps, quotes_are_fresh, PaymentChain, PaymentError};
use crate::client::write_queue::queue_store::{PointerAction, PointerPayment, QueueStore, SavedCommand, SavedPointer, SavedWrite};

/// Pays for and stores a signed pointer in steps, saving each one to the queue store, so the
/// pointer is never paid for twice:
///
/// 1. sign the record and quote its state (nothing paid)
/// 2. pay the quote, along with other writes, following up any payment signed earlier
/// 3. store the pointer with the paid proof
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
        if pointer.payment.as_ref().is_some_and(|payment| payment.proof.is_none()) && queue_store.payment(&command.id).is_none() {
            // quoted, but nothing was paid, so start over
            pointer.payment = None;
        }
        Self { queue_store, command, pointer: Mutex::new(pointer) }
    }

    /// Whether a payment was signed for the record, so that it must be stored with that payment.
    pub fn may_be_paid(&self) -> bool {
        self.payment().is_some_and(|payment| payment.proof.is_some() || self.queue_store.payment(&self.command.id).is_some())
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
        self.put_checked(ctx, client, sign, |_| async { Ok(()) }).await
    }

    /// As [`Self::put`], but calls `check` with the record once it is paid for, just before it is
    /// stored. If the check fails with an unrecoverable error, the payment is given up.
    pub async fn put_checked<F, Fut, C, CheckFut>(&self, ctx: &CommandContext, client: &Client, sign: F, check: C) -> Result<(), CommandError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Pointer, CommandError>>,
        C: FnOnce(Pointer) -> CheckFut,
        CheckFut: Future<Output = Result<(), CommandError>>,
    {
        if self.payment().is_none() {
            // nothing is paid yet, so transient failures are retried
            ctx.stage(Stage::Quoting);
            let record = sign().await?;
            let plan = client.prepare_pointer_payment(&record).await.map_err(CommandError::before_payment)?;
            let mut pointer = self.pointer.lock().unwrap();
            pointer.record = record.to_bytes();
            pointer.payment = Some(PointerPayment { plan, proof: None });
        }

        let proof = match self.payment().and_then(|payment| payment.proof) {
            Some(proof) => proof,
            None => {
                let wallet = client.wallet()
                    .ok_or_else(|| CommandError::Unrecoverable("wallet not configured: cannot pay for pointer".to_string()))?;
                self.pay_and_follow_up(ctx, wallet).await?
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
        let stored = match check(record.clone()).await {
            Ok(()) => client.pointer_put_paid(&record, proof).await.map(|_| ()).map_err(Self::store_error),
            Err(error) => Err(error),
        };
        if matches!(stored, Err(CommandError::Unrecoverable(_))) {
            self.abandon();
        }
        stored?;
        debug!("pointer [{}] stored", hex::encode(record.address()));
        Ok(())
    }

    /// Pays for the quoted record, and keeps following the payment up until its outcome is known.
    async fn pay_and_follow_up(&self, ctx: &CommandContext, chain: &Arc<impl PaymentChain + 'static>) -> Result<Vec<u8>, CommandError> {
        let mut follow_ups = FollowUps::new();
        loop {
            // a payment signed earlier is followed up rather than made
            ctx.stage(if self.may_be_paid() { Stage::CheckingPayment } else { Stage::Paying });
            match self.pay(ctx, chain).await {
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
        self.queue_store.release_payment(&self.command.id);
    }

    /// Pays for the quoted record, or follows up the payment already signed for it. Returns the
    /// proof of payment, or an unresolved error if it is not known yet whether the payment was made.
    async fn pay(&self, ctx: &CommandContext, chain: &Arc<impl PaymentChain + 'static>) -> Result<Vec<u8>, CommandError> {
        let plan = self.payment().ok_or_else(|| CommandError::Recoverable("pointer is not quoted".to_string()))?.plan;
        if !self.may_be_paid() && let Err(e) = self.save_progress().await {
            // the payment is of no use after a crash without the record it is for
            self.abandon();
            return Err(CommandError::Unrecoverable(format!("pointer not paid for: cannot save it before paying: {}", e)));
        }
        let paid = payment_batcher::pay(&self.queue_store, chain, &self.command.id, std::slice::from_ref(&plan)).await.map_err(|error| match error {
            PaymentError::NotPaid { reason, retry } => {
                // start over, as the record may be out of date by the next attempt
                self.abandon();
                let message = format!("pointer not paid for: {}", reason);
                if retry { CommandError::Recoverable(message) } else { CommandError::Unrecoverable(message) }
            }
            PaymentError::Unknown(reason) => CommandError::Unresolved(format!("pointer payment outcome not known yet: {}", reason)),
        })?;
        info!("paid for pointer state [{}] in transaction [{}]", hex::encode(plan.address), paid.receipt.transaction_hash);
        ctx.batch(&paid.payment_id);

        let transactions: HashMap<_, _> = plan.payment.quotes.iter().map(|quote| (quote.quote_hash, paid.receipt.transaction_hash)).collect();
        let proof = plan.proof(&transactions)
            .map_err(|error| CommandError::Unrecoverable(format!("cannot build pointer payment proof: {}", error)))?;
        if let Some(payment) = &mut self.pointer.lock().unwrap().payment {
            payment.proof = Some(proof.clone());
        }
        match self.save_progress().await {
            Ok(()) => self.queue_store.release_payment(&self.command.id),
            // the saved payment is enough to get the proof again
            Err(e) => warn!("cannot save the proof of payment for pointer state [{}]: {}", hex::encode(plan.address), e),
        }
        Ok(proof)
    }

    /// Whether this AntTP has a write queued that points the pointer at `address` to content, rather
    /// than to another pointer.
    pub fn is_content_pointer_queued(&self, address: &XorName) -> bool {
        self.queue_store.pointer(address).is_some_and(|pointer| pointer.target().kind() != Some(PointerTargetKind::Pointer))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::write_queue::queue_store::tests::open_when_released;
    use ant_core::data::{ml_dsa_65, PointerTarget};
    use evmlib::wallet::journal::PaymentStatus;
    use crate::client::write_queue::payment_batcher::SharedPayment;
    use crate::client::write_queue::queue_store::{PaidWrite, SavedPayment};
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
        write.pointer.lock().unwrap().payment = Some(PointerPayment { plan, proof: None });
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
        let pay = async |directory: &std::path::Path, chain: &Arc<CrashingChain>| {
            let write = quoted_write(&Arc::new(open_when_released(directory, 1024)));
            write.pay(&CommandContext::detached(), chain).await.unwrap();
            chain.reached("paid");
        };
        kill_at_each_step("client::command::pointer::paid_pointer_write::tests::test_pointer_is_paid_for_once_if_killed_at_any_step", pay, async |directory, chain, step| {
            let store = Arc::new(open_when_released(directory, 1024));
            let command = store.resumable().pop().unwrap();
            let saved = saved_pointer(&store);
            let write = PaidPointerWrite::resume(command, saved, store.clone());
            assert_eq!(write.may_be_paid(), !["signing", "signed"].contains(&step), "at step [{}]", step);
            if !write.may_be_paid() {
                let plan = plan(pointer().state_id(), SystemTime::now());
                write.pointer.lock().unwrap().payment = Some(PointerPayment { plan, proof: None });
            }
            assert_eq!(write.payment().unwrap().proof.is_some(), step == "paid");
            if step != "paid" {
                write.pay(&CommandContext::detached(), chain).await.unwrap();
            }
            write.finished(None);
            assert!(store.commands().is_empty());
        });
    }

    #[tokio::test(start_paused = true)]
    async fn test_saved_write_holds_the_signed_record_but_not_the_key() {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(open_when_released(directory.path(), 1024));
        let write = quoted_write(&store);
        write.pay(&CommandContext::detached(), &Arc::new(FakeChain::new(vec![], vec![confirmed(30)]))).await.unwrap();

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

    #[tokio::test(start_paused = true)]
    async fn test_unclear_payment_is_saved_and_followed_up() {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(open_when_released(directory.path(), 1024));
        let write = quoted_write(&store);
        let chain = Arc::new(FakeChain::new(vec![Err("connection reset")], vec![confirmed(30)]));

        let error = write.pay(&CommandContext::detached(), &chain).await.unwrap_err();
        assert!(matches!(error, CommandError::Unresolved(_)));
        assert!(store.payment(&write.command.id).is_some());
        // giving up must not lose track of the payment
        write.finished(Some(&error));
        assert_eq!(store.commands().len(), 1);
        // whatever the last error was, e.g. failing to connect
        write.finished(Some(&CommandError::Unrecoverable("no bootstrap peers".to_string())));
        assert_eq!(store.commands().len(), 1);

        assert!(write.pay(&CommandContext::detached(), &chain).await.is_ok());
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

    #[tokio::test(start_paused = true)]
    async fn test_used_nonce_is_followed_up_until_the_outcome_is_final() {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(open_when_released(directory.path(), 1024));
        let write = quoted_write(&store);
        // the payment took a nonce that was already used: not known to be unpaid until that is final
        let chain = Arc::new(FakeChain::new(
            vec![Err("nonce too low"), Err("nonce too low"), Err("nonce too low")],
            vec![Ok(PaymentStatus::Pending), Ok(PaymentStatus::Pending), Ok(PaymentStatus::Replaced { transaction_hash: [1; 32].into() })],
        ));
        let (registry, ctx) = running_context();
        let error = write.pay_and_follow_up(&ctx, &chain).await.unwrap_err();
        assert!(matches!(error, CommandError::Recoverable(_)), "safe to start over: {:?}", error);
        assert_eq!(registry.get(1).unwrap().stage(), Some(Stage::CheckingPayment));
        assert_eq!(chain.broadcast_numbers(), vec![1, 1, 1], "must only send the first payment");
        assert!(write.payment().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn test_payment_that_another_write_found_reverted_is_not_repeated() {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(open_when_released(directory.path(), 1024));
        let write = quoted_write(&store);
        let chain = Arc::new(FakeChain::new(vec![Err("connection reset")], vec![]));
        let ctx = CommandContext::detached();
        let (outcome, ()) = tokio::join!(write.pay_and_follow_up(&ctx, &chain), async {
            // while the write waits to follow it up
            while store.payment(&write.command.id).is_none() || chain.broadcast_numbers().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            let payment = store.payment(&write.command.id).unwrap();
            store.remove_payment(&payment.id);
            store.fail_payment(&payment, &PaymentError::NotPaid { reason: "payment reverted".to_string(), retry: false });
        });
        assert!(matches!(outcome, Err(CommandError::Unrecoverable(_))), "{:?}", outcome);
        assert_eq!(chain.broadcast_numbers(), vec![1], "each reverted payment costs gas");
        assert!(write.payment().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn test_payment_too_old_to_send_is_not_waited_for() {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(open_when_released(directory.path(), 1024));
        let write = quoted_write(&store);
        let plan = plan(pointer().state_id(), SystemTime::now() - std::time::Duration::from_secs(25 * 60 * 60));
        // signed by an earlier run, which stopped before sending it
        write.pointer.lock().unwrap().payment = Some(PointerPayment { plan: plan.clone(), proof: None });
        let writes = vec![PaidWrite { owner: write.command.id.clone(), plans: vec![plan] }];
        let payment = Arc::new(SharedPayment::new("signed".to_string(), writes.clone(), Some(transaction(7))));
        store.add_payment(&payment, &SavedPayment { writes, transaction: transaction(7) }).unwrap();
        let chain = Arc::new(FakeChain::new(vec![], vec![]));
        let started = tokio::time::Instant::now();
        assert!(matches!(write.pay_and_follow_up(&CommandContext::detached(), &chain).await, Err(CommandError::Unresolved(_))));
        assert!(started.elapsed() < std::time::Duration::from_secs(60), "must not hold up other writes");
        assert!(chain.broadcast_numbers().is_empty() && write.may_be_paid());
    }

    #[tokio::test(start_paused = true)]
    async fn test_pointer_that_can_never_be_stored_is_not_kept() {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(open_when_released(directory.path(), 1024));
        let write = quoted_write(&store);
        write.pay(&CommandContext::detached(), &Arc::new(FakeChain::new(vec![], vec![confirmed(30)]))).await.unwrap();
        assert!(write.may_be_paid());
        write.abandon();
        assert!(!write.may_be_paid());
        write.finished(Some(&CommandError::Unrecoverable("moved".to_string())));
        assert!(store.commands().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn test_refused_payment_starts_over_and_is_not_kept() {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(open_when_released(directory.path(), 1024));
        let write = quoted_write(&store);
        let chain = Arc::new(FakeChain { prepare_error: Some("no funds".to_string()), ..Default::default() });

        let error = write.pay(&CommandContext::detached(), &chain).await.unwrap_err();
        assert!(matches!(error, CommandError::Unrecoverable(_)));
        assert!(write.payment().is_none());
        write.finished(Some(&error));
        assert!(store.commands().is_empty());
    }

    #[test]
    fn test_only_queued_pointers_to_content_count_as_recipients() {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(open_when_released(directory.path(), 1024));
        let write = PaidPointerWrite::new(1, PointerAction::Create, &pointer(), store.clone());
        assert!(!write.is_content_pointer_queued(&pointer().address()));
        write.save().unwrap();
        assert!(write.is_content_pointer_queued(&pointer().address()));

        let (owner, secret_key) = ml_dsa_65().generate_keypair_from_seed(&[2; 32]);
        let to_pointer = Pointer::create(&secret_key, &owner, PointerTarget::new(PointerTargetKind::Pointer, [3; 32])).unwrap();
        let write = PaidPointerWrite::new(2, PointerAction::Create, &to_pointer, store);
        write.save().unwrap();
        assert!(!write.is_content_pointer_queued(&to_pointer.address()), "could lead back to the pointer handed over");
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
