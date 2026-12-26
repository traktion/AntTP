use std::time::{Duration, SystemTime};
use ant_core::data::client::batch::ChunkPaymentPlan;
use async_trait::async_trait;
use evmlib::wallet::journal::{PaymentReceipt, PaymentRequest, PaymentStatus, SignedPayment};
use evmlib::wallet::Wallet;
use log::{debug, warn};
use tokio::time::{sleep, timeout, Instant};

/// How long to wait for a payment to be confirmed before giving up for now.
const CONFIRMATION_TIMEOUT: Duration = Duration::from_secs(30);

/// How long to wait between checks on a payment.
const CONFIRMATION_INTERVAL: Duration = Duration::from_secs(1);

/// Storers refuse quotes over 24 hours old. A payment is not sent when its quotes are within 5
/// minutes of that, which leaves time to store what it pays for.
const MAX_QUOTE_AGE: Duration = Duration::from_secs(24 * 60 * 60 - 5 * 60);

/// How long to keep following up a payment whose outcome is not known. A payment that another
/// transaction took the place of is only known to have failed once the chain is final, which
/// takes about 15 minutes or more on Arbitrum.
const FINALITY_TIMEOUT: Duration = Duration::from_secs(60 * 60);

/// The longest wait between follow-ups of a payment whose outcome is not known.
const MAX_FOLLOW_UP_INTERVAL: Duration = Duration::from_secs(60);

/// Spaces out the follow-ups of a payment whose outcome is not known.
pub struct FollowUps {
    deadline: Instant,
    count: u64,
}

impl FollowUps {
    pub fn new() -> Self {
        Self { deadline: Instant::now() + FINALITY_TIMEOUT, count: 0 }
    }

    /// Waits until the next follow-up is due. Returns false once it is time to give up for now.
    pub async fn wait(&mut self) -> bool {
        if Instant::now() >= self.deadline {
            return false;
        }
        self.count += 1;
        sleep(Duration::from_secs(self.count * self.count).min(MAX_FOLLOW_UP_INTERVAL)).await;
        true
    }
}

/// Where a payment's signed transaction is saved, so a payment that may have been made is
/// followed up rather than made again.
#[async_trait]
pub trait PaymentJournal: Send {
    /// The transaction signed earlier, if any. It may have been broadcast.
    fn transaction(&self) -> Option<SignedPayment>;

    /// Saves the transaction to disk, or forgets it once it can never be mined.
    async fn save(&mut self, transaction: Option<SignedPayment>) -> Result<(), String>;

    /// Whether storers still accept the quotes being paid for.
    fn quotes_are_fresh(&self) -> bool;
}

#[derive(Clone, Debug, PartialEq)]
pub enum PaymentError {
    /// Nothing was paid, and nothing will be: the journal holds no transaction.
    NotPaid { reason: String, retry: bool },
    /// The payment was made, or may yet be. The journal keeps the transaction, so calling
    /// [`settle`] again follows it up.
    Unknown(String),
}

/// The parts of the wallet that a payment needs.
#[async_trait]
pub trait PaymentChain: Send + Sync {
    /// Held while a payment is made, as each transaction takes the wallet's next nonce.
    async fn lock(&self) -> Box<dyn Send + '_>;
    async fn prepare(&self, request: &PaymentRequest) -> Result<SignedPayment, String>;
    async fn broadcast(&self, payment: &SignedPayment, request: &PaymentRequest) -> Result<(), String>;
    async fn observe(&self, payment: &SignedPayment, request: &PaymentRequest) -> Result<PaymentStatus, String>;
}

#[async_trait]
impl PaymentChain for Wallet {
    async fn lock(&self) -> Box<dyn Send + '_> {
        Box::new(Wallet::lock(self).await)
    }

    async fn prepare(&self, request: &PaymentRequest) -> Result<SignedPayment, String> {
        self.prepare_payment(request).await
    }

    async fn broadcast(&self, payment: &SignedPayment, request: &PaymentRequest) -> Result<(), String> {
        self.broadcast_payment(payment, request).await.map(|_| ())
    }

    async fn observe(&self, payment: &SignedPayment, request: &PaymentRequest) -> Result<PaymentStatus, String> {
        self.observe_payment(payment, request).await
    }
}

