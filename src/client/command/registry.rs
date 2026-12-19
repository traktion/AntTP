use std::collections::VecDeque;
use std::sync::Mutex;
use indexmap::IndexMap;
use log::debug;
use crate::client::command::Command;
use crate::client::command::command_details::{CommandDetails, CommandQueuePosition, CommandState};
use crate::client::command::error::CommandError;
use crate::client::command::query::{CommandQuery, SortOrder};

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

    /// A page of the commands that match the query, and how many match it in all.
    pub fn query(&self, query: &CommandQuery) -> (Vec<CommandDetails>, usize) {
        let history = self.history.lock().unwrap();
        let mut matching: Vec<_> = history.commands.values().filter(|details| query.matches(details)).collect();
        if query.updated_since.is_some() {
            // stable, so commands that changed at the same time stay in the order they were accepted
            matching.sort_by_key(|details| details.updated_at());
        }
        if query.effective_order() == SortOrder::Desc {
            matching.reverse();
        }
        // only the page is copied, as the history can be long
        let page = matching.iter().skip(query.offset).take(query.effective_limit()).map(|details| (*details).clone()).collect();
        (page, matching.len())
    }

    /// Every command that has not finished, oldest first.
    pub fn unfinished(&self) -> Vec<CommandDetails> {
        self.history.lock().unwrap().commands.values().filter(|details| !details.is_finished()).cloned().collect()
    }

    /// Every listed command, oldest first.
    #[cfg(test)]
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
    use crate::client::command::command_details::{CommandPayload, ErrorKind, QueueType, Stage};
    use crate::client::command::command_details::CommandState::{COMPLETED, FAILED, RUNNING, WAITING};

    struct TestCommand(u128);

    #[async_trait]
    impl Command for TestCommand {
        async fn execute(&self, _: &CommandContext) -> Result<(), CommandError> { Ok(()) }
        fn action_hash(&self) -> Vec<u8> { vec![] }
        fn id(&self) -> u128 { self.0 }
        fn payload(&self) -> CommandPayload {
            CommandPayload { address: Some(format!("ab{:02}", self.0)), ..Default::default() }
        }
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

    fn query(registry: &CommandRegistry, query: CommandQuery) -> (Vec<u128>, usize) {
        let (commands, total) = registry.query(&query);
        (commands.iter().map(CommandDetails::id).collect(), total)
    }

    #[test]
    fn test_query_pages_through_the_newest_commands_first() {
        let registry = CommandRegistry::new(2000);
        for id in 1..=1500 {
            registry.add(id);
        }
        let (page, total) = query(&registry, CommandQuery::default());
        assert_eq!((page.len(), page[0], page[99], total), (100, 1500, 1401, 1500));
        let (page, total) = query(&registry, CommandQuery { limit: Some(2), offset: 3, ..Default::default() });
        assert_eq!((page, total), (vec![1497, 1496], 1500));
        let (page, _) = query(&registry, CommandQuery { limit: Some(2), order: Some(SortOrder::Asc), ..Default::default() });
        assert_eq!(page, vec![1, 2]);
        // over the maximum, past the end, and only the total
        assert_eq!(query(&registry, CommandQuery { limit: Some(5000), ..Default::default() }).0.len(), 1000);
        assert_eq!(query(&registry, CommandQuery { offset: 1500, ..Default::default() }), (vec![], 1500));
        assert_eq!(query(&registry, CommandQuery { limit: Some(0), ..Default::default() }), (vec![], 1500));
    }

    #[test]
    fn test_query_filters() {
        let registry = CommandRegistry::new(10);
        for id in 1..=3 {
            registry.add(id);
        }
        registry.register(&TestCommand(4), CommandQueuePosition { queue_type: QueueType::Keyed, lane: 1 }, true);
        registry.set_state(1, COMPLETED);
        registry.update(1, |details| details.add_batch("b1"));
        registry.set_state(2, FAILED);
        registry.set_state(3, RUNNING);

        let matching = |filter: CommandQuery| query(&registry, filter).0;
        assert_eq!(matching(CommandQuery { state: vec![FAILED, COMPLETED], ..Default::default() }), vec![2, 1]);
        // finished commands have no stage
        assert_eq!(matching(CommandQuery { stage: vec![Stage::Offline, Stage::Executing], ..Default::default() }), vec![4, 3]);
        assert_eq!(matching(CommandQuery { queue: vec![QueueType::Keyed], ..Default::default() }), vec![4]);
        assert_eq!(matching(CommandQuery { batch_id: Some("b1".to_string()), ..Default::default() }), vec![1]);
        let name = registry.get(1).unwrap().name().clone();
        assert_eq!(matching(CommandQuery { name: vec!["Other".to_string(), name], ..Default::default() }), vec![4, 3, 2, 1]);
        assert!(matching(CommandQuery { name: vec!["Other".to_string()], ..Default::default() }).is_empty());
        // in hex, so the case does not matter
        assert_eq!(matching(CommandQuery { address: Some("AB02".to_string()), ..Default::default() }), vec![2]);
        // every filter must match
        assert!(matching(CommandQuery { address: Some("ab02".to_string()), state: vec![RUNNING], ..Default::default() }).is_empty());
    }

    #[test]
    fn test_query_by_time_includes_both_ends() {
        let registry = CommandRegistry::new(10);
        for id in 1..=3 {
            registry.add(id);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let time = Some(registry.get(2).unwrap().waiting_at());
        assert_eq!(query(&registry, CommandQuery { from: time, ..Default::default() }).0, vec![3, 2]);
        assert_eq!(query(&registry, CommandQuery { to: time, ..Default::default() }).0, vec![2, 1]);
        assert_eq!(query(&registry, CommandQuery { from: time, to: time, ..Default::default() }).0, vec![2]);
    }

    #[test]
    fn test_query_updated_since_lists_the_oldest_change_first() {
        let registry = CommandRegistry::new(10);
        for id in 1..=3 {
            registry.add(id);
        }
        for id in [3, 1] {
            std::thread::sleep(std::time::Duration::from_millis(5));
            registry.set_state(id, RUNNING);
        }
        let since = Some(registry.get(3).unwrap().updated_at());
        assert_eq!(query(&registry, CommandQuery { updated_since: since, ..Default::default() }), (vec![3, 1], 2));
        // a client that gets a full page carries on from the last change it saw
        assert_eq!(query(&registry, CommandQuery { updated_since: since, limit: Some(1), ..Default::default() }), (vec![3], 2));
        let newest_first = CommandQuery { updated_since: since, order: Some(SortOrder::Desc), ..Default::default() };
        assert_eq!(query(&registry, newest_first).0, vec![1, 3]);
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
