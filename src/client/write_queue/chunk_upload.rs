use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use ant_core::data::client::batch::ChunkPaymentPlan;
use ant_core::data::client::merkle::PaymentMode;
use ant_core::data::client::upload::{UploadAdapter, UploadPayment, UploadRecord};
use ant_core::data::client::upload_state::UploadState;
use ant_core::data::{Client, DataChunk, Error, XorName};
use async_trait::async_trait;
use bytes::Bytes;
use evmlib::wallet::journal::SignedPayment;
use log::{info, warn};
use crate::client::command::command_details::Stage;
use crate::client::write_queue::batch_stages::BatchStages;
use crate::client::write_queue::payment_journal::{quote_payment, quotes_are_fresh, settle, PaymentChain, PaymentError, PaymentJournal};
use crate::client::write_queue::queue_store::{QueueStore, SavedBatch};

/// Uploads a batch of chunks, paid for in one transaction, saving each step to the queue store.
///
/// ant-core drives the upload (`upload_records`): it quotes the chunks, has them paid for and
/// stores them with the proof of payment. Its state holds the quotes, the signed transaction and
/// the proofs, so running the upload again carries on from where it stopped, and only pays for
/// chunks that were not paid for before.
pub struct ChunkUpload {
    chunks: Vec<DataChunk>,
    state: UploadState,
    journal: BatchJournal,
}

impl ChunkUpload {
    /// `chunks` must not repeat an address.
    pub fn new(chunks: Vec<DataChunk>, store: Arc<QueueStore>) -> Self {
        let journal = BatchJournal::new(store, chunks.iter().map(|chunk| chunk.address).collect());
        Self { chunks, state: UploadState::default(), journal }
    }

    /// Carries on with a saved batch, to store `chunks` of it.
    pub fn resume(id: String, saved: SavedBatch, chunks: Vec<DataChunk>, store: Arc<QueueStore>) -> Self {
        let SavedBatch { addresses, paid, state } = saved;
        let journal = BatchJournal { id, paid: Mutex::new(paid), ..BatchJournal::new(store, addresses) };
        let mut upload = Self { chunks, state, journal };
        upload.forget_unsigned_payment();
        upload
    }

    /// Drops a payment that was started but not signed, as there is nothing to follow up. ant-core
    /// would otherwise make it first, whatever chunks are asked for.
    fn forget_unsigned_payment(&mut self) {
        if signed_transaction(&self.state).is_none() {
            self.state.pending_payment = None;
        }
    }

    pub fn id(&self) -> &str {
        &self.journal.id
    }

    /// The batch as it is saved to disk.
    pub fn saved(&self) -> SavedBatch {
        self.journal.saved(&self.state)
    }

    /// Uploads the chunks at `addresses`, or carries on doing so, showing `stages` how far it has got.
    pub async fn run(&mut self, client: &Client, addresses: &HashSet<XorName>, stages: &BatchStages) -> Result<(), Error> {
        let records = self.chunks.iter().enumerate()
            .filter(|(_, chunk)| addresses.contains(&chunk.address))
            .map(|(index, chunk)| UploadRecord { address: chunk.address, size: chunk.content.len() as u64, index })
            .collect();
        *self.journal.refusal.lock().unwrap() = None;
        stages.set(Stage::Quoting);
        let adapter = JournaledAdapter { client, chunks: &self.chunks, journal: &self.journal, stages };
        let result = client.upload_records(records, &mut self.state, &adapter, PaymentMode::Single).await.map(|_| ());
        self.forget_unsigned_payment();
        result
    }

    /// Whether the chunk was paid for, or may have been: if so, it must not be sent in another batch.
    pub fn may_be_paid(&self, address: &XorName) -> bool {
        self.journal.may_be_paid(&self.state, address)
    }

    /// Whether a payment was signed, but it is not known yet if it was made.
    pub fn payment_is_unknown(&self) -> bool {
        signed_transaction(&self.state).is_some()
    }

    /// Whether the payment that is not known to have been made is too old for storers to accept.
    pub fn payment_is_stale(&self) -> bool {
        self.journal.payment_is_stale.load(Ordering::Relaxed)
    }

    /// Why paying failed in the last run, if paying again would fail the same way. ant-core's own
    /// error does not always tell, e.g. if other chunks of the batch were already stored.
    pub fn payment_refusal(&self) -> Option<String> {
        self.journal.refusal.lock().unwrap().clone()
    }

