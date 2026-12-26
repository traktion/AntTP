use std::collections::BTreeMap;
use std::fmt::{Debug, Display, Formatter};
use std::time::{SystemTime, UNIX_EPOCH};
use rmcp::schemars;
use rmcp::schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use crate::client::command::Command;
use crate::client::command::error::CommandError;

/// The most times a command is tried: once, then up to 5 retries after recoverable errors.
pub const MAX_ATTEMPTS: u32 = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema, JsonSchema)]
pub enum CommandState {
    WAITING, RUNNING, COMPLETED, ABORTED, FAILED,
}

impl Display for CommandState {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self)
    }
}

/// What a command is doing, in more detail than its state.
///
/// The chunk stages are declared in the order a chunk goes through them, as a command with chunks
/// in several stages at once shows the furthest one along.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, ToSchema, JsonSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Stage {
    /// Waiting: restored from disk, and waiting for a network connection.
    Offline,
    /// Waiting for its turn in its queue.
    Queued,
    /// Waiting for the commands in `blocked_by`. A running command can be blocked too.
    Blocked,
    /// Running, with no more detail.
    Executing,
    /// Running: chunks are waiting to join a payment batch.
    Batching,
    /// Running: getting prices.
    Quoting,
    /// Running: waiting for the wallet, or for the payment to confirm.
    Paying,
    /// Running: following up a payment with an unclear outcome.
    CheckingPayment,
    /// Running: paid for, and being sent to the network.
    Storing,
    /// Running: waiting to try again after a recoverable error.
    Retrying,
    /// Aborted, as it was identical to the last successful command on its queue.
    Duplicate,
}

impl Display for Stage {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let name = serde_json::to_value(self).ok().and_then(|value| value.as_str().map(str::to_string)).unwrap_or_default();
        f.write_str(&name)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema, JsonSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum QueueType {
    /// Long-running commands (e.g. whole uploads), kept apart so they don't hold up others.
    Bulk,
    /// Commands that run one at a time, in order, with others that share their key.
    Keyed,
    /// Commands with no ordering needs (e.g. chunks), run concurrently.
    Unordered,
    /// Every command, one at a time, when there is only one lane.
    Shared,
}

/// The queue a command runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CommandQueuePosition {
    #[serde(rename = "type")]
    pub queue_type: QueueType,
    /// The lane the command runs on. With one lane, every command runs on lane 0, of type `SHARED`.
    pub lane: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorKind {
    /// Tried again, up to the most attempts.
    Recoverable,
    /// Would fail the same way again.
    Unrecoverable,
    /// Paid for, or possibly paid for, but not stored. Kept on disk to be finished later.
    Unresolved,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CommandErrorDetails {
    pub kind: ErrorKind,
    pub message: String,
    /// When the error happened, in milliseconds since the Unix epoch.
    pub at: u64,
}

impl CommandErrorDetails {
    pub fn new(error: &CommandError) -> Self {
        let (kind, message) = match error {
            CommandError::Recoverable(message) => (ErrorKind::Recoverable, message),
            CommandError::Unrecoverable(message) => (ErrorKind::Unrecoverable, message),
            CommandError::Unresolved(message) => (ErrorKind::Unresolved, message),
        };
        Self { kind, message: message.clone(), at: now() }
    }
}

/// What a command writes, where it applies.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CommandPayload {
    /// The address written to, in hex.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// The address a pointer points to, in hex.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// The bytes to store, in every chunk.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// The chunks to store.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chunks: Option<u64>,
}

/// How many of a command's chunks are stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CommandProgress {
    pub stored: u64,
    pub total: u64,
}

/// The current time, in milliseconds since the Unix epoch.
pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|now| now.as_millis() as u64).unwrap_or(0)
}

#[derive(Clone, Debug)]
pub struct CommandDetails {
    id: u128,
    name: String,
    state: CommandState,
    /// The stage the command itself is at. Chunk stages are shown instead while it is executing.
    stage: Option<Stage>,
    /// How many of the command's chunks are at each stage.
    chunk_stages: BTreeMap<Stage, usize>,
    queue: CommandQueuePosition,
    blocked_by: Vec<u128>,
    attempt: u32,
    next_attempt_at: Option<u64>,
    error: Option<CommandErrorDetails>,
    restored: bool,
    payload: CommandPayload,
    progress: Option<CommandProgress>,
    batch_ids: Vec<String>,
    waiting_at: u64,
    running_at: Option<u64>,
    terminated_at: Option<u64>,
    updated_at: u64,
}

impl CommandDetails {
    /// A command that has been accepted. A restored one waits for a network connection first.
    pub fn new(command: &dyn Command, queue: CommandQueuePosition, restored: bool) -> Self {
        let now = now();
        Self {
            id: command.id(),
            name: command.name(),
            state: CommandState::WAITING,
            stage: Some(if restored { Stage::Offline } else { Stage::Queued }),
            chunk_stages: BTreeMap::new(),
            queue,
            blocked_by: vec![],
            attempt: 0,
            next_attempt_at: None,
            error: None,
            restored,
            payload: command.payload(),
            progress: None,
            batch_ids: vec![],
            waiting_at: now,
            running_at: None,
            terminated_at: None,
            updated_at: now,
        }
    }

