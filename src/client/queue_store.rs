use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use ant_core::data::client::batch::ChunkPaymentPlan;
use ant_core::data::client::upload_state::UploadState;
use ant_core::data::{DataChunk, XorName};
use evmlib::wallet::journal::SignedPayment;
use log::{info, warn};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

const CHUNKS: &str = "chunks";
const COMMANDS: &str = "commands";
const BATCHES: &str = "batches";

/// A queued network write, saved before it is accepted and removed once it has finished.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedCommand {
    /// The command id, in hex.
    pub id: String,
    /// Commands were queued in this order.
    pub order: u64,
    pub write: SavedWrite,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum SavedWrite {
    Chunk { address: XorName },
    PublicData { address: XorName, chunks: Vec<XorName> },
    Pointer(SavedPointer),
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum PointerAction {
    Create,
    Update,
    Finalize,
}

/// A queued pointer write. Holds the signed record, never the secret key that signed it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedPointer {
    pub action: PointerAction,
    /// The signed record (`Pointer::to_bytes`).
    pub record: Vec<u8>,
    /// How far paying for `record` has got. `None` until it is quoted.
    pub payment: Option<PointerPayment>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PointerPayment {
    pub plan: ChunkPaymentPlan,
    /// Saved before it is first broadcast. Once set, the record may have been paid for.
    pub transaction: Option<SignedPayment>,
    /// Set once the payment is confirmed.
    pub proof: Option<Vec<u8>>,
}

/// Chunks paid for together, and how far paying for them has got.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedBatch {
    pub addresses: Vec<XorName>,
    /// Chunks whose payment was confirmed: these must never be paid for again.
    pub paid: HashSet<XorName>,
    /// Quotes, the signed transaction and proofs.
    pub state: UploadState,
}

impl SavedCommand {
    pub fn new(id: u128, write: SavedWrite) -> Self {
        Self { id: format!("{:032x}", id), order: next_order(), write }
    }

    fn chunks(&self) -> Vec<XorName> {
        match &self.write {
            SavedWrite::Chunk { address } => vec![*address],
            SavedWrite::PublicData { chunks, .. } => chunks.clone(),
            SavedWrite::Pointer(_) => vec![],
        }
    }
}

/// The current time in microseconds, made to always increase.
fn next_order() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|now| now.as_micros() as u64).unwrap_or(0);
    let previous = LAST.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |last| Some(now.max(last + 1))).unwrap_or(0);
    now.max(previous + 1)
}

#[derive(Default)]
struct HeldChunk {
    /// Queued commands that need this chunk.
    holders: usize,
    /// Whether the chunk is safely on disk.
    saved: bool,
}

/// Keeps queued network writes on disk until they finish, so they are not lost if AntTP stops.
///
/// Every file is written to a temporary name, synced and then renamed, so a crash leaves either
/// the old file or the new one. Chunk files are named by address and shared by the commands that
/// need them; a chunk is deleted once the last of them has finished.
///
/// Unless stated otherwise, methods block on disk I/O: call them from the blocking pool.
pub struct QueueStore {
    directory: PathBuf,
    chunks: Mutex<HashMap<XorName, HeldChunk>>,
}

impl QueueStore {
    /// Uses `directory`, which is only created when it is first written to. Chunks that commands
    /// left by an earlier run still need are kept.
    pub fn open(directory: impl Into<PathBuf>) -> Self {
        let store = Self { directory: directory.into(), chunks: Mutex::new(HashMap::new()) };
        let (commands, unreadable) = store.records::<SavedCommand>(COMMANDS);
        {
            let mut held = store.chunks.lock().unwrap();
            if unreadable {
                // any chunk may belong to a command that cannot be read, so keep them all
                for address in store.saved_chunks() {
                    held.insert(address, HeldChunk { holders: 1, saved: true });
                }
            }
            for address in commands.iter().flat_map(SavedCommand::chunks) {
                let chunk = held.entry(address).or_default();
                chunk.holders += 1;
                chunk.saved = store.chunk_path(&address).is_file();
            }
        }
        if !commands.is_empty() {
            warn!("[{}] network writes from an earlier run did not finish. They are kept in [{}], but this version cannot resume them",
                commands.len(), store.directory.display());
        }
        store
    }