    /// Deletes the saved progress, once nothing paid for is left to store.
    pub async fn finish(self) {
        self.journal.remove().await;
    }
}

/// Saves how far paying for a batch has got.
struct BatchJournal {
    store: Arc<QueueStore>,
    id: String,
    addresses: Vec<XorName>,
    paid: Mutex<HashSet<XorName>>,
    /// Chunks that were paid for too long ago to store.
    expired: Mutex<HashSet<XorName>>,
    refusal: Mutex<Option<String>>,
    payment_is_stale: AtomicBool,
}

impl BatchJournal {
    fn new(store: Arc<QueueStore>, addresses: Vec<XorName>) -> Self {
        Self { store, id: format!("{:032x}", rand::random::<u128>()), addresses, paid: Default::default(), expired: Default::default(), refusal: Default::default(), payment_is_stale: Default::default() }
    }

    fn saved(&self, state: &UploadState) -> SavedBatch {
        SavedBatch { addresses: self.addresses.clone(), paid: self.paid.lock().unwrap().clone(), state: state.clone() }
    }

    async fn save(&self, state: &UploadState) -> Result<(), String> {
        let batch = self.saved(state);
        let id = self.id.clone();
        self.store.run(move |store| store.save_batch(&id, &batch)).await.map_err(|e| e.to_string())
    }

    async fn remove(self) {
        let Self { store, id, .. } = self;
        store.run(move |store| store.remove_batch(&id)).await;
    }

    fn may_be_paid(&self, state: &UploadState, address: &XorName) -> bool {
        !self.expired.lock().unwrap().contains(address) && self.saved(state).may_be_paid(address)
    }

    /// A payment error that trying again would not fix.
    fn refuse(&self, reason: String) -> Error {
        *self.refusal.lock().unwrap() = Some(reason.clone());
        Error::Payment(reason)
    }

    /// Pays for `plans`, or follows up the payment already signed for them.
    async fn pay(&self, chain: &impl PaymentChain, plans: &[ChunkPaymentPlan], state: &mut UploadState) -> Result<UploadPayment, Error> {
        let paid_before: Vec<XorName> = plans.iter().map(|plan| plan.address)
            .filter(|address| self.paid.lock().unwrap().contains(address)).collect();
        if !paid_before.is_empty() && signed_transaction(state).is_none() {
            // ant-core would pay again for a chunk whose payment is too old to use
            let count = paid_before.len();
            self.expired.lock().unwrap().extend(paid_before);
            return Err(self.refuse(format!(
                "[{}] chunks were already paid for, but too long ago to store: not paying again unless they are sent again", count)));
        }

        self.payment_is_stale.store(!quotes_are_fresh(plans), Ordering::Relaxed);
        let mut transaction = StateJournal { journal: self, state, plans };
        let receipt = settle(chain, &quote_payment(plans), &mut transaction).await.map_err(|error| match error {
            // classed as a transient error by `CommandError::before_payment`
            PaymentError::NotPaid { reason, retry: true } => Error::Network(format!("not paid: {}", reason)),
            PaymentError::NotPaid { reason, .. } => self.refuse(format!("not paid: {}", reason)),
            PaymentError::Unknown(reason) => Error::Payment(format!("payment outcome not known yet: {}", reason)),
        })?;
        info!("paid for [{}] chunks in transaction [{}] ({} atto)", plans.len(), receipt.transaction_hash, receipt.amount);

        // saved along with the proofs, by the checkpoint ant-core makes next
        self.paid.lock().unwrap().extend(plans.iter().map(|plan| plan.address));
        let transactions: HashMap<_, _> = plans.iter()
            .flat_map(|plan| plan.payment.quotes.iter())
            .filter(|quote| !quote.amount.is_zero())
            .map(|quote| (quote.quote_hash, receipt.transaction_hash))
            .collect();
        Ok(UploadPayment { transactions, amount: receipt.amount, gas: receipt.gas_cost_wei })
    }
}

/// The signed transaction in ant-core's upload state, kept as its payment's only submission.
pub fn signed_transaction(state: &UploadState) -> Option<SignedPayment> {
    let submission = state.pending_payment.as_ref()?.submissions.first()?;
    serde_json::from_value(submission.clone()).ok()
}

