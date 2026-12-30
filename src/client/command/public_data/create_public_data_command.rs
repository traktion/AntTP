use std::collections::HashSet;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use actix_web::web::Data;
use ant_core::data::{DataChunk, XorName};
use async_trait::async_trait;
use futures_util::future::join_all;
use log::{debug, info};
use sha2::Digest;
use tokio::sync::Mutex;
use crate::client::client_harness::ClientHarness;
use crate::client::command::error::CommandError;
use crate::client::command::{Command, CommandContext, CommandLane};
use crate::client::command::command_details::CommandPayload;
use crate::client::write_queue::queue_store::{QueueStore, SavedCommand, SavedWrite};

/// Stores public data that is already encrypted: its content chunks, any child data map chunks
/// and the root data map chunk, which `data_address` refers to.
///
/// The chunks are only kept on disk while the data is queued. They go through the chunk batcher, so they are paid for together, up to the batch size.
pub struct CreatePublicDataCommand {
    id: u128,
    client_harness: Data<Mutex<ClientHarness>>,
    data_address: XorName,
    chunk_count: usize,
    /// The size of every chunk, in bytes. 0 if it is not known.
    size: u64,
    /// The chunks, until they are saved.
    unsaved: StdMutex<Vec<DataChunk>>,
    progress: StdMutex<UploadProgress>,
    queue_store: Arc<QueueStore>,
    saved: SavedCommand,
}

impl CreatePublicDataCommand {
    /// `chunks` must include the root data map chunk, or the data cannot be read back.
    pub fn new(client_harness: Data<Mutex<ClientHarness>>, data_address: XorName, mut chunks: Vec<DataChunk>, queue_store: Arc<QueueStore>) -> Self {
        let id = rand::random::<u128>();
        // chunks with the same address have the same content, so each is only stored once
        let mut seen = HashSet::new();
        chunks.retain(|chunk| seen.insert(chunk.address));
        let addresses: Vec<XorName> = chunks.iter().map(|chunk| chunk.address).collect();
        let size = chunks.iter().map(|chunk| chunk.content.len() as u64).sum();
        let saved = SavedCommand::new(id, SavedWrite::PublicData { address: data_address, chunks: addresses.clone(), size });
        Self { unsaved: StdMutex::new(chunks), ..Self::resume(id, client_harness, data_address, addresses, size, saved, queue_store) }
    }

    /// Carries on with a write saved by an earlier run. Chunks that it already stored are not paid for
    /// again, as the network reports that it has them.
    pub fn resume(id: u128, client_harness: Data<Mutex<ClientHarness>>, data_address: XorName, chunks: Vec<XorName>, size: u64, saved: SavedCommand, queue_store: Arc<QueueStore>) -> Self {
        let chunk_count = chunks.len();
        let progress = StdMutex::new(UploadProgress::new(chunks));
        Self { id, client_harness, data_address, chunk_count, size, unsaved: StdMutex::new(vec![]), progress, queue_store, saved }
    }
}

/// Which chunks of an upload are still to be stored, kept between attempts so a retry only sends
/// chunks that nothing was paid for.
struct UploadProgress {
    pending: Vec<XorName>,
    /// Why chunks that must not be retried failed, e.g. paid for but not stored.
    failures: Vec<CommandError>,
}

impl UploadProgress {
    fn new(chunks: Vec<XorName>) -> Self {
        Self { pending: chunks, failures: vec![] }
    }

    /// How many of the upload's `total` chunks are stored: those neither still to send nor failed.
    fn stored(&self, total: usize) -> usize {
        total - self.pending.len() - self.failures.len()
    }

    /// Records the outcome of sending each pending chunk, in order. Returns a recoverable error
    /// while chunks are left to retry, then an unresolved one if any chunk was paid for but not
    /// stored, or an unrecoverable one if any failed for good.
    fn settle(&mut self, outcomes: Vec<Result<(), CommandError>>) -> Result<(), CommandError> {
        let mut retry_reason = None;
        let mut retry = vec![];
        for (chunk, outcome) in std::mem::take(&mut self.pending).into_iter().zip(outcomes) {
            match outcome {
                Ok(()) => {}
                Err(CommandError::Recoverable(reason)) => {
                    retry.push(chunk);
                    retry_reason = Some(reason);
                }
                Err(error) => self.failures.push(error),
            }
        }
        self.pending = retry;

        if let Some(reason) = retry_reason {
            return Err(CommandError::Recoverable(format!("[{}] chunks not stored yet: {}", self.pending.len(), reason)));
        }
        let unresolved = self.failures.iter().find(|error| matches!(error, CommandError::Unresolved(_)));
        match unresolved.or(self.failures.first()) {
            Some(error) => {
                let message = format!("[{}] chunks failed: {}", self.failures.len(), error);
                Err(if unresolved.is_some() { CommandError::Unresolved(message) } else { CommandError::Unrecoverable(message) })
            }
            None => Ok(()),
        }
    }
}

