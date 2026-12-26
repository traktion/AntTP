use std::sync::Arc;
use std::time::Duration;
use tokio::time::sleep;
use crate::client::command::command_details::Stage;
use crate::client::command::executor::PendingKeys;
use crate::client::command::registry::CommandRegistry;

/// How often to check whether an earlier command is paying. This must be well within the time that a
/// payment waits for others to join.
const PAYING_INTERVAL: Duration = Duration::from_millis(100);

/// What a running command reports to the registry, so clients can see what it is doing.
///
/// It is passed to the command rather than held in a task-local, as some of the work is done on
/// other tasks (e.g. chunks are paid for and stored on their batch's task).
#[derive(Clone, Debug)]
pub struct CommandContext {
    registry: Arc<CommandRegistry>,
    id: u128,
    /// The commands sent before this one, if it was run by the executor.
    earlier: Option<(Arc<PendingKeys>, u64)>,
}

impl CommandContext {
    pub fn new(registry: Arc<CommandRegistry>, id: u128) -> Self {
        Self { registry, id, earlier: None }
    }

    /// `sequence` is the command's place in the order that commands were sent.
    pub(crate) fn with_earlier(self, pending_keys: Arc<PendingKeys>, sequence: u64) -> Self {
        Self { earlier: Some((pending_keys, sequence)), ..self }
    }

    /// Waits until a command with `key` that was sent before this one is paying for its write, or has
    /// paid. Returns whether one is: if not, none is left.
    pub async fn wait_until_paying(&self, key: &[u8]) -> bool {
        let Some((pending_keys, sequence)) = &self.earlier else { return false };
        loop {
            let earlier = pending_keys.earlier(key, *sequence);
            if earlier.is_empty() {
                return false;
            }
            let is_paying = |id: &u128| self.registry.get(*id).is_some_and(|details| matches!(details.stage(), Some(Stage::Paying | Stage::Storing)));
            if earlier.iter().any(is_paying) {
                return true;
            }
            sleep(PAYING_INTERVAL).await;
        }
    }

    /// Waits until every command with `key` that was sent before this one has finished, showing this
    /// one as blocked by them meanwhile.
    pub async fn wait_for_earlier(&self, key: &[u8]) {
        if let Some((pending_keys, sequence)) = &self.earlier {
            pending_keys.wait_for_earlier(key, *sequence, &self.registry, self.id).await;
        }
    }

    /// A context whose reports go nowhere, for running a command outside the executor.
    pub fn detached() -> Self {
        Self::new(Arc::new(CommandRegistry::new(1)), 0)
    }

    pub fn id(&self) -> u128 {
        self.id
    }

    pub(crate) fn registry(&self) -> &CommandRegistry {
        &self.registry
    }

    /// Sets the command's stage. While it has chunks in a stage, theirs is shown instead.
    pub fn stage(&self, stage: Stage) {
        self.registry.update(self.id, |details| details.set_stage(stage));
    }

    /// Sets how many of the command's chunks are stored.
    pub fn progress(&self, stored: usize, total: usize) {
        self.registry.update(self.id, |details| details.set_progress(stored as u64, total as u64));
    }

    /// Records that chunks of the command were paid for in the batch `batch_id`.
    pub fn batch(&self, batch_id: &str) {
        self.registry.update(self.id, |details| details.add_batch(batch_id));
    }

    /// Follows one of the command's chunks through its stages, starting at `stage`.
    pub fn track_chunk(&self, stage: Stage) -> ChunkTracker {
        self.move_chunk(None, Some(stage));
        ChunkTracker { ctx: self.clone(), stage }
    }

    fn move_chunk(&self, from: Option<Stage>, to: Option<Stage>) {
        self.registry.update(self.id, |details| details.move_chunk(from, to));
    }
}

/// One of a command's chunks, at a stage until it is dropped, e.g. once its outcome is known.
#[derive(Debug)]
pub struct ChunkTracker {
    ctx: CommandContext,
    stage: Stage,
}

impl ChunkTracker {
    pub fn set(&mut self, stage: Stage) {
        if stage != self.stage {
            self.ctx.move_chunk(Some(self.stage), Some(stage));
            self.stage = stage;
        }
    }

    pub fn ctx(&self) -> &CommandContext {
        &self.ctx
    }
}

impl Drop for ChunkTracker {
    fn drop(&mut self) {
        self.ctx.move_chunk(Some(self.stage), None);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use async_trait::async_trait;
    use crate::client::command::Command;
    use crate::client::command::command_details::{CommandQueuePosition, CommandState, QueueType};
    use crate::client::command::error::CommandError;

    struct TestCommand;

    #[async_trait]
    impl Command for TestCommand {
        async fn execute(&self, _: &CommandContext) -> Result<(), CommandError> { Ok(()) }
        fn action_hash(&self) -> Vec<u8> { vec![] }
        fn id(&self) -> u128 { 1 }
    }

    /// A running command with ID 1, and its context.
    pub(crate) fn running() -> (Arc<CommandRegistry>, CommandContext) {
        let registry = Arc::new(CommandRegistry::new(10));
        registry.register(&TestCommand, CommandQueuePosition { queue_type: QueueType::Bulk, lane: 0 }, false);
        registry.set_state(1, CommandState::RUNNING);
        (registry.clone(), CommandContext::new(registry, 1))
    }

    fn stage(registry: &CommandRegistry) -> Option<Stage> {
        registry.get(1).unwrap().stage()
    }

    #[test]
    fn test_command_shows_its_furthest_chunk_stage() {
        let (registry, ctx) = running();
        assert_eq!(stage(&registry), Some(Stage::Executing));
        let mut first = ctx.track_chunk(Stage::Batching);
        let mut second = ctx.track_chunk(Stage::Batching);
        assert_eq!(stage(&registry), Some(Stage::Batching));
        first.set(Stage::Quoting);
        first.set(Stage::Paying);
        assert_eq!(stage(&registry), Some(Stage::Paying));
        second.set(Stage::Storing);
        assert_eq!(stage(&registry), Some(Stage::Storing));

        // once a chunk's outcome is known, it is in no stage
        drop(second);
        assert_eq!(stage(&registry), Some(Stage::Paying));
        drop(first);
        assert_eq!(stage(&registry), Some(Stage::Executing));
    }

    #[test]
    fn test_command_stage_other_than_executing_is_not_hidden_by_chunks() {
        let (registry, ctx) = running();
        let _chunk = ctx.track_chunk(Stage::Storing);
        ctx.stage(Stage::Retrying);
        assert_eq!(stage(&registry), Some(Stage::Retrying));
    }

    #[test]
    fn test_progress_and_batches_are_recorded() {
        let (registry, ctx) = running();
        let updated_at = registry.get(1).unwrap().updated_at();
        ctx.progress(3, 10);
        ctx.batch("a");
        ctx.batch("b");
        ctx.batch("a");
        let details = registry.get(1).unwrap();
        assert_eq!((details.progress().unwrap().stored, details.progress().unwrap().total), (3, 10));
        assert_eq!(details.batch_ids(), ["a", "b"]);
        assert!(details.updated_at() >= updated_at);
    }
}
