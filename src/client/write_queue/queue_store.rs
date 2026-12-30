use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, RwLockReadGuard};
use std::time::{SystemTime, UNIX_EPOCH};
use ant_core::data::client::batch::ChunkPaymentPlan;
use ant_core::data::client::upload_state::UploadState;
use ant_core::data::{compute_address, DataChunk, Pointer, XorName};
use bytes::Bytes;
use evmlib::wallet::journal::SignedPayment;
use log::{error, info, warn};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use crate::client::command::error::CommandError;
use crate::client::task_group::TaskGroup;
use crate::client::write_queue::payment_batcher::{Gathering, SharedPayment};
use crate::client::write_queue::payment_journal::PaymentError;
use crate::client::write_queue::unfinished_batches::UnfinishedBatches;

const CHUNKS: &str = "chunks";
const COMMANDS: &str = "commands";
const BATCHES: &str = "batches";
const PAYMENTS: &str = "payments";
const KINDS: [&str; 4] = [CHUNKS, COMMANDS, BATCHES, PAYMENTS];
const LOCK_FILE: &str = "queue.lock";
const TEMPORARY_PREFIX: &str = ".writing-";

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
    /// `size` is the chunk's size in bytes. Writes saved before it was added have 0.
    Chunk { address: XorName, #[serde(default)] size: u64 },
    /// `size` is the size of every chunk, in bytes. Writes saved before it was added have 0.
    PublicData { address: XorName, chunks: Vec<XorName>, #[serde(default)] size: u64 },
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

/// Unknown fields are refused, as older versions kept a signed transaction here, which would
/// otherwise be forgotten, and paid again.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PointerPayment {
    pub plan: ChunkPaymentPlan,
    /// Set once the payment is confirmed.
    pub proof: Option<Vec<u8>>,
}

/// A signed transaction, saved before it is first broadcast, and everything it pays for.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedPayment {
    pub writes: Vec<PaidWrite>,
    pub transaction: SignedPayment,
}

/// A write that shares a payment.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PaidWrite {
    /// The ID of the pointer command or chunk batch.
    pub owner: String,
    pub plans: Vec<ChunkPaymentPlan>,
}

/// Chunks quoted and stored together, and how far paying for them has got.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedBatch {
    pub addresses: Vec<XorName>,
    /// Chunks whose payment was confirmed, and the ID of the payment: these must never be paid for again.
    pub paid: HashMap<XorName, String>,
    /// Quotes and proofs.
    pub state: UploadState,
}

impl SavedBatch {
    /// Whether the chunk was paid for, or may have been: if so, it must not be sent in another batch.
    /// `has_payment` is whether a payment was signed for the batch (see [`QueueStore::payment`]).
    pub fn may_be_paid(&self, address: &XorName, has_payment: bool) -> bool {
        self.paid.contains_key(address)
            || (has_payment
                && self.state.pending_payment.as_ref().is_some_and(|payment| payment.addresses.contains(address)))
    }
}

impl SavedCommand {
    pub fn new(id: u128, write: SavedWrite) -> Self {
        Self { id: format!("{:032x}", id), order: next_order(), write }
    }

    fn chunks(&self) -> Vec<XorName> {
        match &self.write {
            SavedWrite::Chunk { address, .. } => vec![*address],
            SavedWrite::PublicData { chunks, .. } => chunks.clone(),
            SavedWrite::Pointer(_) => vec![],
        }
    }
}

/// The last order given to a command.
static LAST: AtomicU64 = AtomicU64::new(0);

/// The current time in microseconds, made to always increase.
fn next_order() -> u64 {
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
    /// Space taken, or reserved, for the chunk.
    size: u64,
}

#[derive(Default)]
struct HeldChunks {
    by_address: HashMap<XorName, HeldChunk>,
    /// Total size of the chunks.
    size: u64,
}

/// Keeps queued network writes on disk until they finish, so they are not lost if AntTP stops.
///
/// Every file is written to a temporary name, synced and then renamed, so a crash leaves either
/// the old file or the new one. Chunk files are named by address and shared by the commands that
/// need them; a chunk is deleted once the last of them has finished.
///
/// A lock file stops two AntTP instances from using the same directory, as both would then pay for
/// the same writes. A store that cannot be used is closed: it holds nothing and refuses writes.
///
/// Unless stated otherwise, methods block on disk I/O: call them from the blocking pool.
pub struct QueueStore {
    directory: PathBuf,
    /// Why the store cannot be used.
    closed: OnceLock<String>,
    /// Held for as long as the store is open. The operating system releases it if AntTP is killed.
    /// Files are only changed while this is locked for reading, so that closing the store waits for them.
    lock: RwLock<Option<File>>,
    /// The tasks that gather, pay for and store writes. They must have ended before the store is closed.
    pub tasks: TaskGroup,
    /// The most space chunks may take. Records are not counted, as they are small.
    max_size: u64,
    chunks: Mutex<HeldChunks>,
    /// The order and record of each queued pointer write, by command id.
    pointers: Mutex<HashMap<String, (u64, Pointer)>>,
    /// Payments that writes have yet to save their proof of, with the IDs of those writes.
    payments: Mutex<Vec<(Arc<SharedPayment>, HashSet<String>)>>,
    pub gathering: Gathering,
    /// Why payments that were signed can never be made, for writes that have yet to be told.
    failed_payments: Mutex<HashMap<String, PaymentError>>,
    /// Chunk batches that may have paid for chunks that are not stored yet.
    pub unfinished: UnfinishedBatches,
    /// Whether there are batches that cannot be read, and so chunks that may be paid for unknown to us.
    batches_unreadable: bool,
    /// Chunk writes of this run that failed after paying, and are kept to be finished later.
    given_up: Mutex<Vec<SavedCommand>>,
    /// Whether saved writes are waiting to be resumed, e.g. for the network. New ones wait for them.
    pub resuming: AtomicBool,
}

