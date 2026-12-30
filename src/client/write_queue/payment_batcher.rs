use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use ant_core::data::client::batch::ChunkPaymentPlan;
use async_trait::async_trait;
use evmlib::wallet::journal::{PaymentReceipt, SignedPayment};
use log::info;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{timeout_at, Instant};
use crate::client::write_queue::chunk_batcher::MAX_BATCHES_IN_FLIGHT;
use crate::client::write_queue::payment_journal::{quote_payment, quotes_are_fresh, settle, PaymentChain, PaymentError, PaymentJournal};
use crate::client::write_queue::queue_store::{PaidWrite, QueueStore, SavedPayment};

/// How long to wait for another write to join a payment. Each one that does restarts the wait.
const PAYMENT_LINGER: Duration = Duration::from_secs(2);

/// The longest the first write of a payment waits for others to join it.
const MAX_PAYMENT_WAIT: Duration = Duration::from_secs(5);

/// A payment for this many records is made without waiting for more, as little gas is left to save.
/// It can be made for fewer (see [`full_payment`]).
const FULL_PAYMENT: usize = 64;

/// The most transfers the payment contract takes in one transaction.
const MAX_TRANSFERS: usize = 256;

/// A payment that was made for a write.
#[derive(Clone, Debug, PartialEq)]
pub struct Paid {
    /// Identifies the payment, which other writes may share.
    pub payment_id: String,
    pub receipt: Receipt,
}

/// The parts of a [`PaymentReceipt`] that a write needs.
#[derive(Clone, Debug, PartialEq)]
pub struct Receipt {
    pub transaction_hash: evmlib::common::TxHash,
    /// Paid for gas by the whole transaction.
    pub gas_cost_wei: u128,
}

impl From<PaymentReceipt> for Receipt {
    fn from(receipt: PaymentReceipt) -> Self {
        Self { transaction_hash: receipt.transaction_hash, gas_cost_wei: receipt.gas_cost_wei }
    }
}

/// A write that is waiting to be paid for.
struct Request {
    chain: Arc<dyn PaymentChain>,
    write: PaidWrite,
    reply: oneshot::Sender<Result<Paid, PaymentError>>,
}

/// How many records a payment is made for without waiting for more, given the options. This is
/// lower if no more could arrive, as waiting would then only slow writes down.
pub fn full_payment(command_threads: usize, chunk_batch_size: usize) -> usize {
    if command_threads <= 1 {
        // the next command only runs once this one has finished
        1
    } else {
        // no other chunks can join until one of the batches in flight is stored
        chunk_batch_size.max(1).saturating_mul(MAX_BATCHES_IN_FLIGHT).min(FULL_PAYMENT)
    }
}

/// The payment that writes can join, if one is being gathered.
pub struct Gathering {
    sender: Mutex<Option<mpsc::UnboundedSender<Request>>>,
    /// A payment for this many records is made without waiting for more.
    full_payment: usize,
}

impl Gathering {
    pub fn new(full_payment: usize) -> Self {
        Self { sender: Default::default(), full_payment }
    }
}

impl Default for Gathering {
    fn default() -> Self {
        Self::new(FULL_PAYMENT)
    }
}

/// Pays for `plans` of the write `owner`, in one transaction with other writes that ask at about
/// the same time. If a payment for them was signed earlier, it is followed up instead, so it is
/// safe to call this again after [`PaymentError::Unknown`].
///
/// `owner` must have saved what it needs to carry on after a restart before calling this, and must
/// call [`QueueStore::release_payment`] once it has saved its proof of payment.
pub async fn pay(store: &Arc<QueueStore>, chain: &Arc<impl PaymentChain + 'static>, owner: &str, plans: &[ChunkPaymentPlan]) -> Result<Paid, PaymentError> {
    if let Some(payment) = store.payment(owner) {
        let outcome = payment.follow_up(store, chain.as_ref()).await;
        if matches!(outcome, Err(PaymentError::NotPaid { .. })) {
            // this write has been told
            store.take_failed_payment(owner);
        }
        return outcome;
    }
    if let Some(error) = store.take_failed_payment(owner) {
        // another write that shared the payment followed it up
        return Err(error);
    }
    let (reply, outcome) = oneshot::channel();
    let write = PaidWrite { owner: owner.to_string(), plans: plans.to_vec() };
    join(store, Request { chain: chain.clone(), write, reply });
    // without an outcome the payment panicked, and may have been sent first
    outcome.await.unwrap_or_else(|_| Err(PaymentError::Unknown("payment ended without an outcome".to_string())))
}

