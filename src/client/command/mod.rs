#![cfg_attr(test, warn(unused_imports, unused_variables, dead_code))]
use std::io;
use async_trait::async_trait;
use indexmap::IndexMap;
use crate::client::command::error::CommandError;

#[async_trait]
pub trait Command: Send {
    async fn execute(&self) -> Result<(), CommandError>;

    fn action_hash(&self) -> Vec<u8>;

    fn id(&self) -> u128;

    fn name(&self) -> String {
        "Command".to_string()
    }

    fn properties(&self) -> IndexMap<String, String> {
        IndexMap::new()
    }

    /// Commands with the same key (e.g. writes to the same pointer) run one at a time, in the order
    /// they were sent, and one that repeats the last is skipped. By default, only identical actions
    /// share a key. Commands without a key need no order: they run at once, however many there are.
    fn key(&self) -> Option<Vec<u8>> {
        Some(self.action_hash())
    }

    /// The address of the content this command stores, for those that need it (see [`Command::needs`]).
    fn stores(&self) -> Option<Vec<u8>> {
        None
    }

    /// Keys of commands this one depends on: it waits until those sent before it have finished,
    /// whether or not they succeeded.
    fn depends_on(&self) -> Option<Vec<u8>> {
        None
    }

    /// The content, or key, that must be there first (e.g. what a pointer points to): if a command
    /// sent before this one is still to store it, this one waits, and fails if that fails.
    fn needs(&self) -> Option<Vec<u8>> {
        None
    }

    /// How many chunks this command stores through the chunk batcher. It may be held back until
    /// there are enough to fill a batch.
    fn chunk_count(&self) -> usize {
        0
    }

    /// Whether an earlier run or attempt paid for this command, or may have. If so, it is neither
    /// held back nor cleared.
    fn may_be_paid(&self) -> bool {
        false
    }

    /// When the command was queued (see [`SavedCommand::order`]), or 0 if it is not saved.
    ///
    /// [`SavedCommand::order`]: crate::client::write_queue::queue_store::SavedCommand::order
    fn order(&self) -> u64 {
        0
    }

    /// Saves the command to disk before it is queued, so it is not lost if AntTP stops. Called on
    /// the blocking pool; by default, nothing is saved.
    fn save(&self) -> io::Result<()> {
        Ok(())
    }

    /// Called on the blocking pool once the command will not run again, with the error if it
    /// failed, to delete what [`Command::save`] saved.
    fn finished(&self, _error: Option<&CommandError>) {}
}

pub mod pointer;
pub mod executor;
pub mod chunk;
pub mod public_data;
pub mod error;
pub mod resume;
pub mod command_details;
//pub mod access_checker;
//pub mod bookmark_resolver;