/// Waits for the outcome of every chunk, in order, counting each chunk in `ctx`'s progress as soon
/// as it is stored rather than once every outcome is known.
async fn count_stored<F>(ctx: &CommandContext, stored_before: usize, total: usize, puts: impl IntoIterator<Item = F>) -> Vec<Result<(), CommandError>>
where
    F: Future<Output = Result<(), CommandError>>,
{
    let stored = AtomicUsize::new(stored_before);
    join_all(puts.into_iter().map(|put| async {
        let outcome = put.await;
        if outcome.is_ok() {
            ctx.progress(stored.fetch_add(1, Ordering::Relaxed) + 1, total);
        }
        outcome
    })).await
}

const STRUCT_NAME: &'static str = "CreatePublicDataCommand";

#[async_trait]
impl Command for CreatePublicDataCommand {
    async fn execute(&self, ctx: &CommandContext) -> Result<(), CommandError> {
        let data_address_hex = hex::encode(self.data_address);
        let batcher = self.client_harness.get_ref().lock().await.chunk_batcher();
        let pending = self.progress.lock().unwrap().pending.clone();
        let addresses = batcher.to_upload(pending).await;
        let stored_before = {
            let mut progress = self.progress.lock().unwrap();
            progress.pending = addresses.clone();
            progress.stored(self.chunk_count)
        };
        ctx.progress(stored_before, self.chunk_count);
        info!("public data at [{}] has [{}] of [{}] chunks to upload: the rest are on the network", data_address_hex, addresses.len(), self.chunk_count);
        if addresses.is_empty() {
            // nothing to connect for, but a chunk that failed in an earlier attempt still has to be reported
            return self.progress.lock().unwrap().settle(vec![]);
        }
        // all read before any is sent, so that they are gathered into full batches, and nothing is
        // paid for if one cannot be read, as the data would be of no use without it
        let chunks = join_all(addresses.into_iter().map(|address| self.queue_store.load_chunk(address))).await
            .into_iter().collect::<Result<Vec<_>, _>>()?;
        let client = self.client_harness.get_ref().lock().await.get_client().await.map_err(CommandError::before_payment)?;
        debug!("creating public data at [{}] with [{}] of [{}] chunks to store", data_address_hex, chunks.len(), self.chunk_count);
        let puts = chunks.into_iter().map(|chunk| batcher.put(ctx, client.clone(), chunk));
        let outcomes = count_stored(ctx, stored_before, self.chunk_count, puts).await;
        self.progress.lock().unwrap().settle(outcomes)?;
        info!("public data at address [{}] created successfully with [{}] chunks", data_address_hex, self.chunk_count);
        Ok(())
    }

    fn action_hash(&self) -> Vec<u8> {
        let mut hasher = sha2::Sha256::new();
        hasher.update(STRUCT_NAME);
        // the address is the hash of the root data map, so it identifies the data
        hasher.update(hex::encode(self.data_address));
        hasher.finalize().to_ascii_lowercase()
    }

    fn id(&self) -> u128 {
        self.id
    }

    fn lane(&self) -> CommandLane {
        CommandLane::Bulk
    }

    fn save(&self) -> io::Result<()> {
        let chunks = std::mem::take(&mut *self.unsaved.lock().unwrap());
        self.queue_store.add_command(&self.saved, &chunks)
    }

    /// The last error may be about other chunks, so this checks for any that were paid for but not
    /// stored.
    fn may_be_paid(&self) -> bool {
        let progress = self.progress.lock().unwrap();
        progress.failures.iter().any(|failure| matches!(failure, CommandError::Unresolved(_)))
            // e.g. the network could not be reached after a restart
            || progress.pending.iter().any(|address| self.queue_store.unfinished.get(address).is_some())
    }

    fn finished(&self, error: Option<&CommandError>) {
        // an unresolved write stays on disk, along with the batch that paid for it
        let unresolved = matches!(error, Some(CommandError::Unresolved(_))) || self.may_be_paid();
        match error {
            None => self.queue_store.complete_command(&self.saved),
            Some(_) if unresolved => self.queue_store.keep_command(&self.saved),
            Some(_) => self.queue_store.remove_command(&self.saved),
        }
    }

    fn name(&self) -> String {
        STRUCT_NAME.to_string()
    }