/// Adds a write to the payment being gathered, or starts gathering another.
fn join(store: &Arc<QueueStore>, request: Request) {
    let mut gathering = store.gathering.sender.lock().unwrap();
    let request = match gathering.as_ref() {
        Some(sender) => match sender.send(request) {
            Ok(()) => return,
            // no longer gathering
            Err(mpsc::error::SendError(request)) => request,
        },
        None => request,
    };
    let (sender, receiver) = mpsc::unbounded_channel();
    let _ = sender.send(request);
    *gathering = Some(sender);
    store.tasks.spawn(gather(store.clone(), receiver));
}

/// Gathers writes until no more arrive, then pays for them.
async fn gather(store: Arc<QueueStore>, mut receiver: mpsc::UnboundedReceiver<Request>) {
    let Some(first) = receiver.recv().await else { return };
    let chain = first.chain.clone();
    let mut requests = vec![first];
    let latest = Instant::now() + MAX_PAYMENT_WAIT;
    while requests.iter().map(|request| request.write.plans.len()).sum::<usize>() < store.gathering.full_payment {
        match timeout_at(latest.min(Instant::now() + PAYMENT_LINGER), receiver.recv()).await {
            Ok(Some(request)) => requests.push(request),
            Ok(None) | Err(_) => break,
        }
    }
    // others can still join while an earlier payment is being made
    let _wallet_lock = chain.lock().await;
    receiver.close();
    while let Some(request) = receiver.recv().await {
        requests.push(request);
    }

    while !requests.is_empty() {
        let mut transfers = 0;
        let count = requests.iter().take_while(|request| {
            transfers += transfer_count(&request.write.plans);
            transfers <= MAX_TRANSFERS
        }).count().max(1);
        let (writes, replies): (Vec<_>, Vec<_>) = requests.drain(..count).map(|request| (request.write, request.reply)).unzip();
        let (payment, outcome) = make_payment(&store, chain.as_ref(), writes).await;
        if payment.writes.len() > 1 && !payment.was_signed.load(Ordering::Relaxed) && matches!(outcome, Err(PaymentError::NotPaid { retry: false, .. })) {
            // e.g. the wallet can't cover all of them, which must not fail those that it can pay for
            info!("cannot pay for [{}] writes together, so paying for each on its own", payment.writes.len());
            for (write, reply) in payment.writes.iter().zip(replies) {
                let _ = reply.send(make_payment(&store, chain.as_ref(), vec![write.clone()]).await.1);
            }
            continue;
        }
        for reply in replies {
            let _ = reply.send(outcome.clone());
        }
    }
}

/// Pays for `writes` in one transaction. The caller must hold the wallet lock.
async fn make_payment(store: &Arc<QueueStore>, chain: &(impl PaymentChain + ?Sized), writes: Vec<PaidWrite>) -> (Arc<SharedPayment>, Result<Paid, PaymentError>) {
    info!("paying for [{}] records of [{}] writes in one transaction", writes.iter().map(|write| write.plans.len()).sum::<usize>(), writes.len());
    let payment = Arc::new(SharedPayment::new(format!("{:032x}", rand::random::<u128>()), writes, None));
    let outcome = payment.settle(store, chain).await;
    (payment, outcome)
}

/// How many transfers pay for `plans`. Most quotes of a plan are only there as evidence, and are not paid.
fn transfer_count(plans: &[ChunkPaymentPlan]) -> usize {
    plans.iter().flat_map(|plan| &plan.payment.quotes).filter(|quote| !quote.amount.is_zero()).count()
}

/// One transaction, and the writes it pays for.
pub struct SharedPayment {
    pub id: String,
    pub writes: Vec<PaidWrite>,
    /// Once this is set, the writes may have been paid for.
    transaction: Mutex<Option<SignedPayment>>,
    /// Whether a transaction was ever signed, even if it can never be made.
    was_signed: AtomicBool,
    /// When it was last followed up, and the outcome. Locked while it is.
    followed_up: tokio::sync::Mutex<Option<(Instant, Result<Paid, PaymentError>)>>,
}

