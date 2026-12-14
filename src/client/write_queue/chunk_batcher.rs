use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use actix_web::web::Data;
use ant_core::data::{Client, DataChunk, Error, XorName};
use log::{info, warn};
use tokio::sync::{mpsc, oneshot, watch, OwnedSemaphorePermit, Semaphore};
use tokio::time::{sleep, timeout_at, Instant};
use crate::client::write_queue::chunk_upload::ChunkUpload;
use crate::client::command::error::CommandError;
use crate::client::write_queue::payment_journal::FollowUps;
use crate::client::write_queue::queue_store::QueueStore;
use crate::client::write_queue::unfinished_batches::UnfinishedBatch;

/// The most chunks ant-core pays for in one transaction (its payment wave size). Larger batches
/// would be paid in several transactions, and a failure part way through would be harder to
/// attribute to the chunks it affected.
pub const MAX_CHUNK_BATCH_SIZE: usize = 64;

/// How long the first chunk of a batch waits for others to join it.
const BATCH_LINGER: Duration = Duration::from_millis(250);

/// How many batches upload at once. Payments still take turns on the wallet, but one batch
/// can pay while another stores, and chunks keep gathering for the next batch meanwhile.
const MAX_BATCHES_IN_FLIGHT: usize = 2;

/// How many more times a batch is tried when it has paid for chunks that are not stored yet. If it
/// is not known whether the payment was made, [`FollowUps`] applies instead.
const MAX_PAID_RETRIES: u64 = 5;

/// The outcome of each chunk.
type Outcomes = HashMap<XorName, Result<(), CommandError>>;

struct ChunkRequest {
    client: Data<Client>,
    address: XorName,
    reply: oneshot::Sender<Result<(), CommandError>>,
}

/// Gathers chunk uploads into batches, so each batch is paid for in one transaction instead of
/// one per chunk. Each batch is uploaded by a [`ChunkUpload`], which saves its progress to disk.
///
/// A chunk that an earlier batch paid for, or may have, is finished in that batch instead.
pub struct ChunkBatcher {
    sender: mpsc::UnboundedSender<ChunkRequest>,
    store: Arc<QueueStore>,
    in_flight: Arc<Semaphore>,
    uploading: Mutex<HashMap<XorName, SharedOutcome>>,
}

/// The outcome of a chunk that is being uploaded, once it is known.
type SharedOutcome = watch::Receiver<Option<Result<(), CommandError>>>;

impl ChunkBatcher {
    /// Starts gathering batches of up to `max_batch_size` chunks (capped at
    /// [`MAX_CHUNK_BATCH_SIZE`]). Must be called within a tokio runtime.
    pub fn start(max_batch_size: usize, store: Arc<QueueStore>) -> Self {
        let max_batch_size = max_batch_size.clamp(1, MAX_CHUNK_BATCH_SIZE);
        let (sender, receiver) = mpsc::unbounded_channel();
        let in_flight = Arc::new(Semaphore::new(MAX_BATCHES_IN_FLIGHT));
        tokio::spawn(Self::run(receiver, max_batch_size, store.clone(), in_flight.clone()));
        Self { sender, store, in_flight, uploading: Default::default() }
    }

    /// Uploads the queued chunk at `address` in the next batch and waits for the batch's outcome for
    /// this chunk. The chunk is only read from disk once its batch is sent.
    pub async fn put(&self, client: Data<Client>, address: XorName) -> Result<(), CommandError> {
        Self::upload_once(&self.uploading, address, self.put_in_batch(client, address)).await
    }

    /// Runs `upload`, or waits for its outcome if the same chunk is already being uploaded (e.g. the
    /// same data was sent twice), as it could otherwise be paid for in two batches at once.
    async fn upload_once(uploading: &Mutex<HashMap<XorName, SharedOutcome>>, address: XorName,
                         upload: impl Future<Output = Result<(), CommandError>>) -> Result<(), CommandError> {
        let (sender, receiver) = watch::channel(None);
        let current = {
            let mut uploading = uploading.lock().unwrap();
            // closed without an outcome if the upload was stopped part way
            let current = uploading.get(&address).filter(|current| current.has_changed().is_ok()).cloned();
            if current.is_none() {
                uploading.insert(address, receiver);
            }
            current
        };
        match current {
            Some(mut current) => current.wait_for(Option::is_some).await.ok().and_then(|outcome| outcome.clone())
                .unwrap_or_else(|| Err(CommandError::Unresolved("chunk upload ended without an outcome".to_string()))),
            None => {
                let outcome = upload.await;
                uploading.lock().unwrap().remove(&address);
                sender.send_replace(Some(outcome.clone()));
                outcome
            }
        }
    }

