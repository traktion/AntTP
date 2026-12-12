use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use actix_web::web::Data;
use ant_core::data::{Client, DataChunk, Error, XorName};
use bytes::Bytes;
use log::{debug, info, warn};
use tokio::sync::{mpsc, oneshot, Semaphore};
use tokio::time::{timeout_at, Instant};
use crate::client::command::error::CommandError;

/// The most chunks ant-core pays for in one transaction (its payment wave size). Larger batches
/// would be paid in several transactions, and a failure part way through would be harder to
/// attribute to the chunks it affected.
pub const MAX_CHUNK_BATCH_SIZE: usize = 64;

/// How long the first chunk of a batch waits for others to join it.
const BATCH_LINGER: Duration = Duration::from_millis(250);

/// How many batches upload at once. Payments still take turns on the wallet, but one batch
/// can pay while another stores, and chunks keep gathering for the next batch meanwhile.
const MAX_BATCHES_IN_FLIGHT: usize = 2;

struct ChunkRequest {
    client: Data<Client>,
    chunk: DataChunk,
    reply: oneshot::Sender<Result<(), CommandError>>,
}

/// Gathers chunk uploads into batches, so each batch is paid for in one transaction instead of
/// one per chunk. Sending stays with ant-core (`batch_upload_chunks`): it quotes every chunk,
/// pays for them together (holding the wallet lock only while paying), then stores them.
pub struct ChunkBatcher {
    sender: mpsc::UnboundedSender<ChunkRequest>,
}

impl ChunkBatcher {
    /// Starts gathering batches of up to `max_batch_size` chunks (capped at
    /// [`MAX_CHUNK_BATCH_SIZE`]). Must be called within a tokio runtime.
    pub fn start(max_batch_size: usize) -> Self {
        let max_batch_size = max_batch_size.clamp(1, MAX_CHUNK_BATCH_SIZE);
        let (sender, receiver) = mpsc::unbounded_channel();
        tokio::spawn(Self::run(receiver, max_batch_size));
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

    async fn run(mut receiver: mpsc::UnboundedReceiver<ChunkRequest>, max_batch_size: usize) {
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
            tokio::spawn(async move {
                Self::upload(batch).await;
                drop(permit);
            });
        }
    }

    async fn upload(batch: Vec<ChunkRequest>) {
        let client = batch[0].client.clone();
        let mut seen = HashSet::new();
        let contents: Vec<Bytes> = batch.iter()
            .filter(|request| seen.insert(request.chunk.address))
            .map(|request| request.chunk.content.clone())
            .collect();
        info!("uploading a batch of [{}] chunks ([{}] requests) in one payment", contents.len(), batch.len());

        let outcomes = Self::outcomes(client.batch_upload_chunks(contents).await.map(|_| ()));
        for request in batch {
            let outcome = outcomes(&request.chunk.address);
            if outcome.is_ok() {
                debug!("chunk at address [{}] created successfully", hex::encode(request.chunk.address));
            }
            let _ = request.reply.send(outcome);
        }
    }

    /// The outcome of each chunk in a batch, from the outcome of the whole batch.
    ///
    /// - Stored: success.
    /// - A partial upload names the chunks that were stored. The others were paid for (or their
    ///   payment failed part way), so they are not retried, and are never paid for twice.
    /// - Any other error fails every chunk alike, retried only if ant-core states that nothing
    ///   was paid (see [`CommandError::from_paid_call`]).
    fn outcomes(result: Result<(), Error>) -> impl Fn(&XorName) -> Result<(), CommandError> {
        enum Outcome {
            Stored,
            Partial(HashSet<XorName>, HashMap<XorName, String>, String),
            Failed(Error),
        }
        let outcome = match result {
            Ok(()) => Outcome::Stored,
            Err(Error::PartialUpload { stored, failed, reason, .. }) => {
                warn!("chunk batch partly stored: [{}] stored, [{}] failed: {}", stored.len(), failed.len(), reason);
                Outcome::Partial(stored.into_iter().collect(), failed.into_iter().collect(), reason)
            }
            Err(error) => {
                warn!("chunk batch failed: {}", error);
                Outcome::Failed(error)
            }
        };
        move |address| match &outcome {
            Outcome::Stored => Ok(()),
            Outcome::Partial(stored, _, _) if stored.contains(address) => Ok(()),
            Outcome::Partial(_, failed, reason) => Err(CommandError::Unrecoverable(format!(
                "chunk [{}] not stored after paying: {}", hex::encode(address), failed.get(address).unwrap_or(reason)))),
            Outcome::Failed(error) => Err(CommandError::from_paid_call(error.duplicate_for_chunk())),
        }
    }
}

/// A copy of an ant-core error, so one batch error can be classified for each of its chunks.
trait DuplicateForChunk {
    fn duplicate_for_chunk(&self) -> Error;
}

impl DuplicateForChunk for Error {
    fn duplicate_for_chunk(&self) -> Error {
        match self {
            Error::Network(message) => Error::Network(message.clone()),
            Error::Timeout(message) => Error::Timeout(message.clone()),
            Error::InsufficientPeers(message) => Error::InsufficientPeers(message.clone()),
            Error::CloseGroupShortfall(message) => Error::CloseGroupShortfall(message.clone()),
            other => Error::Payment(other.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ant_core::data::error::PartialUploadSpend;

    fn address(byte: u8) -> XorName {
        [byte; 32]
    }

    #[test]
    fn test_stored_batch_succeeds_for_every_chunk() {
        let outcomes = ChunkBatcher::outcomes(Ok(()));
        assert!(outcomes(&address(1)).is_ok());
        assert!(outcomes(&address(2)).is_ok());
    }

    #[test]
    fn test_partial_upload_fails_only_unstored_chunks_without_retry() {
        let outcomes = ChunkBatcher::outcomes(Err(Error::PartialUpload {
            stored: vec![address(1)],
            stored_count: 1,
            failed: vec![(address(2), "stored on 2 of 4 peers".to_string())],
            failed_count: 1,
            total_chunks: 3,
            spend: Box::new(PartialUploadSpend { storage_cost_atto: "1".to_string(), gas_cost_wei: 1 }),
            reason: "stored on 2 of 4 peers".to_string(),
        }));
        assert!(outcomes(&address(1)).is_ok());
        assert!(matches!(outcomes(&address(2)), Err(CommandError::Unrecoverable(message)) if message.contains("2 of 4")));
        // neither stored nor failed: paid for in the same transaction, so not retried either
        assert!(matches!(outcomes(&address(3)), Err(CommandError::Unrecoverable(_))));
    }

    #[test]
    fn test_batch_error_retries_only_refusals_before_payment() {
        let refused = ChunkBatcher::outcomes(Err(Error::InsufficientPeers("lookup failed before payment".to_string())));
        assert!(matches!(refused(&address(1)), Err(CommandError::Recoverable(_))));
        assert!(matches!(refused(&address(2)), Err(CommandError::Recoverable(_))));

        let unknown = ChunkBatcher::outcomes(Err(Error::Network("down".to_string())));
        assert!(matches!(unknown(&address(1)), Err(CommandError::Unrecoverable(_))));

        let payment = ChunkBatcher::outcomes(Err(Error::Payment("no funds".to_string())));
        assert!(matches!(payment(&address(1)), Err(CommandError::Unrecoverable(_))));
    }
}