    fn payload(&self) -> CommandPayload {
        CommandPayload {
            address: Some(hex::encode(self.data_address)),
            size: (self.size > 0).then_some(self.size),
            chunks: Some(self.chunk_count as u64),
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use clap::Parser;
    use evmlib::Network;
    use crate::client::hybrid_cache_ext::test_utils::disk_cache;
    use crate::client::stored_chunks::StoredChunks;
    use crate::config::anttp_config::AntTpConfig;

    fn chunk(byte: u8) -> DataChunk {
        DataChunk::from_content(Bytes::from(vec![byte; 8]))
    }

    fn recoverable() -> Result<(), CommandError> {
        Err(CommandError::Recoverable("nothing was paid".to_string()))
    }

    fn unrecoverable() -> Result<(), CommandError> {
        Err(CommandError::Unrecoverable("not stored after paying".to_string()))
    }

    #[test]
    fn test_settle_is_unresolved_if_any_chunk_is() {
        let mut progress = UploadProgress::new(vec![chunk(1).address, chunk(2).address]);
        let outcomes = vec![unrecoverable(), Err(CommandError::Unresolved("paid for".to_string()))];
        assert!(matches!(progress.settle(outcomes), Err(CommandError::Unresolved(message)) if message.contains("paid for")));
    }

    fn saved_command(directory: &tempfile::TempDir, chunks: Vec<DataChunk>) -> CreatePublicDataCommand {
        saved_command_with(directory, chunks, StoredChunks::disabled())
    }

    fn saved_command_with(directory: &tempfile::TempDir, chunks: Vec<DataChunk>, stored_chunks: StoredChunks) -> CreatePublicDataCommand {
        let store = Arc::new(QueueStore::open(directory.path(), 1024));
        let config = AntTpConfig::try_parse_from(&["anttp"]).unwrap();
        let harness = Data::new(Mutex::new(ClientHarness::new(Network::ArbitrumOne, config, store.clone()).with_stored_chunks(stored_chunks)));
        CreatePublicDataCommand::new(harness, chunks[0].address, chunks, store)
    }

    #[tokio::test]
    async fn test_nothing_is_sent_if_a_chunk_cannot_be_read() {
        let directory = tempfile::tempdir().unwrap();
        let command = saved_command(&directory, vec![chunk(1), chunk(2)]);
        command.save().unwrap();
        std::fs::write(directory.path().join("chunks").join(hex::encode(chunk(2).address)), b"damaged").unwrap();

        // fails before it even connects, so nothing can be paid for
        let error = command.execute(&CommandContext::detached()).await.unwrap_err();
        assert!(matches!(&error, CommandError::Unrecoverable(message) if message.contains("damaged")));
        assert_eq!(command.progress.lock().unwrap().pending.len(), 2);
    }

    #[tokio::test]
    async fn test_chunks_known_to_be_on_the_network_are_not_uploaded() {
        let (directory, cache_directory) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let cache = Data::new(disk_cache(cache_directory.path(), 64, false).await);
        let stored_chunks = StoredChunks::new(cache, &Network::ArbitrumOne, 30);
        let command = saved_command_with(&directory, vec![chunk(1), chunk(2)], stored_chunks.clone());
        command.save().unwrap();
        // it could only be read if it had to be uploaded, and the command then fails before it connects
        std::fs::write(directory.path().join("chunks").join(hex::encode(chunk(2).address)), b"damaged").unwrap();

        stored_chunks.add(&chunk(1).address);
        assert!(command.execute(&CommandContext::detached()).await.is_err());
        assert_eq!(command.progress.lock().unwrap().pending, vec![chunk(2).address]);

        stored_chunks.add(&chunk(2).address);
        command.execute(&CommandContext::detached()).await.unwrap();
        assert_eq!(command.progress.lock().unwrap().stored(2), 2);
    }

    #[tokio::test]
    async fn test_known_chunks_do_not_hide_an_earlier_failure() {
        let (directory, cache_directory) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let cache = Data::new(disk_cache(cache_directory.path(), 64, false).await);
        let stored_chunks = StoredChunks::new(cache, &Network::ArbitrumOne, 30);
        let command = saved_command_with(&directory, vec![chunk(1), chunk(2)], stored_chunks.clone());
        let _ = command.progress.lock().unwrap().settle(vec![unrecoverable(), recoverable()]);
        stored_chunks.add(&chunk(2).address);
        assert!(matches!(command.execute(&CommandContext::detached()).await, Err(CommandError::Unrecoverable(_))));
    }

    #[test]
    fn test_paid_chunks_are_kept_when_others_run_out_of_retries() {
        let directory = tempfile::tempdir().unwrap();
        let command = saved_command(&directory, vec![chunk(1), chunk(2)]);
        command.save().unwrap();
        let outcomes = vec![Err(CommandError::Unresolved("paid for".to_string())), recoverable()];
        let error = command.progress.lock().unwrap().settle(outcomes).unwrap_err();
        assert!(matches!(error, CommandError::Recoverable(_)));
        assert!(command.may_be_paid());

        command.finished(Some(&error));
        assert_eq!(std::fs::read_dir(directory.path().join("commands")).unwrap().count(), 1);
        assert_eq!(std::fs::read_dir(directory.path().join("chunks")).unwrap().count(), 2);
    }

    #[test]
    fn test_chunks_are_on_disk_until_the_command_finishes() {
        let directory = tempfile::tempdir().unwrap();
        let files = |kind: &str| std::fs::read_dir(directory.path().join(kind)).unwrap().count();
        let command = saved_command(&directory, vec![chunk(1), chunk(2), chunk(1)]);

        command.save().unwrap();
        assert_eq!((files("commands"), files("chunks")), (1, 2));
        command.finished(Some(&CommandError::Unresolved("paid for".to_string())));
        assert_eq!((files("commands"), files("chunks")), (1, 2), "a write that was paid for must be kept");
        command.finished(None);
        assert_eq!((files("commands"), files("chunks")), (0, 0));
    }

    #[test]
    fn test_repeated_chunks_are_stored_once() {
        let directory = tempfile::tempdir().unwrap();
        let command = saved_command(&directory, vec![chunk(1), chunk(2), chunk(1)]);
        assert_eq!(command.progress.lock().unwrap().pending, vec![chunk(1).address, chunk(2).address]);
        assert_eq!(command.payload(), CommandPayload { address: Some(hex::encode(chunk(1).address)), size: Some(16), chunks: Some(2), target: None });
    }

    #[tokio::test]
    async fn test_chunks_are_counted_as_soon_as_they_are_stored() {
        use crate::client::command::command_details::{CommandQueuePosition, CommandState, QueueType};
        use crate::client::command::registry::CommandRegistry;
        let directory = tempfile::tempdir().unwrap();
        let command = saved_command(&directory, vec![chunk(1), chunk(2), chunk(3)]);
        let registry = Arc::new(CommandRegistry::new(10));
        registry.register(&command, CommandQueuePosition { queue_type: QueueType::Bulk, lane: 0 }, false);
        registry.set_state(command.id(), CommandState::RUNNING);
        let ctx = CommandContext::new(registry.clone(), command.id());
        let progress = || registry.get(command.id()).unwrap().progress().map(|progress| (progress.stored, progress.total));

        // one chunk was stored by an earlier attempt; of the others, the last is stored first
        let (first, first_outcome) = tokio::sync::oneshot::channel();
        let (second, second_outcome) = tokio::sync::oneshot::channel::<Result<(), CommandError>>();
        let puts: Vec<std::pin::Pin<Box<dyn Future<Output = Result<(), CommandError>> + Send>>> = vec![
            Box::pin(async move { first_outcome.await.unwrap() }),
            Box::pin(async move { second_outcome.await.unwrap() }),
        ];
        let counting = tokio::spawn({
            let ctx = ctx.clone();
            async move { count_stored(&ctx, 1, 3, puts).await }
        });
        second.send(Ok(())).unwrap();
        for _ in 0..100 {
            if progress() == Some((2, 3)) { break }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(progress(), Some((2, 3)));
        assert!(!counting.is_finished());

        // the outcomes are in order, and a failed chunk is not counted
        first.send(recoverable()).unwrap();
        let outcomes = counting.await.unwrap();
        assert!(outcomes[0].is_err() && outcomes[1].is_ok());
        assert_eq!(progress(), Some((2, 3)));
    }

    #[test]
    fn test_failed_chunks_are_not_counted_as_stored() {
        let mut progress = UploadProgress::new((1..=4).map(|byte| chunk(byte).address).collect());
        assert_eq!(progress.stored(4), 0);
        let _ = progress.settle(vec![Ok(()), unrecoverable(), recoverable(), recoverable()]);
        assert_eq!(progress.stored(4), 1);
        let _ = progress.settle(vec![Ok(()), Ok(())]);
        assert_eq!(progress.stored(4), 3);
    }

    #[test]
    fn test_settle_succeeds_once_every_chunk_is_stored() {
        let mut progress = UploadProgress::new(vec![chunk(1).address, chunk(2).address]);
        assert!(progress.settle(vec![Ok(()), Ok(())]).is_ok());
        assert!(progress.pending.is_empty());
    }

    #[test]
    fn test_settle_retries_only_chunks_nothing_was_paid_for() {
        let mut progress = UploadProgress::new(vec![chunk(1).address, chunk(2).address, chunk(3).address]);

        // the failed chunk does not stop the unpaid one from being retried
        assert!(matches!(progress.settle(vec![Ok(()), recoverable(), unrecoverable()]), Err(CommandError::Recoverable(_))));
        assert_eq!(progress.pending, vec![chunk(2).address]);

        // the upload is incomplete, so it still fails once nothing is left to retry
        assert!(matches!(progress.settle(vec![Ok(())]), Err(CommandError::Unrecoverable(message)) if message.contains("after paying")));
        assert!(progress.pending.is_empty());
    }
}