/// Pays `request` at most once, however often this is called with the same journal.
///
/// The transaction is signed, saved and only then broadcast. If the journal already holds a
/// transaction, that one is checked and, if needed, sent again, which cannot pay twice. Another is
/// only signed once the first is known to be impossible to mine.
///
/// The caller must hold the wallet's lock, as the transaction takes the wallet's next nonce.
pub async fn settle(chain: &(impl PaymentChain + ?Sized), request: &PaymentRequest, journal: &mut impl PaymentJournal) -> Result<PaymentReceipt, PaymentError> {
    let (transaction, sent) = match journal.transaction() {
        Some(transaction) => {
            debug!("following up a payment signed earlier");
            (transaction, false)
        }
        None => {
            let transaction = sign(chain, request, journal).await?;
            // Any error is unclear, even "nonce too low": that is also the answer when an earlier
            // try at sending it timed out but got through. Only `observe` can tell the two apart.
            chain.broadcast(&transaction, request).await.map_err(PaymentError::Unknown)?;
            (transaction, true)
        }
    };

    let outcome = timeout(CONFIRMATION_TIMEOUT, follow_up(chain, request, journal, &transaction, sent)).await;
    match outcome {
        Err(_) => Err(PaymentError::Unknown(format!("payment not confirmed within {:?}", CONFIRMATION_TIMEOUT))),
        Ok(Err(reason)) => Err(PaymentError::Unknown(reason)),
        Ok(Ok(PaymentStatus::Confirmed(receipt))) => Ok(receipt),
        Ok(Ok(PaymentStatus::Reverted)) => {
            forget(journal).await;
            // it would likely fail again, and each failure costs gas
            Err(PaymentError::NotPaid { reason: "payment reverted".to_string(), retry: false })
        }
        Ok(Ok(PaymentStatus::Replaced { transaction_hash })) => {
            forget(journal).await;
            Err(PaymentError::NotPaid { reason: format!("transaction [{}] took the place of the payment", transaction_hash), retry: true })
        }
        Ok(Ok(status)) => Err(PaymentError::Unknown(format!("payment is not final yet: {:?}", status))),
    }
}

async fn sign(chain: &(impl PaymentChain + ?Sized), request: &PaymentRequest, journal: &mut impl PaymentJournal) -> Result<SignedPayment, PaymentError> {
    let not_paid = |reason| PaymentError::NotPaid { reason, retry: false };
    if !journal.quotes_are_fresh() {
        return Err(PaymentError::NotPaid { reason: "quotes expired before paying".to_string(), retry: true });
    }
    let transaction = chain.prepare(request).await.map_err(not_paid)?;
    // not broadcast unless it is saved, or a crash could lose track of the payment
    if let Err(reason) = journal.save(Some(transaction.clone())).await {
        forget(journal).await;
        return Err(not_paid(format!("cannot save the payment before sending it: {}", reason)));
    }
    Ok(transaction)
}

/// Waits for the transaction to be settled one way or another, sending it again (the same
/// transaction, so it cannot pay twice) if it is not known to have been sent.
async fn follow_up(chain: &(impl PaymentChain + ?Sized), request: &PaymentRequest, journal: &impl PaymentJournal,
                   transaction: &SignedPayment, mut sent: bool) -> Result<PaymentStatus, String> {
    loop {
        match chain.observe(transaction, request).await? {
            PaymentStatus::Pending => {}
            status => return Ok(status),
        }
        if !sent {
            if !journal.quotes_are_fresh() {
                return Err("quotes expired before the payment was confirmed".to_string());
            }
            chain.broadcast(transaction, request).await?;
            sent = true;
        }
        sleep(CONFIRMATION_INTERVAL).await;
    }
}

/// Forgets a transaction that can never be mined. If this cannot be saved, following the
/// transaction up later comes to the same conclusion.
async fn forget(journal: &mut impl PaymentJournal) {
    if let Err(e) = journal.save(None).await {
        warn!("cannot save that a payment was not made: {}", e);
    }
}