    /// Moves the command to a new state, at that state's first stage.
    pub fn set_state(&mut self, state: CommandState) {
        self.state = state;
        self.blocked_by.clear();
        self.next_attempt_at = None;
        match state {
            CommandState::WAITING => self.stage = Some(Stage::Queued),
            CommandState::RUNNING => {
                self.stage = Some(Stage::Executing);
                self.running_at.get_or_insert(now());
            }
            CommandState::COMPLETED | CommandState::ABORTED | CommandState::FAILED => {
                self.stage = (state == CommandState::ABORTED).then_some(Stage::Duplicate);
                self.chunk_stages.clear();
                self.terminated_at = Some(now());
                if state == CommandState::COMPLETED {
                    self.error = None;
                }
            }
        }
    }

    pub fn set_stage(&mut self, stage: Stage) {
        self.blocked_by.clear();
        self.stage = Some(stage);
    }

    /// Moves one of the command's chunks from one stage to another. `None` is outside any stage.
    pub fn move_chunk(&mut self, from: Option<Stage>, to: Option<Stage>) {
        if let Some(from) = from
            && let Some(count) = self.chunk_stages.get_mut(&from) {
            *count -= 1;
            if *count == 0 {
                self.chunk_stages.remove(&from);
            }
        }
        if let Some(to) = to {
            *self.chunk_stages.entry(to).or_default() += 1;
        }
    }

    pub fn set_blocked_by(&mut self, blocked_by: Vec<u128>) {
        self.blocked_by = blocked_by;
    }

    /// Starts trying the command for the `attempt`th time.
    pub fn start_attempt(&mut self, attempt: u32) {
        self.attempt = attempt;
        self.stage = Some(Stage::Executing);
        self.next_attempt_at = None;
    }

    /// Waits to try again, after `error`.
    pub fn set_retrying(&mut self, error: &CommandError, next_attempt_at: u64) {
        self.error = Some(CommandErrorDetails::new(error));
        self.stage = Some(Stage::Retrying);
        self.next_attempt_at = Some(next_attempt_at);
    }

    pub fn set_error(&mut self, error: &CommandError) {
        self.error = Some(CommandErrorDetails::new(error));
    }

    pub fn set_progress(&mut self, stored: u64, total: u64) {
        self.progress = Some(CommandProgress { stored, total });
    }

    /// Adds a batch that chunks of the command were paid for in, unless it is listed already.
    pub fn add_batch(&mut self, batch_id: &str) {
        if !self.batch_ids.iter().any(|id| id == batch_id) {
            self.batch_ids.push(batch_id.to_string());
        }
    }

    pub(crate) fn touch(&mut self) {
        self.updated_at = now();
    }

    /// Whether the command has finished, and will not change again.
    pub fn is_finished(&self) -> bool {
        matches!(self.state, CommandState::COMPLETED | CommandState::ABORTED | CommandState::FAILED)
    }

    pub fn id(&self) -> u128 {
        self.id
    }

    pub fn name(&self) -> &String {
        &self.name
    }

    pub fn state(&self) -> &CommandState {
        &self.state
    }

    /// The command's stage. While it is executing, its chunks' stage, if it has chunks in any: the
    /// furthest one along.
    pub fn stage(&self) -> Option<Stage> {
        match self.stage {
            Some(Stage::Executing) => self.chunk_stages.keys().next_back().copied().or(self.stage),
            stage => stage,
        }
    }

    pub fn queue(&self) -> &CommandQueuePosition {
        &self.queue
    }

    pub fn blocked_by(&self) -> &[u128] {
        &self.blocked_by
    }

    pub fn attempt(&self) -> u32 {
        self.attempt
    }

    pub fn max_attempts(&self) -> u32 {
        MAX_ATTEMPTS
    }

    pub fn next_attempt_at(&self) -> Option<u64> {
        self.next_attempt_at
    }

    pub fn error(&self) -> Option<&CommandErrorDetails> {
        self.error.as_ref()
    }

    pub fn restored(&self) -> bool {
        self.restored
    }

    pub fn payload(&self) -> &CommandPayload {
        &self.payload
    }

    pub fn progress(&self) -> Option<CommandProgress> {
        self.progress
    }

    pub fn batch_ids(&self) -> &[String] {
        &self.batch_ids
    }

    pub fn waiting_at(&self) -> u64 {
        self.waiting_at
    }

    pub fn running_at(&self) -> Option<u64> {
        self.running_at
    }

    pub fn terminated_at(&self) -> Option<u64> {
        self.terminated_at
    }

    pub fn updated_at(&self) -> u64 {
        self.updated_at
    }
}

impl Display for CommandDetails {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "id: [{}], name: [{}], state: [{}], stage: [{}], attempt: [{}], error: [{}]",
               self.id, self.name, self.state, self.stage().map(|stage| stage.to_string()).unwrap_or_default(), self.attempt,
               self.error.as_ref().map(|error| error.message.as_str()).unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_stage_names() {
        assert_eq!(Stage::CheckingPayment.to_string(), "CHECKING_PAYMENT");
        assert_eq!(serde_json::to_value(QueueType::Unordered).unwrap(), "UNORDERED");
        assert_eq!(serde_json::to_value(CommandState::WAITING).unwrap(), "WAITING");
    }

    #[test]
    fn test_chunk_stages_are_ordered_as_chunks_go_through_them() {
        assert!(Stage::Batching < Stage::Quoting && Stage::Quoting < Stage::Paying
            && Stage::Paying < Stage::CheckingPayment && Stage::CheckingPayment < Stage::Storing);
    }
}