    async fn put_in_batch(&self, client: Data<Client>, address: XorName) -> Result<(), CommandError> {
        if let Some(batch) = self.store.unfinished.get(&address) {
            match self.finish(&client, &batch, &address).await {
                // nothing was paid for the chunk after all, so send it in a new batch
                Err(CommandError::Recoverable(reason)) =>
                    info!("chunk [{}] leaves its earlier batch: {}", hex::encode(address), reason),
                outcome => return outcome,
            }
        }
        let (reply, outcome) = oneshot::channel();
        self.sender.send(ChunkRequest { client, address, reply })
            .map_err(|_| CommandError::Recoverable("chunk batcher has stopped".to_string()))?;
        Self::outcome(outcome).await
    }

    async fn outcome(outcome: oneshot::Receiver<Result<(), CommandError>>) -> Result<(), CommandError> {
        // the batch panicked, and may have paid first
        outcome.await
            .unwrap_or_else(|_| Err(CommandError::Unresolved("chunk batch ended without an outcome".to_string())))
    }

    /// Finishes a batch that paid for chunks before it stopped, and returns the outcome for the chunk
    /// at `address`. The batch is tried once for all of its chunks: those that wait meanwhile get
    /// their outcome from the same attempt.
    async fn finish(&self, client: &Client, batch: &Arc<UnfinishedBatch>, address: &XorName) -> Result<(), CommandError> {
        Self::finish_with(&self.store, batch, address, async |upload: &mut ChunkUpload, addresses| {
            let permit = self.in_flight.clone().acquire_owned().await.expect("batch permits closed");
            let mut settled = HashMap::new();
            let unresolved = Self::attempt(client, upload, addresses, permit, |outcomes| settled.extend(outcomes)).await;
            (settled, unresolved)
        }).await
    }

    /// Finishes a batch with `attempt`, which returns the outcomes of chunks that are done with, and
    /// of those that are still to be stored.
    async fn finish_with(store: &Arc<QueueStore>, batch: &Arc<UnfinishedBatch>, address: &XorName,
                         attempt: impl AsyncFnOnce(&mut ChunkUpload, HashSet<XorName>) -> (Outcomes, Outcomes)) -> Result<(), CommandError> {
        let asked_at = std::time::Instant::now();
        let mut progress = batch.progress.lock().await;
        if let Some(outcome) = progress.outcomes.remove(address) && asked_at <= progress.tried_at {
            return outcome;
        }
        if !progress.unresolved.contains(address) {
            return Err(CommandError::Recoverable("the batch is finished".to_string()));
        }

        let wanted = progress.unresolved.clone();
        let chunks: Vec<DataChunk> = store.run(move |store| {
            wanted.iter().filter_map(|address| store.chunk(address)
                .inspect_err(|e| warn!("cannot read queued chunk [{}]: {}", hex::encode(address), e)).ok().flatten()).collect()
        }).await;
        let addresses: HashSet<XorName> = chunks.iter().map(|chunk| chunk.address).collect();
        if !addresses.contains(address) {
            return Err(CommandError::Unresolved(format!("chunk [{}] is paid for, or may be, but cannot be read", hex::encode(address))));
        }
        info!("finishing [{}] chunks of an earlier batch", addresses.len());
        let mut upload = ChunkUpload::resume(batch.id.clone(), progress.saved.clone(), chunks, store.clone());
        let (settled, unresolved) = attempt(&mut upload, addresses).await;

        progress.saved = upload.saved();
        progress.unresolved.retain(|address| !settled.contains_key(address));
        store.unfinished.remove(batch, settled.keys());
        progress.tried_at = std::time::Instant::now();
        progress.outcomes = settled.into_iter().chain(unresolved).collect();
        if progress.unresolved.is_empty() {
            upload.finish().await;
        }
        progress.outcomes.remove(address).unwrap_or_else(|| Err(CommandError::Unresolved("chunk has no outcome".to_string())))
    }