impl SharedPayment {
    pub fn new(id: String, writes: Vec<PaidWrite>, transaction: Option<SignedPayment>) -> Self {
        Self { id, writes, was_signed: AtomicBool::new(transaction.is_some()), transaction: Mutex::new(transaction), followed_up: Default::default() }
    }

    /// Follows up a payment that was signed earlier. Writes that ask while it is being followed up
    /// get the same outcome, rather than each doing so in turn.
    async fn follow_up(self: &Arc<Self>, store: &Arc<QueueStore>, chain: &(impl PaymentChain + ?Sized)) -> Result<Paid, PaymentError> {
        let asked_at = Instant::now();
        let mut followed_up = self.followed_up.lock().await;
        if let Some((at, outcome)) = followed_up.as_ref() && (*at >= asked_at || outcome.is_ok()) {
            return outcome.clone();
        }
        let _wallet_lock = chain.lock().await;
        let outcome = self.settle(store, chain).await;
        if let Err(error @ PaymentError::NotPaid { .. }) = &outcome {
            store.fail_payment(self, error);
        }
        *followed_up = Some((Instant::now(), outcome.clone()));
        outcome
    }

    /// The caller must hold the wallet lock.
    async fn settle(self: &Arc<Self>, store: &Arc<QueueStore>, chain: &(impl PaymentChain + ?Sized)) -> Result<Paid, PaymentError> {
        let plans: Vec<_> = self.writes.iter().flat_map(|write| write.plans.iter().cloned()).collect();
        let quotes_are_fresh = quotes_are_fresh(&plans);
        let receipt = settle(chain, &quote_payment(&plans), &mut SharedJournal { payment: self, store, quotes_are_fresh }).await?;
        Ok(Paid { payment_id: self.id.clone(), receipt: receipt.into() })
    }
}

/// Saves the transaction in one record, along with every write it pays for, so that after a crash
/// either all of them know of it, or none do and it was not sent.
struct SharedJournal<'a> {
    payment: &'a Arc<SharedPayment>,
    store: &'a Arc<QueueStore>,
    quotes_are_fresh: bool,
}