    /// The saved commands, oldest first. Unreadable ones are left on disk and skipped.
    pub fn commands(&self) -> Vec<SavedCommand> {
        let (mut commands, _) = self.records::<SavedCommand>(COMMANDS);
        commands.sort_by_key(|command| command.order);
        commands
    }

    /// The saved chunk batches, in no particular order. Unreadable ones are left on disk and skipped.
    pub fn batches(&self) -> Vec<SavedBatch> {
        self.records(BATCHES).0
    }

    /// Creates the queue directory and checks that it can be written to.
    pub fn check_writable(&self) -> io::Result<()> {
        for kind in [CHUNKS, COMMANDS, BATCHES] {
            let directory = self.create_directory(kind)?;
            tempfile::NamedTempFile::new_in(directory)?.write_all(b"check")?;
        }
        Ok(())
    }

    /// The addresses of the chunks on disk.
    fn saved_chunks(&self) -> Vec<XorName> {
        let Ok(entries) = fs::read_dir(self.directory.join(CHUNKS)) else { return vec![] };
        entries.flatten()
            .filter_map(|entry| {
                let mut address = XorName::default();
                hex::decode_to_slice(entry.file_name().to_str()?, &mut address).ok()?;
                Some(address)
            })
            .collect()
    }

    /// Saves a command and the chunks it needs. Once this returns, the command survives a crash.
    pub fn add_command(&self, command: &SavedCommand, chunks: &[DataChunk]) -> io::Result<()> {
        self.hold_chunks(chunks)?;
        self.save_command(command).inspect_err(|_| {
            self.release_chunks(&chunks.iter().map(|chunk| chunk.address).collect::<Vec<_>>());
        })
    }

    /// Saves the progress of a command, replacing what was saved before.
    pub fn save_command(&self, command: &SavedCommand) -> io::Result<()> {
        self.save_record(COMMANDS, &command.id, command)
    }

    /// Deletes a finished command, and its chunks unless other commands still need them.
    pub fn remove_command(&self, command: &SavedCommand) {
        self.remove_record(COMMANDS, &command.id);
        self.release_chunks(&command.chunks());
    }

    pub fn save_batch(&self, id: &str, batch: &SavedBatch) -> io::Result<()> {
        self.save_record(BATCHES, id, batch)
    }

    pub fn remove_batch(&self, id: &str) {
        self.remove_record(BATCHES, id);
    }