    async fn run(mut receiver: mpsc::UnboundedReceiver<ChunkRequest>, max_batch_size: usize, store: Arc<QueueStore>, in_flight: Arc<Semaphore>) {
        while let Some(first) = receiver.recv().await {
            let mut batch = vec![first];
            let deadline = Instant::now() + BATCH_LINGER;
            while batch.len() < max_batch_size {
                match timeout_at(deadline, receiver.recv()).await {
                    Ok(Some(request)) => batch.push(request),
                    Ok(None) | Err(_) => break,
                }
            }
            // while every batch slot is busy, keep gathering, up to a full batch
            let permit = loop {
                if let Ok(permit) = in_flight.clone().try_acquire_owned() {
                    break permit;
                }
                if batch.len() >= max_batch_size {
                    break in_flight.clone().acquire_owned().await.expect("batch permits closed");
                }
                tokio::select! {
                    permit = in_flight.clone().acquire_owned() => break permit.expect("batch permits closed"),
                    request = receiver.recv() => match request {
                        Some(request) => batch.push(request),
                        None => break in_flight.clone().acquire_owned().await.expect("batch permits closed"),
                    },
                }
            };
            let store = store.clone();
            tokio::spawn(async move {
                Self::upload(batch, store, permit).await;
            });
        }
    }

    /// Uploads a batch, telling each request its chunk's outcome as soon as it is known.
    ///
    /// Chunks that nothing was paid for are handed back to their commands, which may send them
    /// again in another batch. Those that were paid for, or may have been, stay in this batch,
    /// as it holds what is needed to finish them without paying again.
    async fn upload(batch: Vec<ChunkRequest>, store: Arc<QueueStore>, permit: OwnedSemaphorePermit) {
        let client = batch[0].client.clone();
        // each chunk is only in one request at a time
        let mut waiting: HashMap<XorName, oneshot::Sender<_>> = batch.into_iter().map(|request| (request.address, request.reply)).collect();
        let (chunks, unreadable) = Self::load(&store, waiting.keys().copied().collect()).await;
        Self::reply(&mut waiting, unreadable);
        if chunks.is_empty() {
            return;
        }
        info!("uploading a batch of [{}] chunks in one payment", chunks.len());

        let addresses = waiting.keys().copied().collect();
        let mut upload = ChunkUpload::new(chunks, store.clone());
        let unresolved = Self::attempt(&client, &mut upload, addresses, permit, |outcomes| Self::reply(&mut waiting, outcomes)).await;
        if unresolved.is_empty() {
            upload.finish().await;
        } else {
            // the batch stays on disk, as do the commands that get these outcomes. If a chunk is
            // sent again, it is finished in this batch.
            store.unfinished.add(upload.id().to_string(), upload.saved(), unresolved.keys().copied().collect());
            Self::reply(&mut waiting, unresolved);
        }
    }

    /// Reads the queued chunks at `addresses`, and gives the reason for those that cannot be read.
    async fn load(store: &Arc<QueueStore>, addresses: Vec<XorName>) -> (Vec<DataChunk>, Outcomes) {
        let (mut chunks, mut unreadable) = (vec![], HashMap::new());
        for address in addresses {
            match store.load_chunk(address).await {
                Ok(chunk) => chunks.push(chunk),
                Err(e) => { unreadable.insert(address, Err(e)); }
            }
        }
        (chunks, unreadable)
    }

