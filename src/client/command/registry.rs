use std::collections::VecDeque;
use std::sync::Mutex;
use indexmap::IndexMap;
use log::debug;
use crate::client::command::Command;
use crate::client::command::command_details::{CommandDetails, CommandQueuePosition, CommandState};
use crate::client::command::error::CommandError;

/// The commands AntTP has accepted, in the order they were accepted, with what has happened to each.
///
/// A command is listed as soon as it is accepted, so an ID returned to a client always leads to its
/// command. When the history is full, the command that finished longest ago is removed. Unfinished
/// commands are never removed, so the history can grow past its capacity while they wait, but no
/// further than the queues can hold.
#[derive(Debug)]
pub struct CommandRegistry {
    history: Mutex<History>,
    capacity: usize,
}

#[derive(Debug, Default)]
struct History {
    commands: IndexMap<u128, CommandDetails>,
    /// IDs of finished commands, in the order they finished. An ID may no longer be listed, if
    /// its command was accepted again since.
    finished: VecDeque<u128>,
}

impl CommandRegistry {
    pub fn new(capacity: usize) -> Self {
        Self { history: Mutex::new(History::default()), capacity: capacity.max(1) }
    }

    /// Lists a command that has been accepted, on `queue`. A restored command was resumed from disk.
    pub fn register(&self, command: &dyn Command, queue: CommandQueuePosition, restored: bool) {
        let details = CommandDetails::new(command, queue, restored);
        debug!("command accepted: [{}]", details);
        let mut history = self.history.lock().unwrap();
        history.commands.insert(details.id(), details);
        self.trim(&mut history);
    }

    /// Changes a command that is still listed, and records when it changed. Does nothing if the
    /// command is not listed.
    pub fn update(&self, command_id: u128, change: impl FnOnce(&mut CommandDetails)) {
        let mut history = self.history.lock().unwrap();
        let Some(details) = history.commands.get_mut(&command_id) else { return };
        let was_finished = details.is_finished();
        change(details);
        details.touch();
        if details.is_finished() && !was_finished {
            debug!("command finished: [{}]", details);
            history.finished.push_back(command_id);
            self.trim(&mut history);
        }
    }

    /// Moves a command to a new state.
    pub fn set_state(&self, command_id: u128, state: CommandState) {
        self.update(command_id, |details| details.set_state(state));
    }

    /// Marks a command as failed, with the error.
    pub fn fail(&self, command_id: u128, error: &CommandError) {
        self.update(command_id, |details| {
            details.set_error(error);
            details.set_state(CommandState::FAILED);
        });
    }

    pub fn get(&self, command_id: u128) -> Option<CommandDetails> {
        self.history.lock().unwrap().commands.get(&command_id).cloned()
    }

    /// Every listed command, oldest first.
    pub fn list(&self) -> Vec<CommandDetails> {
        self.history.lock().unwrap().commands.values().cloned().collect()
    }

    #[cfg(test)]
    pub fn count(&self) -> usize {
        self.history.lock().unwrap().commands.len()
    }

    /// Removes the commands that finished longest ago, until the history fits or only unfinished
    /// commands are left.
    fn trim(&self, history: &mut History) {
        while history.commands.len() > self.capacity {
            let Some(command_id) = history.finished.pop_front() else { return };
            // only if it is still finished: it may have been accepted again since
            if history.commands.get(&command_id).is_some_and(CommandDetails::is_finished) {
                // keeps the order of the others; O(n), but only once the history is full
                history.commands.shift_remove(&command_id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use crate::client::command::CommandContext;
    use crate::client::command::command_details::{ErrorKind, QueueType, Stage};
    use crate::client::command::command_details::CommandState::{COMPLETED, FAILED, RUNNING, WAITING};

    struct TestCommand(u128);

    #[async_trait]
    impl Command for TestCommand {
        async fn execute(&self, _: &CommandContext) -> Result<(), CommandError> { Ok(()) }
        fn action_hash(&self) -> Vec<u8> { vec![] }
        fn id(&self) -> u128 { self.0 }
    }

    const QUEUE: CommandQueuePosition = CommandQueuePosition { queue_type: QueueType::Bulk, lane: 0 };

    trait Register {
        fn add(&self, id: u128);
    }

    impl Register for CommandRegistry {
        fn add(&self, id: u128) {
            self.register(&TestCommand(id), QUEUE, false);
        }
    }

    fn ids(registry: &CommandRegistry) -> Vec<u128> {
        registry.list().iter().map(CommandDetails::id).collect()
    }

    #[test]
    fn test_accepted_commands_are_listed_as_waiting() {
        let registry = CommandRegistry::new(10);
        registry.add(1);
        registry.add(2);
        assert_eq!(ids(&registry), vec![1, 2]);
        let details = registry.get(2).unwrap();
        assert_eq!((details.state(), details.stage()), (&WAITING, Some(Stage::Queued)));
        assert_eq!(details.queue(), &QUEUE);
        assert!(!details.restored());
        registry.register(&TestCommand(3), QUEUE, true);
        assert_eq!(registry.get(3).unwrap().stage(), Some(Stage::Offline));
        assert!(registry.get(3).unwrap().restored());
        assert!(registry.get(4).is_none());
    }

    #[test]
    fn test_state_and_error_are_recorded() {
        let registry = CommandRegistry::new(10);
        registry.add(1);
        registry.set_state(1, RUNNING);
        registry.fail(1, &CommandError::Unresolved("no funds".to_string()));
        let details = registry.get(1).unwrap();
        assert_eq!(details.state(), &FAILED);
        let error = details.error().unwrap();
        assert_eq!((error.kind, error.message.as_str()), (ErrorKind::Unresolved, "no funds"));
        assert_eq!(details.stage(), None);
        assert!(details.running_at().is_some() && details.terminated_at().is_some());
        // unknown commands are ignored
        registry.set_state(2, RUNNING);
        assert!(registry.get(2).is_none());
    }

    #[test]
    fn test_full_history_drops_the_command_that_finished_longest_ago() {
        let registry = CommandRegistry::new(3);
        for id in 1..=3 {
            registry.add(id);
        }
        registry.set_state(3, COMPLETED);
        registry.set_state(2, FAILED);
        registry.add(4);
        assert_eq!(ids(&registry), vec![1, 2, 4]);
        registry.add(5);
        assert_eq!(ids(&registry), vec![1, 4, 5]);
    }

    #[test]
    fn test_unfinished_commands_are_never_dropped() {
        let registry = CommandRegistry::new(2);
        for id in 1..=4 {
            registry.add(id);
        }
        registry.set_state(2, RUNNING);
        assert_eq!(ids(&registry), vec![1, 2, 3, 4]);

        // once some finish, the history shrinks back to its capacity
        for id in [1, 2, 3] {
            registry.set_state(id, COMPLETED);
        }
        assert_eq!(ids(&registry), vec![3, 4]);
    }

    #[test]
    fn test_command_accepted_again_is_not_dropped_by_its_earlier_finish() {
        let registry = CommandRegistry::new(1);
        registry.add(1);
        registry.set_state(1, COMPLETED);
        // e.g. resumed with the same ID; it is waiting again
        registry.add(1);
        registry.add(2);
        assert_eq!(ids(&registry), vec![1, 2]);
    }
}