/// The payment for `plans`, in one transaction.
pub fn quote_payment(plans: &[ChunkPaymentPlan]) -> PaymentRequest {
    PaymentRequest::Quotes(plans.iter()
        .flat_map(|plan| plan.payment.quotes.iter())
        .filter(|quote| !quote.amount.is_zero())
        .map(|quote| (quote.quote_hash, quote.rewards_address, quote.amount))
        .collect())
}

/// Whether storers will still accept the quotes in `plans` once they are paid for.
pub fn quotes_are_fresh(plans: &[ChunkPaymentPlan]) -> bool {
    let now = SystemTime::now();
    plans.iter().flat_map(|plan| plan.peer_quotes.iter())
        // a quote from the future comes from a peer with a fast clock: it is not old yet
        .all(|(_, quote)| now.duration_since(quote.timestamp).map_or(true, |age| age <= MAX_QUOTE_AGE))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use evmlib::common::{Address, Amount, QuoteHash, TxHash};
    use evmlib::{EncodedPeerId, PaymentQuote};
    use ant_core::data::SingleNodeQuotePayment;
    use ant_core::data::XorName;

    /// A chain that answers from a script, and records which transactions were sent.
    #[derive(Default)]
    pub struct FakeChain {
        pub prepared: Mutex<u8>,
        pub prepare_error: Option<String>,
        /// The most quotes the wallet can pay for at once, if it is limited.
        pub most_quotes: Option<usize>,
        pub broadcasts: Mutex<Vec<SignedPayment>>,
        pub broadcast_results: Mutex<VecDeque<Result<(), String>>>,
        pub statuses: Mutex<VecDeque<Result<PaymentStatus, String>>>,
    }

    impl FakeChain {
        pub fn new(broadcast_results: Vec<Result<(), &str>>, statuses: Vec<Result<PaymentStatus, String>>) -> Self {
            Self {
                broadcast_results: Mutex::new(broadcast_results.into_iter().map(|r| r.map_err(str::to_string)).collect()),
                statuses: Mutex::new(statuses.into()),
                ..Default::default()
            }
        }

        pub fn broadcast_numbers(&self) -> Vec<u8> {
            self.broadcasts.lock().unwrap().iter().map(number).collect()
        }
    }

    pub fn transaction(number: u8) -> SignedPayment {
        serde_json::from_value(serde_json::json!({ "raw": [number] })).unwrap()
    }

    pub fn number(transaction: &SignedPayment) -> u8 {
        serde_json::to_value(transaction).unwrap()["raw"][0].as_u64().unwrap() as u8
    }

    pub fn confirmed(amount: u64) -> Result<PaymentStatus, String> {
        Ok(PaymentStatus::Confirmed(PaymentReceipt {
            transaction_hash: TxHash::from([9; 32]), amount: Amount::from(amount), winner_pool: None, gas_cost_wei: 1,
        }))
    }

    /// A plan to pay 30 for the record at `address`: three times the price, as ant-core does.
    pub fn plan(address: XorName, quoted_at: SystemTime) -> ChunkPaymentPlan {
        let quote = PaymentQuote {
            content: xor_name::XorName(address),
            timestamp: quoted_at,
            price: Amount::from(10),
            rewards_address: Address::from([1; 20]),
            pub_key: vec![1],
            signature: vec![2],
            committed_key_count: 0,
            commitment_pin: None,
        };
        ChunkPaymentPlan {
            address,
            data_size: 8,
            quoted_peers: vec![],
            payment: SingleNodeQuotePayment::from_quotes(vec![quote.clone()]).unwrap(),
            peer_quotes: vec![(EncodedPeerId::new([3; 32]), quote)],
            commitment_sidecars: vec![],
        }
    }

    #[async_trait]
    impl PaymentChain for FakeChain {
        async fn lock(&self) -> Box<dyn Send + '_> {
            Box::new(())
        }

        async fn prepare(&self, request: &PaymentRequest) -> Result<SignedPayment, String> {
            if let (Some(most), PaymentRequest::Quotes(quotes)) = (self.most_quotes, request) && quotes.len() > most {
                return Err("not enough tokens".to_string());
            }
            if let Some(error) = &self.prepare_error {
                return Err(error.clone());
            }
            let mut prepared = self.prepared.lock().unwrap();
            *prepared += 1;
            Ok(transaction(*prepared))
        }

        async fn broadcast(&self, payment: &SignedPayment, _: &PaymentRequest) -> Result<(), String> {
            self.broadcasts.lock().unwrap().push(payment.clone());
            self.broadcast_results.lock().unwrap().pop_front().unwrap_or(Ok(()))
        }

        async fn observe(&self, _: &SignedPayment, _: &PaymentRequest) -> Result<PaymentStatus, String> {
            self.statuses.lock().unwrap().pop_front().unwrap_or(Ok(PaymentStatus::Pending))
        }
    }

    /// Points in a payment where [`CrashingChain`] can kill the process, in order.
    pub const CRASH_STEPS: [&str; 6] = ["signing", "signed", "sending", "sent", "confirmed", "paid"];
    const CRASH_STEP: &str = "ANTTP_TEST_CRASH_STEP";
    const CRASH_DIRECTORY: &str = "ANTTP_TEST_CRASH_DIRECTORY";

    /// A chain kept in files, so it outlives the process: like the real one, it remembers what was
    /// sent after AntTP is killed. Every transaction takes the same nonce, so only one can be mined.
    pub struct CrashingChain {
        directory: std::path::PathBuf,
        crash_step: Option<String>,
    }

    impl CrashingChain {
        pub fn new(directory: &std::path::Path, crash_step: Option<String>) -> Self {
            Self { directory: directory.to_path_buf(), crash_step }
        }

        /// Kills the process, with no clean-up, if it is to stop at `step`.
        pub fn reached(&self, step: &str) {
            if self.crash_step.as_deref() == Some(step) {
                std::process::abort();
            }
        }

        fn numbers(&self, file: &str) -> Vec<u8> {
            std::fs::read(self.directory.join(file)).unwrap_or_default()
        }

        /// The transactions that were signed.
        pub fn signed(&self) -> Vec<u8> {
            self.numbers("chain-signed")
        }

        /// The transactions that were sent, without repeats.
        pub fn sent(&self) -> Vec<u8> {
            self.numbers("chain-sent")
        }
    }

    #[async_trait]
    impl PaymentChain for CrashingChain {
        async fn lock(&self) -> Box<dyn Send + '_> {
            Box::new(())
        }

        async fn prepare(&self, _: &PaymentRequest) -> Result<SignedPayment, String> {
            self.reached("signing");
            let mut signed = self.signed();
            let number = signed.len() as u8 + 1;
            signed.push(number);
            std::fs::write(self.directory.join("chain-signed"), signed).unwrap();
            self.reached("signed");
            Ok(transaction(number))
        }

        async fn broadcast(&self, payment: &SignedPayment, _: &PaymentRequest) -> Result<(), String> {
            self.reached("sending");
            let mut sent = self.sent();
            if !sent.contains(&number(payment)) {
                sent.push(number(payment));
                std::fs::write(self.directory.join("chain-sent"), sent).unwrap();
            }
            self.reached("sent");
            Ok(())
        }

        async fn observe(&self, payment: &SignedPayment, _: &PaymentRequest) -> Result<PaymentStatus, String> {
            match self.sent().first() {
                Some(sent) if *sent == number(payment) => {
                    self.reached("confirmed");
                    confirmed(30)
                }
                Some(_) => Ok(PaymentStatus::Replaced { transaction_hash: TxHash::from([1; 32]) }),
                None => Ok(PaymentStatus::Pending),
            }
        }
    }

    /// Kills a process at each step of a payment, then checks what a restart makes of it.
    ///
    /// `test` is the full name of the test calling this. It is run again in a process of its own for
    /// each step, where `pay` is called and killed. `resume` then has to finish the payment.
    pub fn kill_at_each_step(test: &str, pay: impl AsyncFn(&std::path::Path, &std::sync::Arc<CrashingChain>), resume: impl AsyncFn(&std::path::Path, &std::sync::Arc<CrashingChain>, &str)) {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().start_paused(true).build().unwrap();
        if let (Ok(step), Ok(directory)) = (std::env::var(CRASH_STEP), std::env::var(CRASH_DIRECTORY)) {
            let directory = std::path::PathBuf::from(directory);
            runtime.block_on(pay(&directory, &std::sync::Arc::new(CrashingChain::new(&directory, Some(step.clone())))));
            panic!("did not crash at step [{}]", step);
        }
        for step in CRASH_STEPS {
            let directory = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([test, "--exact", "--nocapture"])
                .env(CRASH_STEP, step).env(CRASH_DIRECTORY, directory.path())
                .output().unwrap();
            let text = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success() && !text.contains("panicked"), "not killed at step [{}]: {}", step, text);
            assert_eq!(String::from_utf8_lossy(&output.stdout).matches("running 1 test").count(), 1, "wrong test name");

            let chain = std::sync::Arc::new(CrashingChain::new(directory.path(), None));
            runtime.block_on(resume(directory.path(), &chain, step));
            assert_eq!(chain.sent().len(), 1, "must be paid exactly once after a crash at step [{}]", step);
            // a transaction that was signed but not saved is lost, which is safe as it was not sent
            let signed = if step == "signed" { 2 } else { 1 };
            assert_eq!(chain.signed().len(), signed, "after a crash at step [{}]", step);
        }
    }

    struct MemoryJournal {
        transaction: Option<SignedPayment>,
        fresh: bool,
        can_save: bool,
    }

    impl MemoryJournal {
        fn new(transaction: Option<SignedPayment>) -> Self {
            Self { transaction, fresh: true, can_save: true }
        }
    }

    #[async_trait]
    impl PaymentJournal for MemoryJournal {
        fn transaction(&self) -> Option<SignedPayment> {
            self.transaction.clone()
        }

        async fn save(&mut self, transaction: Option<SignedPayment>) -> Result<(), String> {
            self.transaction = transaction;
            if self.can_save { Ok(()) } else { Err("disk full".to_string()) }
        }

        fn quotes_are_fresh(&self) -> bool {
            self.fresh
        }
    }

    fn request() -> PaymentRequest {
        PaymentRequest::Quotes(vec![(QuoteHash::from([1; 32]), Address::from([1; 20]), Amount::from(30))])
    }

    #[tokio::test(start_paused = true)]
    async fn test_new_payment_is_signed_saved_and_sent_once() {
        let chain = FakeChain::new(vec![], vec![Ok(PaymentStatus::Pending), confirmed(30)]);
        let mut journal = MemoryJournal::new(None);
        assert!(settle(&chain, &request(), &mut journal).await.is_ok());
        assert_eq!(chain.broadcast_numbers(), vec![1]);
        // kept until the caller has saved the proof that replaces it
        assert!(journal.transaction.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn test_payment_is_not_sent_unless_saved() {
        let chain = FakeChain::new(vec![], vec![]);
        let mut journal = MemoryJournal::new(None);
        journal.can_save = false;
        let result = settle(&chain, &request(), &mut journal).await;
        assert!(matches!(result, Err(PaymentError::NotPaid { retry: false, .. })));
        assert!(chain.broadcast_numbers().is_empty());
        assert!(journal.transaction.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn test_confirmed_payment_is_not_sent_again() {
        let chain = FakeChain::new(vec![], vec![confirmed(30)]);
        let mut journal = MemoryJournal::new(Some(transaction(7)));
        // even when its quotes are too old to pay now
        journal.fresh = false;
        assert!(settle(&chain, &request(), &mut journal).await.is_ok());
        assert!(chain.broadcast_numbers().is_empty());
        assert_eq!(*chain.prepared.lock().unwrap(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn test_unconfirmed_payment_is_sent_again_unchanged() {
        let chain = FakeChain::new(vec![], vec![Ok(PaymentStatus::Pending), confirmed(30)]);
        let mut journal = MemoryJournal::new(Some(transaction(7)));
        assert!(settle(&chain, &request(), &mut journal).await.is_ok());
        assert_eq!(chain.broadcast_numbers(), vec![7]);
        assert_eq!(*chain.prepared.lock().unwrap(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn test_unclear_outcome_keeps_the_transaction() {
        let chains = [
            FakeChain::new(vec![Err("connection reset")], vec![]),
            FakeChain::new(vec![], vec![Err("rpc down".to_string())]),
            FakeChain::new(vec![], vec![Ok(PaymentStatus::Finalizing)]),
            // never confirmed: times out
            FakeChain::new(vec![], vec![]),
        ];
        for chain in chains {
            let mut journal = MemoryJournal::new(None);
            assert!(matches!(settle(&chain, &request(), &mut journal).await, Err(PaymentError::Unknown(_))));
            assert_eq!(journal.transaction.as_ref().map(number), Some(1));

            // the next attempt follows up the same transaction
            *chain.statuses.lock().unwrap() = vec![confirmed(30)].into();
            assert!(settle(&chain, &request(), &mut journal).await.is_ok());
            assert_eq!(*chain.prepared.lock().unwrap(), 1);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_payment_with_old_quotes_is_not_sent() {
        let chain = FakeChain::new(vec![], vec![]);
        let mut journal = MemoryJournal::new(None);
        journal.fresh = false;
        assert!(matches!(settle(&chain, &request(), &mut journal).await, Err(PaymentError::NotPaid { retry: true, .. })));

        let mut journal = MemoryJournal::new(Some(transaction(7)));
        journal.fresh = false;
        assert!(matches!(settle(&chain, &request(), &mut journal).await, Err(PaymentError::Unknown(_))));
        assert!(journal.transaction.is_some());
        assert!(chain.broadcast_numbers().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn test_transaction_that_can_never_be_mined_is_forgotten() {
        for (status, can_retry) in [
            (PaymentStatus::Reverted, false),
            (PaymentStatus::Replaced { transaction_hash: TxHash::from([1; 32]) }, true),
        ] {
            let chain = FakeChain::new(vec![], vec![Ok(status)]);
            let mut journal = MemoryJournal::new(Some(transaction(7)));
            let result = settle(&chain, &request(), &mut journal).await;
            assert!(matches!(result, Err(PaymentError::NotPaid { retry, .. }) if retry == can_retry));
            assert!(journal.transaction.is_none());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_used_nonce_does_not_mean_unpaid() {
        // the first send got through although it seemed to fail, so sending again finds its nonce used
        let chain = FakeChain::new(vec![Err("nonce too low")], vec![confirmed(30)]);
        let mut journal = MemoryJournal::new(None);
        assert!(matches!(settle(&chain, &request(), &mut journal).await, Err(PaymentError::Unknown(_))));
        assert!(settle(&chain, &request(), &mut journal).await.is_ok());
        assert_eq!(chain.broadcast_numbers(), vec![1]);
    }

    #[tokio::test(start_paused = true)]
    async fn test_refusal_to_prepare_pays_nothing() {
        let chain = FakeChain { prepare_error: Some("no funds".to_string()), ..Default::default() };
        let mut journal = MemoryJournal::new(None);
        let result = settle(&chain, &request(), &mut journal).await;
        assert_eq!(result.unwrap_err(), PaymentError::NotPaid { reason: "no funds".to_string(), retry: false });
        assert!(journal.transaction.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn test_follow_ups_outlast_finality_but_end() {
        let started = Instant::now();
        let mut follow_ups = FollowUps::new();
        let mut count = 0;
        while follow_ups.wait().await {
            count += 1;
        }
        let elapsed = started.elapsed();
        assert!(elapsed >= FINALITY_TIMEOUT && elapsed <= FINALITY_TIMEOUT + MAX_FOLLOW_UP_INTERVAL);
        assert!(count < 100, "[{}] follow-ups is too many", count);
    }

    #[test]
    fn test_quote_age() {
        let now = SystemTime::now();
        assert!(quotes_are_fresh(&[plan([1; 32], now)]));
        assert!(quotes_are_fresh(&[plan([1; 32], now + Duration::from_secs(3600))]));
        assert!(!quotes_are_fresh(&[plan([1; 32], now), plan([2; 32], now - Duration::from_secs(24 * 60 * 60))]));
    }
}