    /// Uploads the chunks at `addresses`, following up those that are paid for, or may be, until they
    /// are stored or it is time to give up for now. Outcomes are passed to `settled` as soon as they
    /// are known; those of chunks given up on are returned.
    async fn attempt(client: &Client, upload: &mut ChunkUpload, mut addresses: HashSet<XorName>, permit: OwnedSemaphorePermit,
                     mut settled: impl FnMut(Outcomes)) -> Outcomes {
        let mut permit = Some(permit);
        let mut follow_ups = None;
        let mut paid_retries = 0;
        loop {
            let result = upload.run(client, &addresses).await;
            let mut outcomes = Self::outcomes(&addresses, result, upload.payment_refusal(), |address| upload.may_be_paid(address));
            let unresolved: HashMap<_, _> = outcomes.extract_if(|_, outcome| matches!(outcome, Err(CommandError::Unresolved(_)))).collect();
            settled(outcomes);
            if unresolved.is_empty() {
                return unresolved;
            }

            warn!("[{}] chunks are paid for, or may be, but not stored yet (trying again without paying again)", unresolved.len());
            let retry = if upload.payment_is_unknown() {
                // this can take a while, so let other batches upload meanwhile
                drop(permit.take());
                // a payment that was never sent, and now is too old to be, has nothing to wait for
                !upload.payment_is_stale() && follow_ups.get_or_insert_with(FollowUps::new).wait().await
            } else if paid_retries < MAX_PAID_RETRIES {
                paid_retries += 1;
                sleep(Duration::from_secs(paid_retries * paid_retries)).await;
                true
            } else {
                false
            };
            if !retry {
                return unresolved;
            }
            addresses = unresolved.into_keys().collect();
        }
    }

    fn reply(waiting: &mut HashMap<XorName, oneshot::Sender<Result<(), CommandError>>>, outcomes: Outcomes) {
        for (address, outcome) in outcomes {
            if let Some(reply) = waiting.remove(&address) {
                let _ = reply.send(outcome);
            }
        }
    }