    /// Runs `action` on the blocking pool.
    pub async fn run<T: Send + 'static>(self: &Arc<Self>, action: impl FnOnce(&Self) -> T + Send + 'static) -> T {
        let store = self.clone();
        tokio::task::spawn_blocking(move || action(&store)).await.expect("queue store task panicked")
    }

    fn hold_chunks(&self, chunks: &[DataChunk]) -> io::Result<()> {
        let unsaved: Vec<&DataChunk> = {
            let mut held = self.chunks.lock().unwrap();
            chunks.iter().filter(|chunk| {
                let entry = held.entry(chunk.address).or_default();
                entry.holders += 1;
                !entry.saved
            }).collect()
        };
        // not under the lock, so one upload does not hold up another. Two commands saving the
        // same chunk at once both write it, which is harmless as the content is the same.
        let saved = self.save_chunks(&unsaved);
        if saved.is_err() {
            self.release_chunks(&chunks.iter().map(|chunk| chunk.address).collect::<Vec<_>>());
            return saved;
        }
        let mut held = self.chunks.lock().unwrap();
        for chunk in unsaved {
            if let Some(entry) = held.get_mut(&chunk.address) {
                entry.saved = true;
            }
        }
        Ok(())
    }

    fn save_chunks(&self, chunks: &[&DataChunk]) -> io::Result<()> {
        if chunks.is_empty() {
            return Ok(());
        }
        let directory = self.create_directory(CHUNKS)?;
        for chunk in chunks {
            replace_file(&directory, &self.chunk_path(&chunk.address), &chunk.content)?;
        }
        sync_directory(&directory)
    }

    fn release_chunks(&self, addresses: &[XorName]) {
        let mut held = self.chunks.lock().unwrap();
        for address in addresses {
            let Some(chunk) = held.get_mut(address) else { continue };
            chunk.holders -= 1;
            if chunk.holders == 0 {
                held.remove(address);
                // under the lock, so this cannot delete the file of a command added meanwhile
                remove_file(&self.chunk_path(address));
            }
        }
    }

    fn chunk_path(&self, address: &XorName) -> PathBuf {
        self.directory.join(CHUNKS).join(hex::encode(address))
    }

    fn record_path(&self, kind: &str, id: &str) -> PathBuf {
        self.directory.join(kind).join(format!("{}.record", id))
    }

    fn save_record(&self, kind: &str, id: &str, record: &impl Serialize) -> io::Result<()> {
        let content = rmp_serde::to_vec_named(record).map_err(io::Error::other)?;
        let directory = self.create_directory(kind)?;
        replace_file(&directory, &self.record_path(kind, id), &content)?;
        sync_directory(&directory)
    }

    fn remove_record(&self, kind: &str, id: &str) {
        remove_file(&self.record_path(kind, id));
    }

    /// The records that can be read, and whether there are any that cannot.
    fn records<T: DeserializeOwned>(&self, kind: &str) -> (Vec<T>, bool) {
        let directory = self.directory.join(kind);
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return (vec![], false),
            Err(e) => {
                warn!("cannot list queued writes in [{}]: {}", directory.display(), e);
                return (vec![], true);
            }
        };
        let mut unreadable = false;
        let records = entries.flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "record"))
            .filter_map(|path| {
                let record = fs::read(&path).map_err(|e| e.to_string())
                    .and_then(|content| rmp_serde::from_slice(&content).map_err(|e| e.to_string()));
                record.inspect_err(|e| {
                    unreadable = true;
                    warn!("cannot read queued write [{}]: {}", path.display(), e);
                }).ok()
            })
            .collect();
        (records, unreadable)
    }

    fn create_directory(&self, kind: &str) -> io::Result<PathBuf> {
        let directory = self.directory.join(kind);
        if !directory.is_dir() {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
            builder.create(&directory)?;
            sync_directory(&self.directory)?;
            info!("created queue directory [{}]", directory.display());
        }
        Ok(directory)
    }
}

/// Replaces `path`, in `directory`, with `content`, so a crash leaves either the old file or the
/// new one. The caller must sync the directory afterwards for the new name to survive a crash.
fn replace_file(directory: &Path, path: &Path, content: &[u8]) -> io::Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    file.write_all(content)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

/// Makes renames within a directory survive a crash. Windows cannot open a directory to sync it.
fn sync_directory(directory: &Path) -> io::Result<()> {
    if cfg!(unix) { File::open(directory)?.sync_all() } else { Ok(()) }
}