struct StateJournal<'a> {
    journal: &'a BatchJournal,
    state: &'a mut UploadState,
    plans: &'a [ChunkPaymentPlan],
}

#[async_trait]
impl PaymentJournal for StateJournal<'_> {
    fn transaction(&self) -> Option<SignedPayment> {
        signed_transaction(self.state)
    }

    async fn save(&mut self, transaction: Option<SignedPayment>) -> Result<(), String> {
        match transaction {
            Some(transaction) => {
                let submission = serde_json::to_value(transaction).map_err(|e| e.to_string())?;
                let payment = self.state.pending_payment.as_mut().ok_or("no payment was started")?;
                payment.submissions = vec![submission];
            }
            None => self.state.pending_payment = None,
        }
        self.journal.save(self.state).await
    }

    fn quotes_are_fresh(&self) -> bool {
        quotes_are_fresh(self.plans)
    }
}

/// What ant-core needs from AntTP to upload a batch.
struct JournaledAdapter<'a> {
    client: &'a Client,
    chunks: &'a [DataChunk],
    journal: &'a BatchJournal,
    stages: &'a BatchStages,
}

impl JournaledAdapter<'_> {
    async fn pay_with_wallet(&self, plans: &[ChunkPaymentPlan], state: &mut UploadState) -> Result<UploadPayment, Error> {
        let wallet = self.client.wallet()
            .ok_or_else(|| self.journal.refuse("wallet not configured: cannot pay for chunks".to_string()))?;
        let _wallet_lock = wallet.lock().await;
        self.journal.pay(wallet.as_ref(), plans, state).await
    }
}