    /// The outcome of each chunk after an attempt at uploading a batch.
    ///
    /// - Stored: success.
    /// - Paid for, or possibly paid for, but not stored: unresolved.
    /// - Not paid for: classed by the error, as sending the chunk again cannot pay twice.
    fn outcomes(addresses: &HashSet<XorName>, result: Result<(), Error>, payment_refusal: Option<String>, may_be_paid: impl Fn(&XorName) -> bool) -> Outcomes {
        let (stored, reasons, unpaid_error) = match result {
            Ok(()) => return addresses.iter().map(|address| (*address, Ok(()))).collect(),
            Err(Error::PartialUpload { stored, failed, reason, .. }) => {
                warn!("chunk batch partly stored: [{}] stored, [{}] failed: {}", stored.len(), failed.len(), reason);
                (stored.into_iter().collect(), failed.into_iter().collect(), match payment_refusal {
                    Some(refusal) => CommandError::Unrecoverable(refusal),
                    None => CommandError::Recoverable(reason),
                })
            }
            Err(error) => {
                warn!("chunk batch failed: {}", error);
                (HashSet::new(), HashMap::new(), CommandError::before_payment(error))
            }
        };
        addresses.iter().map(|address| {
            let outcome = if stored.contains(address) {
                Ok(())
            } else if may_be_paid(address) {
                let reason = reasons.get(address).cloned().unwrap_or_else(|| unpaid_error.to_string());
                Err(CommandError::Unresolved(format!("chunk [{}] is paid for, or may be, but is not stored: {}", hex::encode(address), reason)))
            } else {
                Err(unpaid_error.clone())
            };
            (*address, outcome)
        }).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use crate::client::write_queue::queue_store::{SavedBatch, SavedCommand, SavedWrite};
    use ant_core::data::error::PartialUploadSpend;

    fn addresses(bytes: &[u8]) -> HashSet<XorName> {
        bytes.iter().map(|byte| [*byte; 32]).collect()
    }

    fn partial_upload(stored: &[u8], failed: &[u8]) -> Error {
        Error::PartialUpload {
            stored: stored.iter().map(|byte| [*byte; 32]).collect(),
            stored_count: stored.len(),
            failed: failed.iter().map(|byte| ([*byte; 32], "stored on 2 of 4 peers".to_string())).collect(),
            failed_count: failed.len(),
            total_chunks: stored.len() + failed.len(),
            spend: Box::new(PartialUploadSpend { storage_cost_atto: "1".to_string(), gas_cost_wei: 1 }),
            reason: "some chunks failed".to_string(),
        }
    }

    #[test]
    fn test_stored_batch_succeeds_for_every_chunk() {
        let outcomes = ChunkBatcher::outcomes(&addresses(&[1, 2]), Ok(()), None, |_| true);
        assert!(outcomes.len() == 2 && outcomes.values().all(Result::is_ok));
    }

    #[test]
    fn test_partial_upload_keeps_paid_chunks_and_returns_unpaid_ones() {
        let outcomes = ChunkBatcher::outcomes(&addresses(&[1, 2, 3]), Err(partial_upload(&[1], &[2, 3])), None, |address| address[0] != 3);
        assert!(outcomes[&[1; 32]].is_ok());
        assert!(matches!(&outcomes[&[2; 32]], Err(CommandError::Unresolved(message)) if message.contains("2 of 4")));
        assert!(matches!(outcomes[&[3; 32]], Err(CommandError::Recoverable(_))));
    }

    #[test]
    fn test_refused_payment_is_not_retried_when_other_chunks_were_already_stored() {
        let outcomes = ChunkBatcher::outcomes(&addresses(&[1, 2]), Err(partial_upload(&[1], &[2])), Some("payment reverted".to_string()), |_| false);
        assert!(outcomes[&[1; 32]].is_ok());
        assert!(matches!(&outcomes[&[2; 32]], Err(CommandError::Unrecoverable(message)) if message.contains("reverted")));
    }

    #[tokio::test]
    async fn test_chunk_that_is_being_uploaded_is_not_sent_again() {
        let uploading = Mutex::new(HashMap::new());
        let uploads = std::sync::atomic::AtomicUsize::new(0);
        let finish = Semaphore::new(0);
        let put = |address: u8, outcome: Result<(), CommandError>| ChunkBatcher::upload_once(&uploading, [address; 32], async {
            uploads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            finish.acquire().await.unwrap().forget();
            outcome
        });
        let failed = || Err(CommandError::Unresolved("paid for".to_string()));
        let (first, repeat, other, _) = tokio::join!(put(1, failed()), put(1, Ok(())), put(2, Ok(())), async {
            tokio::task::yield_now().await;
            finish.add_permits(2);
        });
        assert!(matches!(first, Err(CommandError::Unresolved(_))) && matches!(repeat, Err(CommandError::Unresolved(_))));
        assert!(other.is_ok());
        assert_eq!(uploads.load(std::sync::atomic::Ordering::SeqCst), 2);

        // once it is done, it can be sent again, also if the upload was stopped
        finish.add_permits(1);
        assert!(put(1, Ok(())).await.is_ok());
        assert!(tokio::time::timeout(Duration::from_millis(10), put(1, Ok(()))).await.is_err());
        finish.add_permits(1);
        assert!(put(1, Ok(())).await.is_ok());
        assert!(uploading.lock().unwrap().is_empty());
    }

    /// Three queued chunks that an earlier batch paid for.
    fn unfinished_batch(directory: &tempfile::TempDir) -> (Arc<QueueStore>, Arc<UnfinishedBatch>, Vec<XorName>) {
        let store = Arc::new(QueueStore::open(directory.path(), 1024));
        let chunks = [1, 2, 3].map(|byte| DataChunk::from_content(Bytes::from(vec![byte; 8])));
        let addresses: Vec<XorName> = chunks.iter().map(|chunk| chunk.address).collect();
        let write = SavedWrite::PublicData { address: addresses[0], chunks: addresses.clone() };
        store.add_command(&SavedCommand::new(1, write), &chunks).unwrap();
        let batch = SavedBatch { addresses: addresses.clone(), paid: addresses.iter().copied().collect(), state: Default::default() };
        store.save_batch("batch", &batch).unwrap();
        store.unfinished.add("batch".to_string(), batch, addresses.iter().copied().collect());
        let batch = store.unfinished.get(&addresses[0]).unwrap();
        (store, batch, addresses)
    }

    #[tokio::test]
    async fn test_unfinished_batch_is_tried_once_for_all_its_chunks() {
        let directory = tempfile::tempdir().unwrap();
        let (store, batch, addresses) = unfinished_batch(&directory);
        let attempts = std::sync::atomic::AtomicUsize::new(0);
        let finish = |address| ChunkBatcher::finish_with(&store, &batch, address, async |_: &mut ChunkUpload, wanted: HashSet<XorName>| {
            attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            assert_eq!(wanted.len(), 3);
            (wanted.into_iter().map(|address| (address, Ok(()))).collect(), HashMap::new())
        });
        let outcomes = futures_util::future::join_all(addresses.iter().map(finish)).await;
        assert!(outcomes.iter().all(Result::is_ok));
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(addresses.iter().all(|address| store.unfinished.get(address).is_none()));
        assert!(!directory.path().join("batches").join("batch.record").exists());
    }

    #[tokio::test]
    async fn test_chunk_that_is_still_not_stored_stays_in_its_batch() {
        let directory = tempfile::tempdir().unwrap();
        let (store, batch, addresses) = unfinished_batch(&directory);
        let unresolved = || Err(CommandError::Unresolved("paid for".to_string()));
        let attempts = std::sync::atomic::AtomicUsize::new(0);
        let finish = |address| ChunkBatcher::finish_with(&store, &batch, address, async |_: &mut ChunkUpload, _| {
            assert_eq!(attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst), 0, "one attempt covers them all");
            let unpaid = Err(CommandError::Recoverable("not paid".to_string()));
            (HashMap::from([(addresses[0], Ok(())), (addresses[1], unpaid)]), HashMap::from([(addresses[2], unresolved())]))
        });
        let outcomes = futures_util::future::join_all(addresses.iter().map(finish)).await;
        assert!(outcomes[0].is_ok());
        assert!(matches!(outcomes[1], Err(CommandError::Recoverable(_))));
        assert!(matches!(outcomes[2], Err(CommandError::Unresolved(_))));
        // the unpaid chunk is free to go in a new batch, but the paid one is not
        assert!(store.unfinished.get(&addresses[1]).is_none());
        assert!(store.unfinished.get(&addresses[2]).is_some());
        assert!(directory.path().join("batches").join("batch.record").exists());

        // sent again, it is tried again in the same batch
        let again = ChunkBatcher::finish_with(&store, &batch, &addresses[2], async |_: &mut ChunkUpload, wanted: HashSet<XorName>| {
            assert_eq!(wanted, HashSet::from([addresses[2]]));
            (HashMap::from([(addresses[2], Ok(()))]), HashMap::new())
        }).await;
        assert!(again.is_ok());
        assert!(!directory.path().join("batches").join("batch.record").exists());
    }

