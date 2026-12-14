use std::collections::HashSet;
use std::io;
use std::sync::{Arc, Mutex as StdMutex};
use actix_web::web::Data;
use ant_core::data::{DataChunk, XorName};
use async_trait::async_trait;
use futures_util::future::join_all;
use indexmap::IndexMap;
use log::{debug, info};
use sha2::Digest;
use tokio::sync::Mutex;
use crate::client::client_harness::ClientHarness;
use crate::client::command::error::CommandError;
use crate::client::command::Command;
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
        let saved = SavedCommand::new(id, SavedWrite::PublicData { address: data_address, chunks: addresses.clone() });
        Self { unsaved: StdMutex::new(chunks), ..Self::resume(id, client_harness, data_address, addresses, saved, queue_store) }
    }

    /// Carries on with a write saved by an earlier run. Chunks that it already stored are not paid for
    /// again, as the network reports that it has them.
    pub fn resume(id: u128, client_harness: Data<Mutex<ClientHarness>>, data_address: XorName, chunks: Vec<XorName>, saved: SavedCommand, queue_store: Arc<QueueStore>) -> Self {
        let chunk_count = chunks.len();
        let progress = StdMutex::new(UploadProgress::new(chunks));
        Self { id, client_harness, data_address, chunk_count, unsaved: StdMutex::new(vec![]), progress, queue_store, saved }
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

const STRUCT_NAME: &'static str = "CreatePublicDataCommand";

#[async_trait]
impl Command for CreatePublicDataCommand {
    async fn execute(&self) -> Result<(), CommandError> {
        let data_address_hex = hex::encode(self.data_address);
        let addresses = self.progress.lock().unwrap().pending.clone();
        // all checked before any is sent, so that nothing is paid for if one cannot be read, as the
        // data would be of no use without it. They are read again once their batch is sent.
        for address in &addresses {
            self.queue_store.load_chunk(*address).await?;
        }
        let (client, batcher) = {
            let mut client_harness = self.client_harness.get_ref().lock().await;
            let client = client_harness.get_client().await.map_err(CommandError::before_payment)?;
            (client, client_harness.chunk_batcher())
        };
        debug!("creating public data at [{}] with [{}] of [{}] chunks to store", data_address_hex, addresses.len(), self.chunk_count);
        let outcomes = join_all(addresses.into_iter().map(|address| batcher.put(client.clone(), address))).await;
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

    /// As for chunks, so that uploads can share a batch.
    fn key(&self) -> Option<Vec<u8>> {
        None
    }

    fn stores(&self) -> Option<Vec<u8>> {
        Some(self.data_address.to_vec())
    }

    fn chunk_count(&self) -> usize {
        self.chunk_count
    }

    fn may_be_paid(&self) -> bool {
        self.progress.lock().unwrap().pending.iter().any(|address| self.queue_store.unfinished.get(address).is_some())
    }

    fn order(&self) -> u64 {
        self.saved.order
    }

    fn save(&self) -> io::Result<()> {
        let chunks = std::mem::take(&mut *self.unsaved.lock().unwrap());
        self.queue_store.add_command(&self.saved, &chunks)
    }

    fn finished(&self, error: Option<&CommandError>) {
        // an unresolved write stays on disk, along with the batch that paid for it. The last error
        // may be about other chunks, so also check for any that were paid for but not stored.
        let unresolved = matches!(error, Some(CommandError::Unresolved(_)))
            || {
                let progress = self.progress.lock().unwrap();
                progress.failures.iter().any(|failure| matches!(failure, CommandError::Unresolved(_)))
                    // e.g. the network could not be reached after a restart
                    || progress.pending.iter().any(|address| self.queue_store.unfinished.get(address).is_some())
            };
        match error {
            None => self.queue_store.complete_command(&self.saved),
            Some(_) if unresolved => self.queue_store.keep_command(&self.saved),
            Some(_) => self.queue_store.remove_command(&self.saved),
        }
    }

    fn name(&self) -> String {
        STRUCT_NAME.to_string()
    }

    fn properties(&self) -> IndexMap<String, String> {
        let mut properties = IndexMap::new();
        properties.insert("address".to_string(), hex::encode(self.data_address));
        properties.insert("chunks".to_string(), self.chunk_count.to_string());
        properties
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use clap::Parser;
    use evmlib::Network;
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
        let store = Arc::new(QueueStore::open(directory.path(), 1024));
        let config = AntTpConfig::try_parse_from(&["anttp"]).unwrap();
        let harness = Data::new(Mutex::new(ClientHarness::new(Network::ArbitrumOne, config, store.clone())));
        CreatePublicDataCommand::new(harness, chunks[0].address, chunks, store)
    }

    #[tokio::test]
    async fn test_nothing_is_sent_if_a_chunk_cannot_be_read() {
        let directory = tempfile::tempdir().unwrap();
        let command = saved_command(&directory, vec![chunk(1), chunk(2)]);
        command.save().unwrap();
        std::fs::write(directory.path().join("chunks").join(hex::encode(chunk(2).address)), b"damaged").unwrap();

        // fails before it even connects, so nothing can be paid for
        let error = command.execute().await.unwrap_err();
        assert!(matches!(&error, CommandError::Unrecoverable(message) if message.contains("damaged")));
        assert_eq!(command.progress.lock().unwrap().pending.len(), 2);
    }

    #[test]
    fn test_paid_chunks_are_kept_when_others_run_out_of_retries() {
        let directory = tempfile::tempdir().unwrap();
        let command = saved_command(&directory, vec![chunk(1), chunk(2)]);
        command.save().unwrap();
        let outcomes = vec![Err(CommandError::Unresolved("paid for".to_string())), recoverable()];
        let error = command.progress.lock().unwrap().settle(outcomes).unwrap_err();
        assert!(matches!(error, CommandError::Recoverable(_)));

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
        assert_eq!(command.properties().get("chunks").unwrap(), "2");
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