impl QueueStore {
    /// Opens the store in `directory`, creating it if needed, with room for `max_size` bytes of
    /// chunks. What an earlier run left is kept if a command still needs it, and deleted if not.
    ///
    /// If the directory cannot be used, the store is closed (see [`Self::closed_reason`]).
    pub fn open(directory: impl Into<PathBuf>, max_size: u64) -> Self {
        let mut store = Self { directory: directory.into(), max_size, ..Self::closed("not opened yet") };
        // if what was left cannot be listed, nothing may be deleted or paid for, so stay closed
        match store.claim().and_then(|lock| store.load().map(|()| lock)) {
            Ok(lock) => {
                store.closed = OnceLock::new();
                store.lock = RwLock::new(Some(lock));
                store
            }
            Err(e) => Self::closed(&e.to_string()),
        }
    }

    /// A store that holds nothing and refuses writes, giving `reason`.
    pub fn closed(reason: &str) -> Self {
        Self {
            directory: PathBuf::new(),
            closed: OnceLock::from(reason.to_string()),
            lock: Default::default(),
            tasks: Default::default(),
            max_size: 0,
            chunks: Default::default(),
            pointers: Default::default(),
            payments: Default::default(),
            gathering: Default::default(),
            failed_payments: Default::default(),
            unfinished: Default::default(),
            batches_unreadable: false,
            given_up: Default::default(),
            resuming: AtomicBool::new(false),
        }
    }

    /// Sets how many records a payment is made for without waiting for more (see [`Gathering`]).
    pub fn with_full_payment(mut self, full_payment: usize) -> Self {
        self.gathering = Gathering::new(full_payment);
        self
    }

    /// Why the store refuses writes, if it does.
    pub fn closed_reason(&self) -> Option<&str> {
        self.closed.get().map(String::as_str)
    }

    /// Stops the tasks that pay for and store writes, then closes the store, so that the directory
    /// can be opened again. Writes that have not finished stay on disk, as they do after a crash.
    ///
    /// The commands must have been stopped first, or they would take the stopped tasks for failures.
    pub async fn stop(self: &Arc<Self>) {
        self.tasks.stop().await;
        self.run(|store| store.close("AntTP has stopped")).await;
    }

    /// Refuses any more changes, waits for those being made, and releases the lock on the directory.
    fn close(&self, reason: &str) {
        let _ = self.closed.set(reason.to_string());
        *self.lock.write().unwrap() = None;
    }

