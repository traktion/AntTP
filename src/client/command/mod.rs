#![cfg_attr(test, warn(unused_imports, unused_variables, dead_code))]
use std::io;
use async_trait::async_trait;
use crate::client::command::command_details::CommandPayload;
use crate::client::command::error::CommandError;

pub use crate::client::command::context::{ChunkTracker, CommandContext};

/// Where the executor runs a command.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum CommandLane {
    /// Commands with the same key run one at a time, in the order they were sent.
    Keyed(Vec<u8>),
    /// Long-running commands (e.g. whole uploads), kept apart so they do not hold up others.
    Bulk,
    /// Commands with no ordering needs (e.g. content-addressed chunks), run concurrently so
    /// they can be gathered into batches. Identical commands are not skipped.
    Unordered,
}

#[async_trait]
pub trait Command: Send {
    /// Runs the command, reporting what it is doing through `ctx`.
    async fn execute(&self, ctx: &CommandContext) -> Result<(), CommandError>;

    fn action_hash(&self) -> Vec<u8>;

    fn id(&self) -> u128;

    fn name(&self) -> String {
        "Command".to_string()
    }

    /// What the command writes, for listing it. Must not hold secrets.
    fn payload(&self) -> CommandPayload {
        CommandPayload::default()
    }

    /// The lane this command runs on. Commands that must keep their order (e.g. writes to
    /// the same pointer) must share a key; by default, only identical actions do.
    fn lane(&self) -> CommandLane {
        CommandLane::Keyed(self.action_hash())
    }

    /// Keys of other lanes this command depends on: it waits until every command sent
    /// before it with one of these keys has finished.
    fn depends_on(&self) -> Vec<Vec<u8>> {
        vec![]
    }

    /// Saves the command to disk before it is queued, so it is not lost if AntTP stops. Called on
    /// the blocking pool; by default, nothing is saved.
    fn save(&self) -> io::Result<()> {
        Ok(())
    }

    /// Whether the command paid for something, or may have, that is not stored yet. If so, it is
    /// listed as unresolved when it fails, whatever its last error was.
    fn may_be_paid(&self) -> bool {
        false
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
pub mod registry;
pub mod query;
pub mod queue;
pub mod context;
//pub mod access_checker;
//pub mod bookmark_resolver;