fn remove_file(path: &Path) {
    if let Err(e) = fs::remove_file(path) && e.kind() != io::ErrorKind::NotFound {
        warn!("cannot delete finished write [{}]: {}", path.display(), e);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;

    fn chunk(byte: u8) -> DataChunk {
        DataChunk::from_content(Bytes::from(vec![byte; 8]))
    }

    fn upload(id: u128, chunks: &[DataChunk]) -> SavedCommand {
        let addresses = chunks.iter().map(|chunk| chunk.address).collect();
        SavedCommand::new(id, SavedWrite::PublicData { address: chunks[0].address, chunks: addresses })
    }

    fn files(store: &QueueStore, kind: &str) -> usize {
        fs::read_dir(store.directory.join(kind)).map(|entries| entries.count()).unwrap_or(0)
    }

    #[test]
    fn test_nothing_is_created_until_a_write_is_queued() {
        let parent = tempfile::tempdir().unwrap();
        let directory = parent.path().join("queue");
        let store = QueueStore::open(&directory);
        assert!(store.commands().is_empty());
        assert!(!directory.exists());
    }

    #[test]
    fn test_saved_command_survives_reopening() {
        let directory = tempfile::tempdir().unwrap();
        let first = upload(1, &[chunk(1), chunk(2)]);
        let second = SavedCommand::new(2, SavedWrite::Chunk { address: chunk(3).address });
        {
            let store = QueueStore::open(directory.path());
            store.add_command(&first, &[chunk(1), chunk(2)]).unwrap();
            store.add_command(&second, &[chunk(3)]).unwrap();
        }

        let store = QueueStore::open(directory.path());
        let ids: Vec<String> = store.commands().into_iter().map(|command| command.id).collect();
        assert_eq!(ids, vec![first.id, second.id], "commands must keep their order");
        for chunk in [chunk(1), chunk(2), chunk(3)] {
            assert_eq!(fs::read(store.chunk_path(&chunk.address)).unwrap(), chunk.content.to_vec());
        }
    }

    #[test]
    fn test_shared_chunk_is_kept_until_its_last_command_finishes() {
        let directory = tempfile::tempdir().unwrap();
        let first = upload(1, &[chunk(1), chunk(2)]);
        QueueStore::open(directory.path()).add_command(&first, &[chunk(1), chunk(2)]).unwrap();

        // also holds for a command left by an earlier run
        let store = QueueStore::open(directory.path());
        let second = upload(2, &[chunk(2)]);
        store.add_command(&second, &[chunk(2)]).unwrap();
        store.remove_command(&second);
        assert!(store.chunk_path(&chunk(2).address).exists());

        store.remove_command(&first);
        assert_eq!((files(&store, CHUNKS), files(&store, COMMANDS)), (0, 0));
    }

    #[test]
    fn test_unreadable_command_is_skipped_and_kept() {
        let directory = tempfile::tempdir().unwrap();
        let store = QueueStore::open(directory.path());
        store.add_command(&upload(1, &[chunk(1)]), &[chunk(1)]).unwrap();
        let broken = store.record_path(COMMANDS, "broken");
        fs::write(&broken, b"not a record").unwrap();

        assert_eq!(QueueStore::open(directory.path()).commands().len(), 1);
        assert!(broken.exists());
    }

    #[test]
    fn test_chunks_are_not_deleted_while_a_command_cannot_be_read() {
        let directory = tempfile::tempdir().unwrap();
        let paid = upload(1, &[chunk(1), chunk(2)]);
        let store = QueueStore::open(directory.path());
        store.add_command(&paid, &[chunk(1), chunk(2)]).unwrap();
        fs::write(store.record_path(COMMANDS, &paid.id), b"from another version").unwrap();

        let store = QueueStore::open(directory.path());
        let shares_chunk = upload(2, &[chunk(1), chunk(3)]);
        store.add_command(&shares_chunk, &[chunk(1), chunk(3)]).unwrap();
        store.remove_command(&shares_chunk);
        assert!(store.chunk_path(&chunk(1).address).exists(), "may be needed by the unreadable command");
        assert!(!store.chunk_path(&chunk(3).address).exists(), "only needed by the finished command");
    }

    #[test]
    fn test_check_writable() {
        let parent = tempfile::tempdir().unwrap();
        assert!(QueueStore::open(parent.path().join("new").join("queue")).check_writable().is_ok());
        let file = parent.path().join("file");
        fs::write(&file, b"").unwrap();
        assert!(QueueStore::open(file.join("queue")).check_writable().is_err());
    }

    #[test]
    fn test_failure_to_save_keeps_nothing() {
        let directory = tempfile::tempdir().unwrap();
        // a file where the commands directory should be
        fs::write(directory.path().join(COMMANDS), b"").unwrap();
        let store = QueueStore::open(directory.path());
        assert!(store.add_command(&upload(1, &[chunk(1)]), &[chunk(1)]).is_err());
        assert_eq!(files(&store, CHUNKS), 0);
    }

    #[test]
    fn test_order_always_increases() {
        let orders: Vec<u64> = (0..1000).map(|_| next_order()).collect();
        assert!(orders.windows(2).all(|pair| pair[0] < pair[1]));
    }
}