    #[tokio::test]
    async fn test_chunk_sent_later_does_not_get_an_old_outcome() {
        let directory = tempfile::tempdir().unwrap();
        let (store, batch, addresses) = unfinished_batch(&directory);
        let failed = ChunkBatcher::finish_with(&store, &batch, &addresses[0], async |_: &mut ChunkUpload, wanted: HashSet<XorName>| {
            (HashMap::new(), wanted.into_iter().map(|address| (address, Err(CommandError::Unresolved("offline".to_string())))).collect())
        }).await;
        assert!(failed.is_err());

        // nobody was waiting for this chunk's outcome, so sending it later tries the network again
        let later = ChunkBatcher::finish_with(&store, &batch, &addresses[1], async |_: &mut ChunkUpload, wanted: HashSet<XorName>| {
            (wanted.into_iter().map(|address| (address, Ok(()))).collect(), HashMap::new())
        }).await;
        assert!(later.is_ok());
    }

    #[tokio::test]
    async fn test_batch_that_crashed_may_have_paid() {
        let (reply, outcome) = oneshot::channel();
        drop(reply);
        assert!(matches!(ChunkBatcher::outcome(outcome).await, Err(CommandError::Unresolved(_))));
    }

    #[test]
    fn test_unpaid_batch_is_classed_by_its_error() {
        let outcome = |error| ChunkBatcher::outcomes(&addresses(&[1]), Err(error), None, |_| false).remove(&[1; 32]).unwrap();
        assert!(matches!(outcome(Error::Network("down".to_string())), Err(CommandError::Recoverable(_))));
        assert!(matches!(outcome(Error::Payment("no funds".to_string())), Err(CommandError::Unrecoverable(_))));
    }

    #[test]
    fn test_batch_that_may_be_paid_is_unresolved_whatever_the_error() {
        for error in [Error::Network("down".to_string()), Error::Payment("not known yet".to_string())] {
            let outcomes = ChunkBatcher::outcomes(&addresses(&[1]), Err(error), None, |_| true);
            assert!(matches!(outcomes[&[1; 32]], Err(CommandError::Unresolved(_))));
        }
    }
}
