use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use actix_web::web::Data;
use ant_core::data::{Client, DataChunk, Error, XorName};
use log::{info, warn};
use tokio::sync::{mpsc, oneshot, Semaphore};
use tokio::time::{sleep, timeout_at, Instant};
use crate::client::chunk_upload::ChunkUpload;
use crate::client::command::error::CommandError;
use crate::client::queue_store::QueueStore;

/// The most chunks ant-core pays for in one transaction (its payment wave size). Larger batches
/// would be paid in several transactions, and a failure part way through would be harder to
/// attribute to the chunks it affected.
pub const MAX_CHUNK_BATCH_SIZE: usize = 64;

/// How long the first chunk of a batch waits for others to join it.
const BATCH_LINGER: Duration = Duration::from_millis(250);

/// How many batches upload at once. Payments still take turns on the wallet, but one batch
/// can pay while another stores, and chunks keep gathering for the next batch meanwhile.
const MAX_BATCHES_IN_FLIGHT: usize = 2;

/// How many more times a batch is tried when it has paid for chunks that are not stored yet, or
/// cannot tell whether its payment was made.
const MAX_PAID_RETRIES: u64 = 5;

struct ChunkRequest {
    client: Data<Client>,
    chunk: DataChunk,
    reply: oneshot::Sender<Result<(), CommandError>>,
}

/// Gathers chunk uploads into batches, so each batch is paid for in one transaction instead of
/// one per chunk. Each batch is uploaded by a [`ChunkUpload`], which saves its progress to disk.
pub struct ChunkBatcher {
    sender: mpsc::UnboundedSender<ChunkRequest>,
}

impl ChunkBatcher {
    /// Starts gathering batches of up to `max_batch_size` chunks (capped at
    /// [`MAX_CHUNK_BATCH_SIZE`]). Must be called within a tokio runtime.
    pub fn start(max_batch_size: usize, store: Arc<QueueStore>) -> Self {
        let max_batch_size = max_batch_size.clamp(1, MAX_CHUNK_BATCH_SIZE);
        let (sender, receiver) = mpsc::unbounded_channel();
        tokio::spawn(Self::run(receiver, max_batch_size, store));
        Self { sender }
    }

    /// Uploads `chunk` in the next batch and waits for the batch's outcome for this chunk.
    pub async fn put(&self, client: Data<Client>, chunk: DataChunk) -> Result<(), CommandError> {
        let (reply, outcome) = oneshot::channel();
        self.sender.send(ChunkRequest { client, chunk, reply })
            .map_err(|_| CommandError::Recoverable("chunk batcher has stopped".to_string()))?;
        outcome.await
            .unwrap_or_else(|_| Err(CommandError::Unrecoverable("chunk batch ended without an outcome".to_string())))
    }

