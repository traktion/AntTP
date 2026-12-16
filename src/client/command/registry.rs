use std::collections::VecDeque;
use std::sync::Mutex;
use indexmap::IndexMap;
use log::debug;
use crate::client::command::Command;
use crate::client::command::command_details::{CommandDetails, CommandState};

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

    /// Lists a command that has been accepted, as waiting.
    pub fn register(&self, command: &dyn Command) {
        let details = CommandDetails::new(command);
        debug!("command accepted: [{:?}]", details);
        let mut history = self.history.lock().unwrap();
        history.commands.insert(details.id(), details);
        self.trim(&mut history);
    }

    /// Moves a command to a new state, with the error if it failed. Does nothing if the command
    /// is not listed.
    pub fn set_state(&self, command_id: u128, state: CommandState, error: Option<String>) {
        let mut history = self.history.lock().unwrap();
        let Some(details) = history.commands.get_mut(&command_id) else { return };
        details.set_state(state);
        if let Some(error) = error {
            details.set_error(error);
        }
        debug!("command status: [{:?}]", details);
        if details.is_finished() {
            history.finished.push_back(command_id);
            self.trim(&mut history);
        }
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
    use crate::client::command::error::CommandError;
    use crate::client::command::command_details::CommandState::{COMPLETED, FAILED, RUNNING, WAITING};

    struct TestCommand(u128);

    #[async_trait]
    impl Command for TestCommand {
        async fn execute(&self) -> Result<(), CommandError> { Ok(()) }
        fn action_hash(&self) -> Vec<u8> { vec![] }
        fn id(&self) -> u128 { self.0 }
    }

    fn ids(registry: &CommandRegistry) -> Vec<u128> {
        registry.list().iter().map(CommandDetails::id).collect()
    }

    #[test]
    fn test_accepted_commands_are_listed_as_waiting() {
        let registry = CommandRegistry::new(10);
        registry.register(&TestCommand(1));
        registry.register(&TestCommand(2));
        assert_eq!(ids(&registry), vec![1, 2]);
        assert_eq!(registry.get(2).unwrap().state(), &WAITING);
        assert!(registry.get(3).is_none());
    }

    #[test]
    fn test_state_and_error_are_recorded() {
        let registry = CommandRegistry::new(10);
        registry.register(&TestCommand(1));
        registry.set_state(1, RUNNING, None);
        registry.set_state(1, FAILED, Some("no funds".to_string()));
        let details = registry.get(1).unwrap();
        assert_eq!(details.state(), &FAILED);
        assert_eq!(details.properties().get("error").unwrap(), "no funds");
        assert!(details.running_at().is_some() && details.terminated_at().is_some());
        // unknown commands are ignored
        registry.set_state(2, RUNNING, None);
        assert!(registry.get(2).is_none());
    }

    #[test]
    fn test_full_history_drops_the_command_that_finished_longest_ago() {
        let registry = CommandRegistry::new(3);
        for id in 1..=3 {
            registry.register(&TestCommand(id));
        }
        registry.set_state(3, COMPLETED, None);
        registry.set_state(2, FAILED, None);
        registry.register(&TestCommand(4));
        assert_eq!(ids(&registry), vec![1, 2, 4]);
        registry.register(&TestCommand(5));
        assert_eq!(ids(&registry), vec![1, 4, 5]);
    }

    #[test]
    fn test_unfinished_commands_are_never_dropped() {
        let registry = CommandRegistry::new(2);
        for id in 1..=4 {
            registry.register(&TestCommand(id));
        }
        registry.set_state(2, RUNNING, None);
        assert_eq!(ids(&registry), vec![1, 2, 3, 4]);

        // once some finish, the history shrinks back to its capacity
        for id in [1, 2, 3] {
            registry.set_state(id, COMPLETED, None);
        }
        assert_eq!(ids(&registry), vec![3, 4]);
    }

    #[test]
    fn test_command_accepted_again_is_not_dropped_by_its_earlier_finish() {
        let registry = CommandRegistry::new(1);
        registry.register(&TestCommand(1));
        registry.set_state(1, COMPLETED, None);
        // e.g. resumed with the same ID; it is waiting again
        registry.register(&TestCommand(1));
        registry.register(&TestCommand(2));
        assert_eq!(ids(&registry), vec![1, 2]);
    }
}
