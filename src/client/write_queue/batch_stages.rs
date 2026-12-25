use std::collections::HashMap;
use std::sync::Mutex;
use ant_core::data::XorName;
use crate::client::command::ChunkTracker;
use crate::client::command::command_details::Stage;

/// The chunks of a batch that are waiting for their outcome, so that each of their commands is
/// shown what stage the batch is at. A chunk sent by more than one command has a tracker for each.
#[derive(Debug, Default)]
pub struct BatchStages {
    chunks: Mutex<HashMap<XorName, Vec<ChunkTracker>>>,
}

impl BatchStages {
    pub fn add(&self, address: XorName, tracker: ChunkTracker) {
        self.chunks.lock().unwrap().entry(address).or_default().push(tracker);
    }

    /// Moves every chunk still in the batch to `stage`.
    pub fn set(&self, stage: Stage) {
        self.chunks.lock().unwrap().values_mut().flatten().for_each(|tracker| tracker.set(stage));
    }

    /// Records the payment that each chunk in `paid` was paid for in, for those still waiting for
    /// their outcome.
    pub fn paid(&self, paid: &HashMap<XorName, String>) {
        for (address, trackers) in self.chunks.lock().unwrap().iter() {
            if let Some(payment_id) = paid.get(address) {
                trackers.iter().for_each(|tracker| tracker.ctx().batch(payment_id));
            }
        }
    }

    /// Takes chunks out of the batch, once their outcome is known.
    pub fn remove<'a>(&self, addresses: impl IntoIterator<Item = &'a XorName>) {
        let removed: Vec<_> = {
            let mut chunks = self.chunks.lock().unwrap();
            addresses.into_iter().filter_map(|address| chunks.remove(address)).collect()
        };
        // dropped outside the lock, as each updates the registry
        drop(removed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use async_trait::async_trait;
    use crate::client::command::{Command, CommandContext};
    use crate::client::command::command_details::{CommandQueuePosition, CommandState, QueueType};
    use crate::client::command::error::CommandError;
    use crate::client::command::registry::CommandRegistry;

    struct TestCommand(u128);

    #[async_trait]
    impl Command for TestCommand {
        async fn execute(&self, _: &CommandContext) -> Result<(), CommandError> { Ok(()) }
        fn action_hash(&self) -> Vec<u8> { vec![] }
        fn id(&self) -> u128 { self.0 }
    }

    #[test]
    fn test_every_command_with_a_chunk_in_the_batch_is_updated() {
        let registry = Arc::new(CommandRegistry::new(10));
        for id in [1, 2] {
            registry.register(&TestCommand(id), CommandQueuePosition { queue_type: QueueType::Unordered, lane: 0 }, false);
            registry.set_state(id, CommandState::RUNNING);
        }
        let (first, second) = (CommandContext::new(registry.clone(), 1), CommandContext::new(registry.clone(), 2));
        let stages = BatchStages::default();
        // both send chunk A; the first also sends B
        stages.add([1; 32], first.track_chunk(Stage::Batching));
        stages.add([1; 32], second.track_chunk(Stage::Batching));
        stages.add([2; 32], first.track_chunk(Stage::Batching));
        stages.set(Stage::Paying);
        for id in [1, 2] {
            let details = registry.get(id).unwrap();
            assert_eq!((details.stage(), details.batch_ids().len()), (Some(Stage::Paying), 0));
        }

        // only the first command has a chunk that was paid for, until chunk A is too
        stages.paid(&HashMap::from([([2; 32], "batch".to_string())]));
        assert_eq!(registry.get(1).unwrap().batch_ids(), ["batch"]);
        assert!(registry.get(2).unwrap().batch_ids().is_empty());
        stages.paid(&HashMap::from([1, 2].map(|byte| ([byte; 32], "batch".to_string()))));
        for id in [1, 2] {
            assert_eq!(registry.get(id).unwrap().batch_ids(), ["batch"]);
        }

        stages.remove(&[[1; 32]]);
        assert_eq!(registry.get(1).unwrap().stage(), Some(Stage::Paying));
        assert_eq!(registry.get(2).unwrap().stage(), Some(Stage::Executing));
        drop(stages);
        assert_eq!(registry.get(1).unwrap().stage(), Some(Stage::Executing));
    }
}
