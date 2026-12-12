use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use actix_web::web::Data;
use ant_core::data::client::batch::ChunkPaymentPlan;
use ant_core::data::client::merkle::PaymentMode;
use ant_core::data::client::upload::{UploadAdapter, UploadPayment, UploadRecord};
use ant_core::data::client::upload_state::UploadState;
use ant_core::data::{Client, DataChunk, Error, XorName};
use async_trait::async_trait;
use bytes::Bytes;
use evmlib::wallet::journal::SignedPayment;
use log::{info, warn};
use crate::client::payment_journal::{quote_payment, quotes_are_fresh, settle, PaymentChain, PaymentError, PaymentJournal};
use crate::client::queue_store::{QueueStore, SavedBatch};

/// Uploads a batch of chunks, paid for in one transaction, saving each step to the queue store.
///
/// ant-core drives the upload (`upload_records`): it quotes the chunks, has them paid for and
/// stores them with the proof of payment. Its state holds the quotes, the signed transaction and
/// the proofs, so running the upload again carries on from where it stopped, and only pays for
/// chunks that were not paid for before.
pub struct ChunkUpload {
    client: Data<Client>,
    chunks: Vec<DataChunk>,
    state: UploadState,
    journal: BatchJournal,
}

impl ChunkUpload {
    /// `chunks` must not repeat an address.
    pub fn new(client: Data<Client>, chunks: Vec<DataChunk>, store: Arc<QueueStore>) -> Self {
        let journal = BatchJournal::new(store, chunks.iter().map(|chunk| chunk.address).collect());
        Self { client, chunks, state: UploadState::default(), journal }
    }

    /// Uploads the chunks at `addresses`, or carries on doing so.
    pub async fn run(&mut self, addresses: &HashSet<XorName>) -> Result<(), Error> {
        let records = self.chunks.iter().enumerate()
            .filter(|(_, chunk)| addresses.contains(&chunk.address))
            .map(|(index, chunk)| UploadRecord { address: chunk.address, size: chunk.content.len() as u64, index })
            .collect();
        *self.journal.refusal.lock().unwrap() = None;
        let adapter = JournaledAdapter { client: &self.client, chunks: &self.chunks, journal: &self.journal };
        let result = self.client.upload_records(records, &mut self.state, &adapter, PaymentMode::Single).await.map(|_| ());
        if self.state.pending_payment.is_some() && signed_transaction(&self.state).is_none() {
            // the upload stopped before signing a payment, so there is none to follow up
            self.state.pending_payment = None;
        }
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
    refusal: Mutex<Option<String>>,
}

impl BatchJournal {
    fn new(store: Arc<QueueStore>, addresses: Vec<XorName>) -> Self {
        Self { store, id: format!("{:032x}", rand::random::<u128>()), addresses, paid: Mutex::new(HashSet::new()), refusal: Mutex::new(None) }
    }

    async fn save(&self, state: &UploadState) -> Result<(), String> {
        let batch = SavedBatch {
            addresses: self.addresses.clone(),
            paid: self.paid.lock().unwrap().clone(),
            state: state.clone(),
        };
        let id = self.id.clone();
        self.store.run(move |store| store.save_batch(&id, &batch)).await.map_err(|e| e.to_string())
    }

    async fn remove(self) {
        let Self { store, id, .. } = self;
        store.run(move |store| store.remove_batch(&id)).await;
    }

    fn may_be_paid(&self, state: &UploadState, address: &XorName) -> bool {
        self.paid.lock().unwrap().contains(address)
            || (signed_transaction(state).is_some()
                && state.pending_payment.as_ref().is_some_and(|payment| payment.addresses.contains(address)))
    }

    /// A payment error that trying again would not fix.
    fn refuse(&self, reason: String) -> Error {
        *self.refusal.lock().unwrap() = Some(reason.clone());
        Error::Payment(reason)
    }

    /// Pays for `plans`, or follows up the payment already signed for them.
    async fn pay(&self, chain: &impl PaymentChain, plans: &[ChunkPaymentPlan], state: &mut UploadState) -> Result<UploadPayment, Error> {
        let paid_before = plans.iter().find(|plan| self.paid.lock().unwrap().contains(&plan.address));
        if let (Some(plan), None) = (paid_before, signed_transaction(state)) {
            // ant-core would pay again for a chunk whose payment is too old to use
            return Err(self.refuse(format!(
                "chunk [{}] was already paid for, but too long ago to store: not paying again", hex::encode(plan.address))));
        }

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
fn signed_transaction(state: &UploadState) -> Option<SignedPayment> {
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
        let wallet = self.client.wallet()
            .ok_or_else(|| self.journal.refuse("wallet not configured: cannot pay for chunks".to_string()))?;
        let _wallet_lock = wallet.lock().await;
        self.journal.pay(wallet.as_ref(), plans, state).await
    }

    async fn reconcile_payment(&self, plans: &[ChunkPaymentPlan], state: &mut UploadState) -> Result<UploadPayment, Error> {
        self.submit_payment(plans, state).await
    }

    async fn checkpoint(&self, state: &UploadState, _: Option<&UploadPayment>) -> Result<(), Error> {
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
    use crate::client::payment_journal::tests::{confirmed, number, plan, FakeChain};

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
        BatchJournal::new(Arc::new(QueueStore::open(directory.path())), vec![A, B])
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

    #[tokio::test]
    async fn test_payment_is_saved_before_it_is_sent_and_followed_up_after_a_restart() {
        let directory = tempfile::tempdir().unwrap();
        let plans = [plan(A, SystemTime::now()), plan(B, SystemTime::now())];
        {
            // AntTP stops with the transaction sent, but not confirmed
            let journal = journal(&directory);
            let chain = FakeChain::new(vec![Err("connection reset")], vec![]);
            let mut state = awaiting_payment(&plans);
            assert!(journal.pay(&chain, &plans, &mut state).await.is_err());
            assert!(journal.may_be_paid(&state, &A));
        }

        let store = Arc::new(QueueStore::open(directory.path()));
        let mut batches = store.batches();
        let SavedBatch { addresses, paid, mut state } = batches.pop().unwrap();
        assert_eq!((addresses.clone(), paid.len()), (vec![A, B], 0));
        assert_eq!(signed_transaction(&state).as_ref().map(number), Some(1));

        let journal = BatchJournal::new(store, addresses);
        let chain = FakeChain::new(vec![], vec![confirmed(60)]);
        assert!(journal.pay(&chain, &plans, &mut state).await.is_ok());
        assert_eq!(*chain.prepared.lock().unwrap(), 0, "must not sign a second payment");
        assert!(chain.broadcast_numbers().is_empty());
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
        assert!(journal.pay(&chain, &plans, &mut awaiting_payment(&plans)).await.is_err());
        assert_eq!(chain.broadcast_numbers(), vec![1]);
    }

    #[tokio::test]
    async fn test_nothing_is_paid_if_the_payment_cannot_be_saved() {
        let directory = tempfile::tempdir().unwrap();
        // a file where the batches directory should be
        std::fs::write(directory.path().join("batches"), b"").unwrap();
        let journal = journal(&directory);
        let plans = [plan(A, SystemTime::now())];
        let mut state = awaiting_payment(&plans);
        let chain = FakeChain::new(vec![], vec![]);
        assert!(journal.pay(&chain, &plans, &mut state).await.is_err());
        assert!(chain.broadcast_numbers().is_empty());
        assert!(!journal.may_be_paid(&state, &A));
    }
}