    /// Keeps the store open while files are changed. Fails if it is closed. Must not be nested, as
    /// that can deadlock with [`Self::close`].
    fn keep_open(&self) -> io::Result<RwLockReadGuard<'_, Option<File>>> {
        let guard = self.lock.read().unwrap();
        match self.closed_reason() {
            Some(reason) => Err(io::Error::other(reason.to_string())),
            None => Ok(guard),
        }
    }

    /// Checks that writes can be saved. If not, they are refused until they can, e.g. once there is
    /// space on the disk again.
    pub fn check_writable(&self) -> io::Result<()> {
        let _open = self.keep_open()?;
        for kind in KINDS {
            temporary_file(&self.create_directory(kind)?)?.write_all(b"check")?;
        }
        Ok(())
    }

    /// Takes the lock on the directory.
    fn claim(&self) -> io::Result<File> {
        for kind in KINDS {
            self.create_directory(kind)?;
        }
        let lock = OpenOptions::new().create(true).truncate(false).write(true).open(self.directory.join(LOCK_FILE))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(io::Error::other("it is in use by another AntTP instance")),
            Err(TryLockError::Error(e)) if e.kind() == io::ErrorKind::Unsupported =>
                warn!("cannot lock [{}], as its file system has no locks: do not use it for another AntTP instance", self.directory.display()),
            Err(TryLockError::Error(e)) => return Err(e),
        }
        Ok(lock)
    }

    /// Reads what an earlier run left, and deletes what nothing needs any more.
    fn load(&mut self) -> io::Result<()> {
        let (payments, payments_unreadable) = self.records::<SavedPayment>(PAYMENTS);
        if payments_unreadable {
            // any write may be paid for, so nothing may be deleted, resumed or paid for
            return Err(io::Error::other(format!("cannot read what queued writes have paid for, in [{}]", self.directory.join(PAYMENTS).display())));
        }
        let saved_chunks = self.saved_chunks()?;
        for kind in KINDS {
            self.remove_temporary_files(kind);
        }
        let (commands, commands_unreadable) = self.records::<SavedCommand>(COMMANDS);
        let commands: Vec<SavedCommand> = commands.into_iter().map(|(_, command)| command).collect();
        if let Some(last) = commands.iter().map(|command| command.order).max() {
            // new commands follow the saved ones, even if the clock has gone back
            LAST.fetch_max(last, Ordering::Relaxed);
        }

        let mut held = HeldChunks::default();
        for address in commands.iter().flat_map(SavedCommand::chunks) {
            held.by_address.entry(address).or_default().holders += 1;
        }
        for (address, size) in saved_chunks {
            if commands_unreadable {
                // any chunk may belong to a command that cannot be read, so keep them all
                held.by_address.entry(address).or_default().holders += 1;
            }
            match held.by_address.get_mut(&address) {
                Some(chunk) => {
                    (chunk.saved, chunk.size) = (true, size);
                    held.size += size;
                }
                // left by a crash while saving or deleting a command
                None => remove_file(&self.chunk_path(&address)),
            }
        }

        let (batches, mut batches_unreadable) = self.records::<SavedBatch>(BATCHES);
        if batches_unreadable && !commands_unreadable && held.by_address.is_empty() {
            // e.g. left by an older version. No command needs a chunk, so they are of no use, and
            // would stop chunk writes from being resumed at every later start
            batches_unreadable = !self.remove_other_records(BATCHES, &batches);
        }
        self.load_payments(payments, &commands, &batches, commands_unreadable || batches_unreadable);
        for (id, batch) in batches {
            let has_payment = self.payment(&id).is_some();
            let is_needed = |address: &XorName| commands_unreadable || held.by_address.contains_key(address);
            let unresolved: HashSet<XorName> = batch.addresses.iter()
                .filter(|address| batch.may_be_paid(address, has_payment) && is_needed(address)).copied().collect();
            if unresolved.is_empty() {
                // nothing was paid for, or the commands that needed it have finished
                remove_file(&self.record_path(BATCHES, &id));
            } else {
                self.unfinished.add(id, batch, unresolved);
            }
        }
        // a chunk missing from disk still belongs to the batch that paid for it, in case it is sent again
        self.batches_unreadable = batches_unreadable;
        self.chunks = Mutex::new(held);
        commands.iter().for_each(|command| self.track_pointer(command));
        Ok(())
    }

    /// Deletes the records of `kind` that are not in `known`. Returns whether they could be.
    fn remove_other_records<T>(&self, kind: &str, known: &[(String, T)]) -> bool {
        let Ok(entries) = fs::read_dir(self.directory.join(kind)) else { return false };
        entries.fold(true, |removed, entry| {
            let Ok(path) = entry.map(|entry| entry.path()) else { return false };
            let is_other = path.extension().is_some_and(|extension| extension == "record")
                && !known.iter().any(|(id, _)| path == self.record_path(kind, id));
            if is_other {
                info!("deleting [{}], as it cannot be read and no queued write needs it", path.display());
                remove_file(&path);
            }
            removed && !(is_other && path.exists())
        })
    }

    /// Keeps the payments that writes have yet to save their proof of, and deletes the others. All
    /// are kept if `keep_all` is set, as the writes they are for may not be known.
    fn load_payments(&mut self, payments: Vec<(String, SavedPayment)>, commands: &[SavedCommand], batches: &[(String, SavedBatch)], keep_all: bool) {
        let mut unproven: HashSet<&str> = batches.iter()
            .filter(|(_, batch)| batch.state.pending_payment.is_some()).map(|(id, _)| id.as_str()).collect();
        unproven.extend(commands.iter()
            .filter(|command| matches!(&command.write, SavedWrite::Pointer(SavedPointer { payment: Some(payment), .. }) if payment.proof.is_none()))
            .map(|command| command.id.as_str()));
        for (id, SavedPayment { writes, transaction }) in payments {
            let owners: HashSet<String> = writes.iter().map(|write| write.owner.clone())
                .filter(|owner| keep_all || unproven.contains(owner.as_str())).collect();
            if owners.is_empty() {
                // not `remove_record`, which does nothing until the store is open
                remove_file(&self.record_path(PAYMENTS, &id));
            } else {
                self.payments.get_mut().unwrap().push((Arc::new(SharedPayment::new(id, writes, Some(transaction))), owners));
            }
        }
    }

    /// The payment that was signed for the write `owner`, until it is released. Does not block.
    pub fn payment(&self, owner: &str) -> Option<Arc<SharedPayment>> {
        self.payments.lock().unwrap().iter().find(|(_, owners)| owners.contains(owner)).map(|(payment, _)| payment.clone())
    }

    /// Saves a payment that was signed, but not sent yet.
    pub fn add_payment(&self, payment: &Arc<SharedPayment>, saved: &SavedPayment) -> io::Result<()> {
        self.save_record(PAYMENTS, &payment.id, saved)?;
        let owners = payment.writes.iter().map(|write| write.owner.clone()).collect();
        self.payments.lock().unwrap().push((payment.clone(), owners));
        Ok(())
    }

    /// Forgets a payment that can never be made.
    pub fn remove_payment(&self, id: &str) {
        self.remove_record(PAYMENTS, id);
        self.payments.lock().unwrap().retain(|(payment, _)| payment.id != id);
    }

    /// Keeps why a payment failed for each of its writes, as only one of them follows it up.
    pub fn fail_payment(&self, payment: &SharedPayment, error: &PaymentError) {
        self.failed_payments.lock().unwrap().extend(payment.writes.iter().map(|write| (write.owner.clone(), error.clone())));
    }

    /// Why the payment of the write `owner` failed, if it has not been told yet.
    pub fn take_failed_payment(&self, owner: &str) -> Option<PaymentError> {
        self.failed_payments.lock().unwrap().remove(owner)
    }

    /// Tells that the write `owner` has saved its proof of payment, or has no more use for one. The
    /// payment is deleted once no write needs it.
    pub fn release_payment(&self, owner: &str) {
        self.failed_payments.lock().unwrap().remove(owner);
        let finished: Vec<_> = self.payments.lock().unwrap()
            .extract_if(.., |(_, owners)| owners.remove(owner) && owners.is_empty()).collect();
        for (payment, _) in finished {
            self.remove_record(PAYMENTS, &payment.id);
        }
    }

    /// The writes an earlier run left to finish, oldest first. Those that cannot be resumed safely
    /// are left on disk.
    pub fn resumable(&self) -> Vec<SavedCommand> {
        let mut commands = self.commands();
        if self.batches_unreadable {
            let before = commands.len();
            commands.retain(|command| matches!(command.write, SavedWrite::Pointer(_)));
            error!("Cannot read what some queued chunks have paid for, so [{}] writes are not resumed, as that could pay twice. They are kept in [{}]",
                before - commands.len(), self.directory.display());
        }
        commands
    }

    /// The saved commands, oldest first. Unreadable ones are left on disk and skipped.
    pub fn commands(&self) -> Vec<SavedCommand> {
        if self.closed_reason().is_some() {
            return vec![];
        }
        let mut commands: Vec<SavedCommand> = self.records(COMMANDS).0.into_iter().map(|(_, command)| command).collect();
        commands.sort_by_key(|command| command.order);
        commands
    }

    /// The content of a queued chunk, or `None` if it is not queued. Fails if the file is damaged.
    pub fn chunk(&self, address: &XorName) -> io::Result<Option<DataChunk>> {
        if !self.chunks.lock().unwrap().by_address.get(address).is_some_and(|chunk| chunk.saved) {
            return Ok(None);
        }
        let content = match fs::read(self.chunk_path(address)) {
            Ok(content) => Bytes::from(content),
            // its last command finished meanwhile
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        if compute_address(&content) != *address {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("queued chunk [{}] is damaged", hex::encode(address))));
        }
        Ok(Some(DataChunk::new(*address, content)))
    }

    /// Reads a queued chunk for the command that stores it.
    pub async fn load_chunk(self: &Arc<Self>, address: XorName) -> Result<DataChunk, CommandError> {
        match self.run(move |store| store.chunk(&address)).await {
            Ok(Some(chunk)) => Ok(chunk),
            Ok(None) => Err(CommandError::Unrecoverable(format!("queued chunk [{}] is missing", hex::encode(address)))),
            Err(e) if e.kind() == io::ErrorKind::InvalidData => Err(CommandError::Unrecoverable(e.to_string())),
            Err(e) => Err(CommandError::Recoverable(format!("cannot read queued chunk [{}]: {}", hex::encode(address), e))),
        }
    }

    /// The newest queued state of the pointer at `address`. Does not block.
    pub fn pointer(&self, address: &XorName) -> Option<Pointer> {
        self.pointers.lock().unwrap().values()
            .filter(|(_, pointer)| pointer.address() == *address)
            .max_by_key(|(order, pointer)| (pointer.counter(), *order))
            .map(|(_, pointer)| pointer.clone())
    }

    fn track_pointer(&self, command: &SavedCommand) {
        let SavedWrite::Pointer(saved) = &command.write else { return };
        match Pointer::from_bytes(&saved.record) {
            Ok(pointer) => { self.pointers.lock().unwrap().insert(command.id.clone(), (command.order, pointer)); }
            Err(e) => warn!("cannot read the pointer of queued write [{}]: {}", command.id, e),
        }
    }

    /// The addresses and sizes of the chunks on disk.
    fn saved_chunks(&self) -> io::Result<Vec<(XorName, u64)>> {
        let mut chunks = vec![];
        for entry in fs::read_dir(self.directory.join(CHUNKS))? {
            let entry = entry?;
            let mut address = XorName::default();
            let name = entry.file_name();
            if name.to_str().is_some_and(|name| hex::decode_to_slice(name, &mut address).is_ok()) {
                let metadata = entry.metadata()?;
                if metadata.is_file() {
                    chunks.push((address, metadata.len()));
                }
            }
        }
        Ok(chunks)
    }

    /// Deletes files left half written by a crash.
    fn remove_temporary_files(&self, kind: &str) {
        let Ok(entries) = fs::read_dir(self.directory.join(kind)) else { return };
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with(TEMPORARY_PREFIX) {
                remove_file(&entry.path());
            }
        }
    }

    /// Saves a command and the chunks it needs. Once this returns, the command survives a crash.
    ///
    /// Fails with `QuotaExceeded` if there is no room for the chunks until other writes finish, or
    /// `FileTooLarge` if there never will be.
    pub fn add_command(&self, command: &SavedCommand, chunks: &[DataChunk]) -> io::Result<()> {
        self.hold_chunks(chunks)?;
        self.save_command(command).inspect_err(|_| {
            self.release_chunks(&chunks.iter().map(|chunk| chunk.address).collect::<Vec<_>>());
        })
    }

    /// Saves the progress of a command, replacing what was saved before.
    pub fn save_command(&self, command: &SavedCommand) -> io::Result<()> {
        self.save_record(COMMANDS, &command.id, command)?;
        self.track_pointer(command);
        Ok(())
    }

    /// Deletes a finished command, and its chunks unless other commands still need them.
    pub fn remove_command(&self, command: &SavedCommand) {
        self.remove_record(COMMANDS, &command.id);
        self.release_payment(&command.id);
        self.pointers.lock().unwrap().remove(&command.id);
        self.release_chunks(&command.chunks());
    }

    /// Deletes a command that succeeded, along with earlier ones that failed after paying but have
    /// nothing left to do now: chunk writes whose chunks this one stored, and older writes to its pointer.
    pub fn complete_command(&self, command: &SavedCommand) {
        let stored: HashSet<XorName> = command.chunks().into_iter().collect();
        let done: Vec<SavedCommand> = self.given_up.lock().unwrap()
            .extract_if(.., |failed| failed.id != command.id && failed.chunks().iter().all(|address| stored.contains(address)))
            .collect();
        done.iter().for_each(|failed| self.remove_command(failed));

        // writes to a pointer finish in order, so any that are older have failed
        let superseded: Vec<String> = {
            let pointers = self.pointers.lock().unwrap();
            match pointers.get(&command.id) {
                Some((order, pointer)) => pointers.iter()
                    .filter(|(_, (other_order, other))| other_order < order && other.address() == pointer.address())
                    .map(|(id, _)| id.clone()).collect(),
                None => vec![],
            }
        };
        for id in superseded {
            self.remove_record(COMMANDS, &id);
            self.release_payment(&id);
            self.pointers.lock().unwrap().remove(&id);
        }
        self.remove_command(command);
    }

    /// Keeps a chunk write that failed after paying, or possibly paying, to be finished later.
    pub fn keep_command(&self, command: &SavedCommand) {
        self.given_up.lock().unwrap().push(command.clone());
    }

    pub fn save_batch(&self, id: &str, batch: &SavedBatch) -> io::Result<()> {
        self.save_record(BATCHES, id, batch)
    }

    pub fn remove_batch(&self, id: &str) {
        self.remove_record(BATCHES, id);
        self.release_payment(id);
    }

    /// Runs `action` on the blocking pool.
    pub async fn run<T: Send + 'static>(self: &Arc<Self>, action: impl FnOnce(&Self) -> T + Send + 'static) -> T {
        let store = self.clone();
        tokio::task::spawn_blocking(move || action(&store)).await.expect("queue store task panicked")
    }

    fn hold_chunks(&self, chunks: &[DataChunk]) -> io::Result<()> {
        drop(self.keep_open()?);
        {
            let mut held = self.chunks.lock().unwrap();
            self.check_room(&held, chunks)?;
            for chunk in chunks {
                let entry = held.by_address.entry(chunk.address).or_default();
                entry.holders += 1;
                let new_size = if entry.size == 0 { chunk.content.len() as u64 } else { 0 };
                entry.size += new_size;
                held.size += new_size;
            }
        }
        // not under the lock, so one upload does not hold up another. Two commands saving the
        // same chunk at once both write it, which is harmless as the content is the same. A chunk
        // that is already queued is checked, as sending it again should repair a damaged one.
        let unsaved: Vec<&DataChunk> = chunks.iter()
            .filter(|chunk| !matches!(self.chunk(&chunk.address), Ok(Some(_))))
            .collect();
        let saved = self.save_chunks(&unsaved);
        if saved.is_err() {
            self.release_chunks(&chunks.iter().map(|chunk| chunk.address).collect::<Vec<_>>());
            return saved;
        }
        let mut held = self.chunks.lock().unwrap();
        for chunk in unsaved {
            if let Some(entry) = held.by_address.get_mut(&chunk.address) {
                let (old_size, size) = (entry.size, chunk.content.len() as u64);
                (entry.saved, entry.size) = (true, size);
                held.size = held.size - old_size + size;
            }
        }
        Ok(())
    }

    /// Checks that the chunks fit, so a whole upload is refused before any of it is written.
    fn check_room(&self, held: &HeldChunks, chunks: &[DataChunk]) -> io::Result<()> {
        let sizes: HashMap<XorName, u64> = chunks.iter().map(|chunk| (chunk.address, chunk.content.len() as u64)).collect();
        let total: u64 = sizes.values().sum();
        let new: u64 = sizes.iter()
            .filter(|(address, _)| held.by_address.get(*address).is_none_or(|chunk| chunk.size == 0))
            .map(|(_, size)| size).sum();
        if total > self.max_size {
            Err(io::Error::new(io::ErrorKind::FileTooLarge,
                format!("[{}] bytes of chunks can never fit in the write queue of [{}] bytes (see --queue-size)", total, self.max_size)))
        } else if held.size + new > self.max_size {
            Err(io::Error::new(io::ErrorKind::QuotaExceeded,
                format!("the write queue holds [{}] of [{}] bytes, with no room for [{}] more until other writes finish (see --queue-size)", held.size, self.max_size, new)))
        } else {
            Ok(())
        }
    }

    fn save_chunks(&self, chunks: &[&DataChunk]) -> io::Result<()> {
        if chunks.is_empty() {
            return Ok(());
        }
        let _open = self.keep_open()?;
        let directory = self.create_directory(CHUNKS)?;
        for chunk in chunks {
            replace_file(&directory, &self.chunk_path(&chunk.address), &chunk.content)?;
        }
        sync_directory(&directory)
    }

    fn release_chunks(&self, addresses: &[XorName]) {
        let mut held = self.chunks.lock().unwrap();
        for address in addresses {
            let Some(chunk) = held.by_address.get_mut(address) else { continue };
            chunk.holders -= 1;
            if chunk.holders == 0 {
                let size = chunk.size;
                held.by_address.remove(address);
                held.size -= size;
                // under the lock, so this cannot delete the file of a command added meanwhile
                if let Ok(_open) = self.keep_open() {
                    remove_file(&self.chunk_path(address));
                }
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
        let _open = self.keep_open()?;
        let content = rmp_serde::to_vec_named(record).map_err(io::Error::other)?;
        let directory = self.create_directory(kind)?;
        replace_file(&directory, &self.record_path(kind, id), &content)?;
        sync_directory(&directory)
    }

    fn remove_record(&self, kind: &str, id: &str) {
        let Ok(_open) = self.keep_open() else { return };
        remove_file(&self.record_path(kind, id));
    }

    /// The records that can be read, with their ids, and whether there are any that cannot.
    fn records<T: DeserializeOwned>(&self, kind: &str) -> (Vec<(String, T)>, bool) {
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
        // collected first, so that failing to list an entry is noticed
        let entries: Vec<_> = entries.filter_map(|entry| entry.inspect_err(|_| unreadable = true).ok()).collect();
        let records = entries.into_iter()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "record"))
            .filter_map(|path| {
                let record = fs::read(&path).map_err(|e| e.to_string())
                    .and_then(|content| rmp_serde::from_slice(&content).map_err(|e| e.to_string()));
                record.inspect_err(|e| {
                    unreadable = true;
                    warn!("cannot read queued write [{}]: {}", path.display(), e);
                }).ok().map(|record| (path.file_stem().unwrap_or_default().to_string_lossy().into_owned(), record))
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
    let mut file = temporary_file(directory)?;
    file.write_all(content)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

fn temporary_file(directory: &Path) -> io::Result<tempfile::NamedTempFile> {
    tempfile::Builder::new().prefix(TEMPORARY_PREFIX).tempfile_in(directory)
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
pub mod tests {
    use super::*;
    use ant_core::data::{ml_dsa_65, PointerTarget, PointerTargetKind};

    const ROOM: u64 = 1024;

    fn open(directory: &tempfile::TempDir) -> QueueStore {
        open_when_released(directory.path(), ROOM)
    }

    /// Opens a store that may have only just been closed. A process that another test is starting can
    /// hold its lock for a moment after that.
    pub fn open_when_released(directory: &Path, max_size: u64) -> QueueStore {
        let store = try_open_when_released(directory, max_size);
        assert_eq!(store.closed_reason(), None);
        store
    }

    /// As [`open_when_released`], but the store may be closed for another reason.
    pub fn try_open_when_released(directory: &Path, max_size: u64) -> QueueStore {
        for _ in 0..50 {
            let store = QueueStore::open(directory, max_size);
            if !store.closed_reason().is_some_and(|reason| reason.contains("in use")) {
                return store;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        panic!("the queue was not released");
    }

    fn chunk(byte: u8) -> DataChunk {
        DataChunk::from_content(Bytes::from(vec![byte; 8]))
    }

    fn upload(id: u128, chunks: &[DataChunk]) -> SavedCommand {
        let addresses = chunks.iter().map(|chunk| chunk.address).collect();
        SavedCommand::new(id, SavedWrite::PublicData { address: chunks[0].address, chunks: addresses, size: 0 })
    }

    fn files(store: &QueueStore, kind: &str) -> usize {
        fs::read_dir(store.directory.join(kind)).map(|entries| entries.count()).unwrap_or(0)
    }

    #[test]
    fn test_saved_command_survives_reopening() {
        let directory = tempfile::tempdir().unwrap();
        let first = upload(1, &[chunk(1), chunk(2)]);
        let second = SavedCommand::new(2, SavedWrite::Chunk { address: chunk(3).address, size: 8 });
        {
            let store = open(&directory);
            store.add_command(&first, &[chunk(1), chunk(2)]).unwrap();
            store.add_command(&second, &[chunk(3)]).unwrap();
        }

        let store = open(&directory);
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
        open(&directory).add_command(&first, &[chunk(1), chunk(2)]).unwrap();

        // also holds for a command left by an earlier run
        let store = open(&directory);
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
        let store = open(&directory);
        store.add_command(&upload(1, &[chunk(1)]), &[chunk(1)]).unwrap();
        let broken = store.record_path(COMMANDS, "broken");
        fs::write(&broken, b"not a record").unwrap();
        drop(store);

        assert_eq!(open(&directory).commands().len(), 1);
        assert!(broken.exists());
    }

    #[test]
    fn test_chunks_are_not_deleted_while_a_command_cannot_be_read() {
        let directory = tempfile::tempdir().unwrap();
        let paid = upload(1, &[chunk(1), chunk(2)]);
        let store = open(&directory);
        store.add_command(&paid, &[chunk(1), chunk(2)]).unwrap();
        fs::write(store.record_path(COMMANDS, &paid.id), b"from another version").unwrap();
        drop(store);

        let store = open(&directory);
        let shares_chunk = upload(2, &[chunk(1), chunk(3)]);
        store.add_command(&shares_chunk, &[chunk(1), chunk(3)]).unwrap();
        store.remove_command(&shares_chunk);
        assert!(store.chunk_path(&chunk(1).address).exists(), "may be needed by the unreadable command");
        assert!(!store.chunk_path(&chunk(3).address).exists(), "only needed by the finished command");
    }

    #[tokio::test]
    async fn test_stopped_store_releases_the_directory_and_changes_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(open(&directory));
        let command = upload(1, &[chunk(1)]);
        store.add_command(&command, &[chunk(1)]).unwrap();
        let uploading = store.tasks.spawn(std::future::pending::<()>());
        // others still hold it, as parts of a stopped server can
        let held = store.clone();
        store.stop().await;
        assert!(uploading.await.unwrap().is_none());

        // not `open`, which waits for the lock to be released
        let next = QueueStore::open(directory.path(), ROOM);
        assert_eq!(next.closed_reason(), None);
        assert_eq!(held.closed_reason(), Some("AntTP has stopped"));
        assert!(held.add_command(&upload(2, &[chunk(2)]), &[chunk(2)]).is_err());
        assert!(held.check_writable().is_err());
        held.complete_command(&command);
        assert!(next.chunk(&chunk(1).address).unwrap().is_some(), "must not delete what the next store uses");
        assert_eq!(next.commands().len(), 1);
        assert!(!next.chunk_path(&chunk(2).address).exists());
    }

    #[test]
    fn test_directory_is_created_and_locked() {
        let parent = tempfile::tempdir().unwrap();
        let directory = parent.path().join("new").join("queue");
        let first = QueueStore::open(&directory, ROOM);
        assert_eq!(first.closed_reason(), None);
        let command = upload(1, &[chunk(1)]);
        first.add_command(&command, &[chunk(1)]).unwrap();

        // another instance must not resume, delete or add writes
        let second = QueueStore::open(&directory, ROOM);
        assert!(second.closed_reason().unwrap().contains("another AntTP instance"));
        assert!(second.commands().is_empty() && second.chunk(&chunk(1).address).unwrap().is_none());
        assert!(second.add_command(&upload(2, &[chunk(2)]), &[chunk(2)]).is_err());
        second.remove_command(&command);
        assert_eq!((files(&first, CHUNKS), files(&first, COMMANDS)), (1, 1));

        drop(first);
        let third = QueueStore::open(&directory, ROOM);
        assert_eq!((third.closed_reason(), third.commands().len()), (None, 1));
    }

    #[test]
    fn test_unusable_directory_closes_the_store() {
        let parent = tempfile::tempdir().unwrap();
        let file = parent.path().join("file");
        fs::write(&file, b"").unwrap();
        let store = QueueStore::open(file.join("queue"), ROOM);
        assert!(store.closed_reason().is_some());
        assert!(store.add_command(&upload(1, &[chunk(1)]), &[chunk(1)]).is_err());
    }

    #[test]
    fn test_failure_to_save_keeps_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(&directory);
        // a file where the commands directory should be
        fs::remove_dir(directory.path().join(COMMANDS)).unwrap();
        fs::write(directory.path().join(COMMANDS), b"").unwrap();
        assert!(store.add_command(&upload(1, &[chunk(1)]), &[chunk(1)]).is_err());
        assert_eq!(files(&store, CHUNKS), 0);
        assert_eq!(store.chunks.lock().unwrap().size, 0);
    }

    #[test]
    fn test_files_left_by_a_crash_are_deleted() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(&directory);
        store.add_command(&upload(1, &[chunk(1)]), &[chunk(1)]).unwrap();
        // stopped after saving a chunk but not its command, and half way through writing files
        fs::write(store.chunk_path(&chunk(2).address), chunk(2).content).unwrap();
        for kind in KINDS {
            fs::write(directory.path().join(kind).join(format!("{}abc", TEMPORARY_PREFIX)), b"half").unwrap();
        }
        let unrelated = directory.path().join(CHUNKS).join("notes.txt");
        fs::write(&unrelated, b"not ours").unwrap();
        drop(store);

        let store = open(&directory);
        assert_eq!((files(&store, CHUNKS), files(&store, COMMANDS), files(&store, BATCHES)), (2, 1, 0));
        assert!(store.chunk_path(&chunk(1).address).exists() && unrelated.exists());
    }

    #[test]
    fn test_queue_size_is_limited() {
        let directory = tempfile::tempdir().unwrap();
        let first = upload(1, &[chunk(1), chunk(2)]);
        let kind = |store: &QueueStore, id, chunks: &[DataChunk]| store.add_command(&upload(id, chunks), chunks).unwrap_err().kind();
        {
            // room for 3 chunks of 8 bytes
            let store = QueueStore::open(directory.path(), 24);
            store.add_command(&first, &[chunk(1), chunk(2)]).unwrap();
            assert_eq!(kind(&store, 2, &[chunk(3), chunk(4)]), io::ErrorKind::QuotaExceeded);
            assert_eq!(kind(&store, 2, &[chunk(1), chunk(2), chunk(3), chunk(4)]), io::ErrorKind::FileTooLarge);
            assert_eq!((files(&store, CHUNKS), files(&store, COMMANDS)), (2, 1), "nothing is kept of a refused write");
            // a chunk that is already queued takes no more room
            store.add_command(&upload(3, &[chunk(2), chunk(3)]), &[chunk(2), chunk(3)]).unwrap();
        }

        // what an earlier run left counts too
        let store = QueueStore::open(directory.path(), 24);
        assert_eq!(kind(&store, 4, &[chunk(4)]), io::ErrorKind::QuotaExceeded);
        store.remove_command(&first);
        store.add_command(&upload(4, &[chunk(4)]), &[chunk(4)]).unwrap();
    }

    #[test]
    fn test_queued_chunk_can_be_read() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(&directory);
        let command = upload(1, &[chunk(1)]);
        assert!(store.chunk(&chunk(1).address).unwrap().is_none());
        store.add_command(&command, &[chunk(1)]).unwrap();
        assert_eq!(store.chunk(&chunk(1).address).unwrap().unwrap().content, chunk(1).content);

        fs::write(store.chunk_path(&chunk(1).address), b"damaged").unwrap();
        assert_eq!(store.chunk(&chunk(1).address).unwrap_err().kind(), io::ErrorKind::InvalidData);
        store.remove_command(&command);
        assert!(store.chunk(&chunk(1).address).unwrap().is_none());
    }

    #[test]
    fn test_newest_queued_pointer_is_found() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(&directory);
        let (owner, secret_key) = ml_dsa_65().generate_keypair_from_seed(&[1; 32]);
        let target = |byte| PointerTarget::new(PointerTargetKind::Chunk, [byte; 32]);
        let first = Pointer::create(&secret_key, &owner, target(1)).unwrap();
        let second = first.update(&secret_key, target(2)).unwrap();
        let save = |id, pointer: &Pointer| SavedCommand::new(id, SavedWrite::Pointer(SavedPointer {
            action: PointerAction::Update, record: pointer.to_bytes(), payment: None,
        }));
        let (newer, older) = (save(2, &second), save(1, &first));
        store.add_command(&newer, &[]).unwrap();
        store.add_command(&older, &[]).unwrap();
        drop(store);

        let store = open(&directory);
        assert_eq!(store.pointer(&first.address()).unwrap().counter(), 1);
        store.remove_command(&newer);
        assert_eq!(store.pointer(&first.address()).unwrap().counter(), 0);
        store.remove_command(&older);
        assert!(store.pointer(&first.address()).is_none());
    }

    #[test]
    fn test_chunk_writes_are_not_resumed_while_a_batch_cannot_be_read() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(&directory);
        store.add_command(&upload(1, &[chunk(1)]), &[chunk(1)]).unwrap();
        assert_eq!(store.resumable().len(), 1);
        fs::write(store.record_path(BATCHES, "broken"), b"from another version").unwrap();
        drop(store);

        let store = open(&directory);
        assert!(store.resumable().is_empty(), "its chunks may be paid for");
        assert_eq!((files(&store, CHUNKS), files(&store, COMMANDS), files(&store, BATCHES)), (1, 1, 1));
    }

    #[test]
    fn test_unreadable_batch_is_deleted_if_no_command_needs_a_chunk() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(&directory);
        // as saved by older versions, where `paid` was a set
        #[derive(Serialize)]
        struct OldBatch { addresses: Vec<XorName>, paid: HashSet<XorName>, state: UploadState }
        let old = OldBatch { addresses: vec![chunk(1).address], paid: HashSet::new(), state: UploadState::default() };
        store.save_record(BATCHES, "old", &old).unwrap();
        assert!(store.records::<SavedBatch>(BATCHES).1, "must not be readable");
        drop(store);

        let store = open(&directory);
        assert_eq!(files(&store, BATCHES), 0);
        store.add_command(&upload(1, &[chunk(2)]), &[chunk(2)]).unwrap();
        assert_eq!(store.resumable().len(), 1);
        drop(store);
        assert_eq!(open(&directory).resumable().len(), 1);
    }

    #[test]
    fn test_store_stays_closed_if_its_chunks_cannot_be_listed() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(&directory);
        store.add_command(&upload(1, &[chunk(1)]), &[chunk(1)]).unwrap();
        let batch = SavedBatch { addresses: vec![chunk(1).address], paid: HashMap::from([(chunk(1).address, "payment".to_string())]), state: UploadState::default() };
        store.save_batch("paid", &batch).unwrap();
        drop(store);
        let chunks = directory.path().join(CHUNKS);
        fs::rename(&chunks, directory.path().join("moved")).unwrap();
        fs::write(&chunks, b"").unwrap();
        assert!(QueueStore::open(directory.path(), ROOM).closed_reason().is_some());

        fs::remove_file(&chunks).unwrap();
        fs::rename(directory.path().join("moved"), &chunks).unwrap();
        let store = open(&directory);
        assert_eq!((files(&store, CHUNKS), files(&store, COMMANDS), files(&store, BATCHES)), (1, 1, 1));
    }

    #[test]
    fn test_batch_that_no_command_needs_is_deleted_at_startup() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(&directory);
        let batch = SavedBatch { addresses: vec![chunk(1).address], paid: HashMap::from([(chunk(1).address, "payment".to_string())]), state: UploadState::default() };
        store.save_batch("finished", &batch).unwrap();
        drop(store);
        assert_eq!(files(&open(&directory), BATCHES), 0);
    }

    #[test]
    fn test_payment_is_kept_for_a_chunk_that_is_missing() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(&directory);
        store.add_command(&upload(1, &[chunk(1)]), &[chunk(1)]).unwrap();
        let batch = SavedBatch { addresses: vec![chunk(1).address], paid: HashMap::from([(chunk(1).address, "payment".to_string())]), state: UploadState::default() };
        store.save_batch("paid", &batch).unwrap();
        fs::remove_file(store.chunk_path(&chunk(1).address)).unwrap();
        drop(store);

        let store = open(&directory);
        assert!(store.unfinished.get(&chunk(1).address).is_some());
        // sent again, it is there to be finished
        store.add_command(&upload(2, &[chunk(1)]), &[chunk(1)]).unwrap();
        assert!(store.chunk(&chunk(1).address).unwrap().is_some());
    }

    #[test]
    fn test_sending_a_chunk_again_repairs_it() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(&directory);
        let first = upload(1, &[chunk(1)]);
        store.add_command(&first, &[chunk(1)]).unwrap();
        for damage in [Some(b"bad"), None] {
            match damage {
                Some(content) => fs::write(store.chunk_path(&chunk(1).address), content).unwrap(),
                None => fs::remove_file(store.chunk_path(&chunk(1).address)).unwrap(),
            }
            let second = upload(2, &[chunk(1)]);
            store.add_command(&second, &[chunk(1)]).unwrap();
            assert!(store.chunk(&chunk(1).address).unwrap().is_some());
            store.remove_command(&second);
        }
        assert_eq!(store.chunks.lock().unwrap().size, 8);
        store.remove_command(&first);
        assert_eq!(store.chunks.lock().unwrap().size, 0);
    }

    #[test]
    fn test_success_removes_the_failed_write_it_repeats() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(&directory);
        let (failed, other) = (upload(1, &[chunk(1), chunk(2)]), upload(2, &[chunk(2), chunk(3)]));
        store.add_command(&failed, &[chunk(1), chunk(2)]).unwrap();
        store.add_command(&other, &[chunk(2), chunk(3)]).unwrap();
        store.keep_command(&failed);
        store.keep_command(&other);

        let again = upload(3, &[chunk(1), chunk(2)]);
        store.add_command(&again, &[chunk(1), chunk(2)]).unwrap();
        store.complete_command(&again);
        assert_eq!((files(&store, CHUNKS), files(&store, COMMANDS)), (2, 1), "only the other failed write is left");
        assert_eq!(store.chunks.lock().unwrap().size, 16);
    }

    #[test]
    fn test_success_removes_older_writes_to_the_same_pointer() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(&directory);
        let save = |id, seed, target| {
            let (owner, secret_key) = ml_dsa_65().generate_keypair_from_seed(&[seed; 32]);
            let pointer = Pointer::create(&secret_key, &owner, PointerTarget::new(PointerTargetKind::Chunk, [target; 32])).unwrap();
            let write = SavedWrite::Pointer(SavedPointer { action: PointerAction::Update, record: pointer.to_bytes(), payment: None });
            let command = SavedCommand::new(id, write);
            store.add_command(&command, &[]).unwrap();
            (command, pointer)
        };
        let (failed, _) = save(1, 1, 1);
        let (other, _) = save(2, 2, 1);
        let (newer, _) = save(3, 1, 2);
        let (latest, pointer) = save(4, 1, 3);
        store.complete_command(&newer);
        let left: Vec<String> = store.commands().into_iter().map(|command| command.id).collect();
        assert_eq!(left, vec![other.id, latest.id], "[{}] must not be resumed over a newer write", failed.id);
        assert_eq!(store.pointer(&pointer.address()).unwrap().state_id(), pointer.state_id());
    }

    #[test]
    fn test_order_always_increases() {
        let orders: Vec<u64> = (0..1000).map(|_| next_order()).collect();
        assert!(orders.windows(2).all(|pair| pair[0] < pair[1]));
    }
}