#[async_trait]
impl UploadAdapter for JournaledAdapter<'_> {
    async fn load(&self, record: UploadRecord) -> Result<Bytes, Error> {
        self.chunks.get(record.index)
            .map(|chunk| chunk.content.clone())
            .ok_or_else(|| Error::InvalidData("chunk missing from its batch".to_string()))
    }

    async fn pay(&self, _: &[ChunkPaymentPlan]) -> Result<UploadPayment, Error> {
        // never called, as `submit_payment` is implemented
        Err(Error::Payment("payments must be journaled".to_string()))
    }

    async fn submit_payment(&self, plans: &[ChunkPaymentPlan], state: &mut UploadState) -> Result<UploadPayment, Error> {
        // a payment signed earlier is followed up rather than made
        self.stages.set(if signed_transaction(state).is_some() { Stage::CheckingPayment } else { Stage::Paying });
        self.pay_with_wallet(plans, state).await
    }

    async fn reconcile_payment(&self, plans: &[ChunkPaymentPlan], state: &mut UploadState) -> Result<UploadPayment, Error> {
        self.stages.set(Stage::CheckingPayment);
        self.pay_with_wallet(plans, state).await
    }

    async fn checkpoint(&self, state: &UploadState, payment: Option<&UploadPayment>) -> Result<(), Error> {
        // made with the payment once the chunks are paid for, before they are stored
        if payment.is_some() {
            self.stages.set(Stage::Storing);
            self.stages.paid(&self.journal.id, &self.journal.paid.lock().unwrap());
        }
        match self.journal.save(state).await {
            // about to pay, which is only safe if it can be recorded
            Err(e) if state.pending_payment.is_some() => Err(self.journal.refuse(format!("not paid: cannot save the payment: {}", e))),
            Err(e) => {
                // anything paid for should still be stored, and the state is also held in memory
                warn!("cannot save the progress of a chunk batch: {}", e);
                Ok(())
            }
            Ok(()) => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};
    use ant_core::data::client::upload_state::PaymentAttempt;
    use evmlib::wallet::journal::PaymentStatus;
    use crate::client::write_queue::payment_journal::tests::{confirmed, kill_at_each_step, plan, transaction, CrashingChain, FakeChain};
    use crate::client::write_queue::queue_store::{SavedCommand, SavedWrite};

    const A: XorName = [1; 32];
    const B: XorName = [2; 32];

    /// The state ant-core hands over when it wants `plans` paid for.
    fn awaiting_payment(plans: &[ChunkPaymentPlan]) -> UploadState {
        let mut state = UploadState::default();
        plans.iter().for_each(|plan| state.prepare(plan.clone()));
        state.pending_payment = Some(PaymentAttempt {
            merkle: false,
            addresses: plans.iter().map(|plan| plan.address).collect(),
            submissions: vec![],
            receipt: None,
        });
        state
    }

    fn journal(directory: &tempfile::TempDir) -> BatchJournal {
        BatchJournal::new(Arc::new(QueueStore::open(directory.path(), 1024)), vec![A, B])
    }

    #[tokio::test]
    async fn test_batch_is_paid_for_in_one_transaction() {
        let directory = tempfile::tempdir().unwrap();
        let journal = journal(&directory);
        let plans = [plan(A, SystemTime::now()), plan(B, SystemTime::now())];
        let mut state = awaiting_payment(&plans);
        let chain = FakeChain::new(vec![], vec![confirmed(60)]);

        let payment = journal.pay(&chain, &plans, &mut state).await.unwrap();
        assert_eq!(chain.broadcast_numbers(), vec![1]);
        for plan in &plans {
            assert!(plan.proof(&payment.transactions).is_ok());
        }
        assert!(journal.may_be_paid(&state, &A) && journal.may_be_paid(&state, &B));
    }

    /// Pays for a batch of two queued chunks, as a fresh upload does.
    async fn pay_for_queued_chunks(directory: &std::path::Path, chain: &CrashingChain) {
        let store = Arc::new(QueueStore::open(directory, 1024));
        let chunks = [1, 2].map(|byte| DataChunk::from_content(Bytes::from(vec![byte; 8])));
        let addresses = chunks.iter().map(|chunk| chunk.address).collect::<Vec<_>>();
        if store.commands().is_empty() {
            let write = SavedWrite::PublicData { address: addresses[0], chunks: addresses.clone(), size: 0 };
            store.add_command(&SavedCommand::new(1, write), &chunks).unwrap();
        }
        let journal = BatchJournal::new(store, addresses.clone());
        let plans: Vec<_> = addresses.iter().map(|address| plan(*address, SystemTime::now())).collect();
        pay_and_record(&journal, chain, &plans, awaiting_payment(&plans)).await;
    }

    /// Pays, then saves the proofs, as ant-core does.
    async fn pay_and_record(journal: &BatchJournal, chain: &CrashingChain, plans: &[ChunkPaymentPlan], mut state: UploadState) {
        let payment = journal.pay(chain, plans, &mut state).await.unwrap();
        state.confirm(&journal.addresses, &payment.transactions, SystemTime::now()).unwrap();
        state.pending_payment = None;
        journal.save(&state).await.unwrap();
        chain.reached("paid");
    }

    #[test]
    fn test_batch_is_paid_for_once_if_killed_at_any_step() {
        kill_at_each_step("client::write_queue::chunk_upload::tests::test_batch_is_paid_for_once_if_killed_at_any_step", pay_for_queued_chunks, async |directory, chain, step| {
            let store = Arc::new(QueueStore::open(directory, 1024));
            let command = store.resumable().pop().unwrap();
            let SavedWrite::PublicData { chunks: addresses, .. } = command.write else { panic!("wrong write") };
            let Some(batch) = store.unfinished.get(&addresses[0]) else {
                // no payment was saved, so the chunks go in a new batch
                assert!(["signing", "signed"].contains(&step), "lost track of a payment at step [{}]", step);
                drop(store);
                return pay_for_queued_chunks(directory, chain).await;
            };

            assert!(Arc::ptr_eq(&batch, &store.unfinished.get(&addresses[1]).unwrap()));
            let progress = batch.progress.lock().await;
            let upload = ChunkUpload::resume(batch.id.clone(), progress.saved.clone(), vec![], store.clone());
            if signed_transaction(&upload.state).is_some() {
                let plans: Vec<_> = addresses.iter().map(|address| upload.state.retained_plan(address, 8, SystemTime::now()).unwrap()).collect();
                pay_and_record(&upload.journal, chain, &plans, upload.state.clone()).await;
            } else {
                assert_eq!(step, "paid");
                assert!(addresses.iter().all(|address| upload.state.is_paid(address, SystemTime::now())), "must have kept the proofs");
            }
            upload.finish().await;
            assert!(std::fs::read_dir(directory.join("batches")).unwrap().next().is_none());
        });
    }

    #[tokio::test]
    async fn test_old_payment_that_was_never_sent_is_stale() {
        let directory = tempfile::tempdir().unwrap();
        for (age, is_stale) in [(Duration::ZERO, false), (Duration::from_secs(25 * 60 * 60), true)] {
            let journal = journal(&directory);
            let plans = [plan(A, SystemTime::now() - age)];
            let mut state = awaiting_payment(&plans);
            // signed by an earlier run
            state.pending_payment.as_mut().unwrap().submissions = vec![serde_json::to_value(transaction(7)).unwrap()];
            let chain = FakeChain::new(vec![Err("connection reset")], vec![]);
            assert!(journal.pay(&chain, &plans, &mut state).await.is_err());
            assert_eq!(journal.payment_is_stale.load(Ordering::Relaxed), is_stale);
            assert_eq!(chain.broadcast_numbers().is_empty(), is_stale);
            assert!(journal.may_be_paid(&state, &A));
        }
    }

    #[test]
    fn test_resumed_batch_forgets_a_payment_that_was_not_signed() {
        let saved = SavedBatch { addresses: vec![A, B], paid: HashSet::from([A]), state: awaiting_payment(&[plan(B, SystemTime::now())]) };
        let upload = ChunkUpload::resume("batch".to_string(), saved, vec![], Arc::new(QueueStore::closed("unused")));
        assert!(upload.state.pending_payment.is_none());
        assert!(upload.may_be_paid(&A) && !upload.may_be_paid(&B));
    }

    #[tokio::test]
    async fn test_refused_payment_leaves_chunks_unpaid() {
        let directory = tempfile::tempdir().unwrap();
        let journal = journal(&directory);
        let plans = [plan(A, SystemTime::now())];

        let mut state = awaiting_payment(&plans);
        let chain = FakeChain { prepare_error: Some("no funds".to_string()), ..Default::default() };
        assert!(matches!(journal.pay(&chain, &plans, &mut state).await, Err(Error::Payment(_))));
        assert!(!journal.may_be_paid(&state, &A));
        assert!(journal.refusal.lock().unwrap().take().is_some_and(|reason| reason.contains("no funds")));

        let mut state = awaiting_payment(&plans);
        let chain = FakeChain::new(vec![], vec![Ok(PaymentStatus::Reverted)]);
        assert!(matches!(journal.pay(&chain, &plans, &mut state).await, Err(Error::Payment(_))));
        assert!(journal.refusal.lock().unwrap().take().is_some(), "each reverted payment costs gas");

        let mut state = awaiting_payment(&plans);
        let chain = FakeChain::new(vec![], vec![Ok(PaymentStatus::Replaced { transaction_hash: [1; 32].into() })]);
        assert!(matches!(journal.pay(&chain, &plans, &mut state).await, Err(Error::Network(_))));
        assert!(journal.refusal.lock().unwrap().is_none());
        assert!(!journal.may_be_paid(&state, &A));
    }

    #[tokio::test]
    async fn test_chunk_is_never_paid_for_twice() {
        let directory = tempfile::tempdir().unwrap();
        let journal = journal(&directory);
        let plans = [plan(A, SystemTime::now() - Duration::from_secs(60))];
        let chain = FakeChain::new(vec![], vec![confirmed(30), confirmed(30)]);
        journal.pay(&chain, &plans, &mut awaiting_payment(&plans)).await.unwrap();

        // ant-core asks again, as it does once a proof has expired
        let mut state = awaiting_payment(&plans);
        assert!(journal.may_be_paid(&state, &A));
        assert!(journal.pay(&chain, &plans, &mut state).await.is_err());
        assert_eq!(chain.broadcast_numbers(), vec![1]);
        // the payment is of no more use, so the chunk is given up on rather than kept for good
        assert!(!journal.may_be_paid(&state, &A));
    }

    #[tokio::test]
    async fn test_nothing_is_paid_if_the_payment_cannot_be_saved() {
        let directory = tempfile::tempdir().unwrap();
        let journal = journal(&directory);
        // a file where the batches directory should be
        std::fs::remove_dir(directory.path().join("batches")).unwrap();
        std::fs::write(directory.path().join("batches"), b"").unwrap();
        let plans = [plan(A, SystemTime::now())];
        let mut state = awaiting_payment(&plans);
        let chain = FakeChain::new(vec![], vec![]);
        assert!(journal.pay(&chain, &plans, &mut state).await.is_err());
        assert!(chain.broadcast_numbers().is_empty());
        assert!(!journal.may_be_paid(&state, &A));
    }
}