#[async_trait]
impl PaymentJournal for SharedJournal<'_> {
    fn transaction(&self) -> Option<SignedPayment> {
        self.payment.transaction.lock().unwrap().clone()
    }

    async fn save(&mut self, transaction: Option<SignedPayment>) -> Result<(), String> {
        *self.payment.transaction.lock().unwrap() = transaction.clone();
        if transaction.is_some() {
            self.payment.was_signed.store(true, Ordering::Relaxed);
        }
        let payment = self.payment.clone();
        self.store.run(move |store| match transaction {
            Some(transaction) => {
                let saved = SavedPayment { writes: payment.writes.clone(), transaction };
                store.add_payment(&payment, &saved).map_err(|e| e.to_string())
            }
            None => {
                store.remove_payment(&payment.id);
                Ok(())
            }
        }).await
    }

    fn quotes_are_fresh(&self) -> bool {
        self.quotes_are_fresh
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;
    use ant_core::data::{ml_dsa_65, Pointer, PointerTarget, PointerTargetKind};
    use evmlib::wallet::journal::PaymentStatus;
    use tokio::time::sleep;
    use crate::client::write_queue::payment_journal::tests::{confirmed, kill_at_each_step, plan, CrashingChain, FakeChain};
    use crate::client::write_queue::queue_store::tests::{open_when_released, try_open_when_released};
    use crate::client::write_queue::queue_store::{PointerAction, PointerPayment, SavedBatch, SavedCommand, SavedPointer, SavedWrite};

    fn open(directory: &std::path::Path) -> Arc<QueueStore> {
        Arc::new(open_when_released(directory, 1024))
    }

    fn plans(byte: u8) -> Vec<ChunkPaymentPlan> {
        vec![plan([byte; 32], SystemTime::now())]
    }

    fn payment_files(directory: &std::path::Path) -> usize {
        std::fs::read_dir(directory.join("payments")).unwrap().count()
    }

    /// Asks for a payment after a delay.
    async fn pay_after(store: &Arc<QueueStore>, chain: &Arc<FakeChain>, owner: &str, delay: u64) -> (Result<Paid, PaymentError>, Duration) {
        let started = Instant::now();
        sleep(Duration::from_millis(delay)).await;
        (pay(store, chain, owner, &plans(delay as u8)).await, started.elapsed())
    }

    #[tokio::test(start_paused = true)]
    async fn test_each_write_restarts_the_wait() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(directory.path());
        let chain = Arc::new(FakeChain::new(vec![], vec![confirmed(90)]));
        let (a, b, c) = tokio::join!(pay_after(&store, &chain, "a", 0), pay_after(&store, &chain, "b", 1500), pay_after(&store, &chain, "c", 3000));
        assert_eq!(chain.broadcast_numbers(), vec![1], "must share one transaction");
        let id = a.0.unwrap().payment_id;
        assert!(b.0.unwrap().payment_id == id && c.0.unwrap().payment_id == id);
        assert!(a.1 >= Duration::from_millis(5000) && a.1 < Duration::from_millis(5500), "{:?}", a.1);

        // deleted once the last of them has its proof
        store.release_payment("a");
        store.release_payment("b");
        assert_eq!(payment_files(directory.path()), 1);
        assert!(store.payment("a").is_none() && store.payment("c").is_some());
        store.release_payment("c");
        assert_eq!(payment_files(directory.path()), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn test_wait_ends_although_writes_keep_arriving() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(directory.path());
        let chain = Arc::new(FakeChain::new(vec![], (0..3).map(|_| confirmed(30)).collect()));
        let owners: Vec<String> = (0..8).map(|i| i.to_string()).collect();
        let paid = futures_util::future::join_all(owners.iter().enumerate()
            .map(|(i, owner)| pay_after(&store, &chain, owner, i as u64 * 1000))).await;
        assert!(paid[0].1 < Duration::from_millis(5500), "{:?}", paid[0].1);
        assert_eq!(chain.broadcast_numbers().len(), 2);
        assert_ne!(paid[0].0.as_ref().unwrap().payment_id, paid[7].0.as_ref().unwrap().payment_id);
    }

    #[tokio::test(start_paused = true)]
    async fn test_full_payment_does_not_wait() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(directory.path());
        let chain = Arc::new(FakeChain::new(vec![], vec![confirmed(30)]));
        let plans: Vec<_> = (0..FULL_PAYMENT as u8).flat_map(plans).collect();
        let started = Instant::now();
        pay(&store, &chain, "full", &plans).await.unwrap();
        assert!(started.elapsed() < PAYMENT_LINGER, "{:?}", started.elapsed());
    }

    #[tokio::test(start_paused = true)]
    async fn test_payment_does_not_wait_if_nothing_can_join() {
        for (threads, batch_size, records) in [(1, 64, 1), (4, 8, 16)] {
            let directory = tempfile::tempdir().unwrap();
            let store = QueueStore::open(directory.path(), 1024).with_full_payment(full_payment(threads, batch_size));
            assert_eq!(store.closed_reason(), None);
            let store = Arc::new(store);
            let chain = Arc::new(FakeChain::new(vec![], vec![confirmed(30)]));
            let plans: Vec<_> = (0..records).flat_map(plans).collect();
            let started = Instant::now();
            pay(&store, &chain, "write", &plans).await.unwrap();
            assert!(started.elapsed() < PAYMENT_LINGER, "{} threads: {:?}", threads, started.elapsed());
        }
        // the defaults are not affected
        assert_eq!(full_payment(4, 64), FULL_PAYMENT);
        assert_eq!(full_payment(4, usize::MAX), FULL_PAYMENT);
    }

    #[tokio::test(start_paused = true)]
    async fn test_transaction_is_never_larger_than_the_contract_takes() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(directory.path());
        let chain: Arc<dyn PaymentChain> = Arc::new(FakeChain::new(vec![], (0..2).map(|_| confirmed(30)).collect()));
        let (sender, receiver) = mpsc::unbounded_channel();
        // more than one transaction can hold are waiting by the time the payment is made
        let outcomes: Vec<_> = (0..5).map(|i| {
            let (reply, outcome) = oneshot::channel();
            let write = PaidWrite { owner: i.to_string(), plans: (0..60).flat_map(plans).collect() };
            assert!(sender.send(Request { chain: chain.clone(), write, reply }).is_ok());
            outcome
        }).collect();
        gather(store, receiver).await;
        let ids: Vec<String> = futures_util::future::join_all(outcomes).await.into_iter()
            .map(|outcome| outcome.unwrap().unwrap().payment_id).collect();
        // 4 writes of 60 quotes fit in 256
        assert!(ids[..4].iter().all(|id| *id == ids[0]) && ids[4] != ids[0], "{:?}", ids);
    }

    #[tokio::test(start_paused = true)]
    async fn test_reverted_payment_fails_every_write_and_is_forgotten() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(directory.path());
        let chain = Arc::new(FakeChain::new(vec![], vec![Ok(PaymentStatus::Reverted)]));
        let (a, b) = tokio::join!(pay_after(&store, &chain, "a", 0), pay_after(&store, &chain, "b", 100));
        for outcome in [a.0, b.0] {
            assert!(matches!(outcome, Err(PaymentError::NotPaid { retry: false, .. })));
        }
        assert!(store.payment("a").is_none() && store.payment("b").is_none());
        assert_eq!(payment_files(directory.path()), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn test_write_that_can_be_paid_for_is_not_failed_by_one_that_cannot() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(directory.path());
        let chain = Arc::new(FakeChain { most_quotes: Some(3), ..FakeChain::new(vec![], vec![confirmed(30)]) });
        let upload: Vec<_> = (0..10).flat_map(plans).collect();
        let (upload, pointer) = tokio::join!(pay(&store, &chain, "upload", &upload), pay_after(&store, &chain, "pointer", 100));
        assert!(matches!(upload, Err(PaymentError::NotPaid { retry: false, .. })));
        assert!(pointer.0.is_ok(), "{:?}", pointer.0);
        assert_eq!(chain.broadcast_numbers().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn test_every_write_is_told_why_a_payment_failed_whoever_followed_it_up() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(directory.path());
        let chain = Arc::new(FakeChain::new(vec![Err("connection reset")], vec![Ok(PaymentStatus::Reverted)]));
        let (a, b) = tokio::join!(pay_after(&store, &chain, "a", 0), pay_after(&store, &chain, "b", 100));
        assert!(matches!((a.0, b.0), (Err(PaymentError::Unknown(_)), Err(PaymentError::Unknown(_)))));
        for owner in ["a", "b"] {
            let outcome = pay(&store, &chain, owner, &plans(1)).await;
            assert!(matches!(outcome, Err(PaymentError::NotPaid { retry: false, .. })), "[{}]: {:?}", owner, outcome);
        }
        assert_eq!(*chain.prepared.lock().unwrap(), 1, "each reverted payment costs gas");
        // each is only told once, so that it can be sent again
        assert!(store.take_failed_payment("a").is_none() && store.take_failed_payment("b").is_none());
    }

    #[test]
    fn test_only_quotes_that_are_paid_count_as_transfers() {
        let mut plan = plan([1; 32], SystemTime::now());
        let quotes = vec![plan.peer_quotes[0].1.clone(); 7];
        plan.payment = ant_core::data::SingleNodeQuotePayment::from_quotes(quotes).unwrap();
        assert_eq!(plan.payment.quotes.len(), 7);
        assert_eq!(transfer_count(&[plan.clone(), plan]), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn test_unclear_payment_is_followed_up_once_for_every_write() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(directory.path());
        let chain = Arc::new(FakeChain::new(vec![Err("connection reset")], vec![confirmed(60)]));
        let (a, b) = tokio::join!(pay_after(&store, &chain, "a", 0), pay_after(&store, &chain, "b", 100));
        assert!(matches!((a.0, b.0), (Err(PaymentError::Unknown(_)), Err(PaymentError::Unknown(_)))));
        // only one status is left to observe, so a second follow-up would find nothing
        let (a, b) = tokio::join!(pay(&store, &chain, "a", &[]), pay(&store, &chain, "b", &[]));
        assert_eq!(a.unwrap(), b.unwrap());
        assert_eq!(*chain.prepared.lock().unwrap(), 1, "must not sign a second payment");
    }

    /// A queued pointer write, whose payment is `payment`.
    fn pointer_write(id: u128, payment: Option<PointerPayment>) -> SavedCommand {
        let (owner, secret_key) = ml_dsa_65().generate_keypair_from_seed(&[id as u8; 32]);
        let record = Pointer::create(&secret_key, &owner, PointerTarget::new(PointerTargetKind::Chunk, [2; 32])).unwrap().to_bytes();
        SavedCommand::new(id, SavedWrite::Pointer(SavedPointer { action: PointerAction::Create, record, payment }))
    }

    /// Two writes that share a payment, as before and after a restart.
    async fn pay_for_two_writes(directory: &std::path::Path, chain: &Arc<CrashingChain>) {
        let store = open(directory);
        let writes = [1, 2].map(|id| pointer_write(id, Some(PointerPayment { plan: plan([id as u8; 32], SystemTime::now()), proof: None })));
        for write in &writes {
            store.save_command(write).unwrap();
        }
        let (plans_a, plans_b) = (plans(1), plans(2));
        let (a, b) = tokio::join!(pay(&store, chain, &writes[0].id, &plans_a), pay(&store, chain, &writes[1].id, &plans_b));
        assert_eq!(a.unwrap(), b.unwrap());
        chain.reached("paid");
        for write in &writes {
            store.remove_command(write);
        }
    }

    #[test]
    fn test_shared_payment_is_made_once_if_killed_at_any_step() {
        kill_at_each_step("client::write_queue::payment_batcher::tests::test_shared_payment_is_made_once_if_killed_at_any_step", pay_for_two_writes, async |directory, chain, step| {
            let store = open(directory);
            let commands = store.commands();
            assert_eq!(commands.len(), 2);
            // both know of the payment, or neither does
            let has_payment = !["signing", "signed"].contains(&step);
            for command in &commands {
                assert_eq!(store.payment(&command.id).is_some(), has_payment, "at step [{}]", step);
            }
            if has_payment {
                for command in &commands {
                    pay(&store, chain, &command.id, &[]).await.unwrap();
                    store.remove_command(command);
                }
            } else {
                drop(store);
                pay_for_two_writes(directory, chain).await;
            }
            assert_eq!(payment_files(directory), 0);
        });
    }

    #[test]
    fn test_payment_that_no_write_needs_is_deleted_at_startup() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(directory.path());
        let writes = vec![PaidWrite { owner: "finished".to_string(), plans: plans(1) }];
        let transaction = crate::client::write_queue::payment_journal::tests::transaction(1);
        let payment = Arc::new(SharedPayment::new("old".to_string(), writes.clone(), Some(transaction.clone())));
        store.add_payment(&payment, &SavedPayment { writes, transaction }).unwrap();
        drop(store);
        assert!(open(directory.path()).payment("finished").is_none());
        assert_eq!(payment_files(directory.path()), 0);
    }

    #[test]
    fn test_nothing_is_changed_while_a_payment_cannot_be_read() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(directory.path());
        store.save_command(&pointer_write(1, None)).unwrap();
        let state = ant_core::data::client::upload_state::UploadState::default();
        store.save_batch("batch", &SavedBatch { addresses: vec![[1; 32]], paid: Default::default(), state }).unwrap();
        let broken = directory.path().join("payments").join("broken.record");
        std::fs::write(&broken, b"damaged").unwrap();
        drop(store);

        // any write may be paid for, so none are resumed or accepted, and the batch is kept
        let store = try_open_when_released(directory.path(), 1024);
        assert!(store.closed_reason().unwrap().contains("paid for"), "{:?}", store.closed_reason());
        assert!(store.resumable().is_empty() && store.save_command(&pointer_write(2, None)).is_err());
        assert!(directory.path().join("batches").join("batch.record").exists());
        drop(store);
        std::fs::remove_file(broken).unwrap();
        assert_eq!(open(directory.path()).resumable().len(), 1);
    }
}