    async fn run(mut receiver: mpsc::UnboundedReceiver<ChunkRequest>, max_batch_size: usize, store: Arc<QueueStore>) {
        let in_flight = Arc::new(Semaphore::new(MAX_BATCHES_IN_FLIGHT));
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
                Self::upload(batch, store).await;
                drop(permit);
            });
        }
    }

    /// Uploads a batch, telling each request its chunk's outcome as soon as it is known.
    ///
    /// Chunks that nothing was paid for are handed back to their commands, which may send them
    /// again in another batch. Those that were paid for, or may have been, stay in this batch,
    /// as it holds what is needed to finish them without paying again.
    async fn upload(batch: Vec<ChunkRequest>, store: Arc<QueueStore>) {
        let client = batch[0].client.clone();
        let mut chunks = vec![];
        let mut waiting: HashMap<XorName, Vec<oneshot::Sender<_>>> = HashMap::new();
        for ChunkRequest { chunk, reply, .. } in batch {
            let replies = waiting.entry(chunk.address).or_default();
            if replies.is_empty() {
                chunks.push(chunk);
            }
            replies.push(reply);
        }
        info!("uploading a batch of [{}] chunks in one payment", chunks.len());

        let mut upload = ChunkUpload::new(client, chunks, store);
        let mut attempt = 1;
        loop {
            let addresses: HashSet<XorName> = waiting.keys().copied().collect();
            let result = upload.run(&addresses).await;
            let mut outcomes = Self::outcomes(&addresses, result, |address| upload.may_be_paid(address));
            let unresolved = outcomes.values().filter(|outcome| matches!(outcome, Err(CommandError::Unresolved(_)))).count();
            let retry = unresolved > 0 && attempt <= MAX_PAID_RETRIES;
            if retry {
                outcomes.retain(|_, outcome| !matches!(outcome, Err(CommandError::Unresolved(_))));
            }
            for (address, outcome) in outcomes {
                for reply in waiting.remove(&address).into_iter().flatten() {
                    let _ = reply.send(outcome.clone());
                }
            }
            if !retry {
                if unresolved == 0 {
                    upload.finish().await;
                }
                return;
            }
            warn!("[{}] chunks are paid for, or may be, but not stored after attempt [{}] (retrying without paying again)", unresolved, attempt);
            sleep(Duration::from_secs(attempt * attempt)).await;
            attempt += 1;
        }
    }

    /// The outcome of each chunk after an attempt at uploading a batch.
    ///
    /// - Stored: success.
    /// - Paid for, or possibly paid for, but not stored: unresolved.
    /// - Not paid for: classed by the error, as sending the chunk again cannot pay twice.
    fn outcomes(addresses: &HashSet<XorName>, result: Result<(), Error>, may_be_paid: impl Fn(&XorName) -> bool) -> HashMap<XorName, Result<(), CommandError>> {
        let (stored, reasons, unpaid_error) = match result {
            Ok(()) => return addresses.iter().map(|address| (*address, Ok(()))).collect(),
            Err(Error::PartialUpload { stored, failed, reason, .. }) => {
                warn!("chunk batch partly stored: [{}] stored, [{}] failed: {}", stored.len(), failed.len(), reason);
                (stored.into_iter().collect(), failed.into_iter().collect(), CommandError::Recoverable(reason))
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
        let outcomes = ChunkBatcher::outcomes(&addresses(&[1, 2]), Ok(()), |_| true);
        assert!(outcomes.len() == 2 && outcomes.values().all(Result::is_ok));
    }

    #[test]
    fn test_partial_upload_keeps_paid_chunks_and_returns_unpaid_ones() {
        let outcomes = ChunkBatcher::outcomes(&addresses(&[1, 2, 3]), Err(partial_upload(&[1], &[2, 3])), |address| address[0] != 3);
        assert!(outcomes[&[1; 32]].is_ok());
        assert!(matches!(&outcomes[&[2; 32]], Err(CommandError::Unresolved(message)) if message.contains("2 of 4")));
        assert!(matches!(outcomes[&[3; 32]], Err(CommandError::Recoverable(_))));
    }

    #[test]
    fn test_unpaid_batch_is_classed_by_its_error() {
        let outcome = |error| ChunkBatcher::outcomes(&addresses(&[1]), Err(error), |_| false).remove(&[1; 32]).unwrap();
        assert!(matches!(outcome(Error::Network("down".to_string())), Err(CommandError::Recoverable(_))));
        assert!(matches!(outcome(Error::Payment("no funds".to_string())), Err(CommandError::Unrecoverable(_))));
    }

    #[test]
    fn test_batch_that_may_be_paid_is_unresolved_whatever_the_error() {
        for error in [Error::Network("down".to_string()), Error::Payment("not known yet".to_string())] {
            let outcomes = ChunkBatcher::outcomes(&addresses(&[1]), Err(error), |_| true);
            assert!(matches!(outcomes[&[1; 32]], Err(CommandError::Unresolved(_))));
        }
    }
}
