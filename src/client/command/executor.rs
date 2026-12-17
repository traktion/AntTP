use std::collections::{BTreeSet, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;
use std::time::Duration;
use log::{error, warn};
use tokio::sync::mpsc::{channel, Receiver};
use tokio::sync::{Notify, Semaphore};
use tokio::time::sleep;
use crate::client::command::{Command, CommandLane};
use crate::client::command::command_details::CommandState;
use crate::client::command::command_details::CommandState::{ABORTED, COMPLETED, FAILED, RUNNING};
use crate::client::command::error::CommandError;
use crate::client::command::queue::CommandQueue;
use crate::client::command::registry::CommandRegistry;

/// Runs commands on a number of lanes. Each lane runs its commands one at a time, in the
/// order they were sent; commands with the same key always share a lane, so their order is
/// kept. With more than one lane, lane 0 is kept for bulk commands (e.g. whole uploads), so
/// they do not hold up smaller writes, and unordered commands (e.g. chunks) run concurrently
/// on a lane of their own, up to the buffer size at once. With one lane, every command runs
/// on it, one at a time.
pub struct Executor {}

struct QueuedCommand {
    sequence: u64,
    command: Box<dyn Command>,
    /// Held until the command has finished.
    pending: Option<PendingKey>,
}

/// Tracks the commands sent but not yet finished for each key, so a command can wait for
/// those it depends on.
#[derive(Default)]
struct PendingKeys {
    pending: std::sync::Mutex<HashMap<Vec<u8>, BTreeSet<u64>>>,
    finished: Notify,
}

/// Marks a command's key as pending until dropped. Commands that depend on it wait with no time
/// limit, so it must also be released if the command panics or its lane stops.
struct PendingKey {
    keys: Arc<PendingKeys>,
    key: Vec<u8>,
    sequence: u64,
}

impl Drop for PendingKey {
    fn drop(&mut self) {
        let mut pending = self.keys.pending.lock().unwrap();
        if let Some(sequences) = pending.get_mut(&self.key) {
            sequences.remove(&self.sequence);
            if sequences.is_empty() {
                pending.remove(&self.key);
            }
        }
        drop(pending);
        self.keys.finished.notify_waiters();
    }
}

/// Marks a command as failed if it is dropped before it is finished, e.g. because its lane's task
/// panicked, so it is not listed as unfinished for good.
struct Unfinished {
    registry: Arc<CommandRegistry>,
    command_id: Option<u128>,
    lane_name: &'static str,
}

impl Unfinished {
    fn new(registry: &Arc<CommandRegistry>, command_id: u128, lane_name: &'static str) -> Self {
        Self { registry: registry.clone(), command_id: Some(command_id), lane_name }
    }

    /// Records the command's final state; it is no longer failed on drop.
    fn finish(mut self, state: CommandState, error: Option<String>) {
        if let Some(command_id) = self.command_id.take() {
            self.registry.set_state(command_id, state, error);
        }
    }
}

impl Drop for Unfinished {
    fn drop(&mut self) {
        if let Some(command_id) = self.command_id.take() {
            error!("{} stopped before command [{}] finished", self.lane_name, command_id);
            self.registry.set_state(command_id, FAILED, Some(format!("{} stopped before the command finished", self.lane_name)));
        }
    }
}

/// A lane's receiver. When the lane's task ends for any reason, e.g. a panic, the lane takes no
/// more commands and those still waiting in it are marked as failed, as they will never run.
struct LaneReceiver {
    receiver: Receiver<QueuedCommand>,
    registry: Arc<CommandRegistry>,
    lane_name: &'static str,
}

impl LaneReceiver {
    async fn recv(&mut self) -> Option<QueuedCommand> {
        self.receiver.recv().await
    }
}

impl Drop for LaneReceiver {
    fn drop(&mut self) {
        // the dispatcher marks commands it can no longer send as failed
        self.receiver.close();
        while let Ok(QueuedCommand { command, .. }) = self.receiver.try_recv() {
            error!("{} has stopped: dropping command [{}]", self.lane_name, command.id());
            self.registry.set_state(command.id(), FAILED, Some(format!("{} has stopped", self.lane_name)));
        }
    }
}

impl PendingKeys {
    /// Marks the key of a keyed lane as pending. Other lanes have no key to wait for.
    fn add(self: &Arc<Self>, lane: &CommandLane, sequence: u64) -> Option<PendingKey> {
        let CommandLane::Keyed(key) = lane else { return None };
        self.pending.lock().unwrap().entry(key.clone()).or_default().insert(sequence);
        Some(PendingKey { keys: self.clone(), key: key.clone(), sequence })
    }

    fn has_earlier(&self, keys: &[Vec<u8>], sequence: u64) -> bool {
        let pending = self.pending.lock().unwrap();
        keys.iter().any(|key| pending.get(key)
            .and_then(|sequences| sequences.first())
            .is_some_and(|first| *first < sequence))
    }

    /// Waits until no command with one of `keys` that was sent before `sequence` is pending.
    /// Only earlier commands are waited for, and every command finishes in the end (following up
    /// an unclear payment has its own time limit), so this cannot deadlock.
    async fn wait_for_earlier(&self, keys: &[Vec<u8>], sequence: u64) {
        loop {
            let finished = self.finished.notified();
            tokio::pin!(finished);
            finished.as_mut().enable();
            if !self.has_earlier(keys, sequence) {
                return;
            }
            finished.await;
        }
    }
}

impl Executor {
    pub fn start(buffer_size: usize, threads: usize, registry: Arc<CommandRegistry>) -> CommandQueue {
        Self::start_with(buffer_size, threads, registry, vec![], async {})
    }

    /// Starts with commands saved by an earlier run. They are listed straight away and run once
    /// `ready` completes. Commands sent meanwhile follow them, so writes to a pointer keep their order.
    pub fn start_with(buffer_size: usize, threads: usize, registry: Arc<CommandRegistry>,
                      resumed: Vec<Box<dyn Command>>, ready: impl Future<Output = ()> + Send + 'static) -> CommandQueue {
        let lane_count = threads.max(1);
        let pending_keys = Arc::new(PendingKeys::default());

        let mut lane_senders = Vec::with_capacity(lane_count);
        for _ in 0..lane_count {
            let (lane_sender, lane_receiver) = channel::<QueuedCommand>(buffer_size);
            lane_senders.push(lane_sender);
            tokio::spawn(Self::run_lane(lane_receiver, registry.clone(), pending_keys.clone()));
        }

        let unordered_sender = if lane_count > 1 {
            let (unordered_sender, unordered_receiver) = channel::<QueuedCommand>(buffer_size);
            tokio::spawn(Self::run_unordered(unordered_receiver, registry.clone(), buffer_size));
            Some(unordered_sender)
        } else {
            None
        };

        // read the queue and pass each command to its lane. Commands are listed as they are accepted,
        // so they can be looked up while they wait for room here
        let (command_queue_sender, mut command_queue_receiver) = channel::<Box<dyn Command>>(buffer_size);
        for command in &resumed {
            registry.register(command.as_ref());
        }
        let command_queue = CommandQueue::new(command_queue_sender, registry.clone());
        tokio::spawn(async move {
            let mut sequence = 0u64;
            if !resumed.is_empty() {
                ready.await;
            }
            let mut resumed = resumed.into_iter();
            loop {
                let command = match resumed.next() {
                    Some(command) => command,
                    None => match command_queue_receiver.recv().await {
                        Some(command) => command,
                        None => break,
                    },
                };

                sequence += 1;
                let lane = command.lane();
                if let (CommandLane::Unordered, Some(unordered_sender)) = (&lane, &unordered_sender) {
                    let command_id = command.id();
                    if unordered_sender.send(QueuedCommand { sequence, command, pending: None }).await.is_err() {
                        error!("unordered command lane has stopped: dropping command [{}]", command_id);
                        registry.set_state(command_id, FAILED, Some("unordered command lane has stopped".to_string()));
                    }
                    continue;
                }
                let lane_index = Self::lane_index(&lane, lane_count);
                let pending = pending_keys.add(&lane, sequence);
                let command_id = command.id();
                if lane_senders[lane_index].send(QueuedCommand { sequence, command, pending }).await.is_err() {
                    error!("command lane [{}] has stopped: dropping command [{}]", lane_index, command_id);
                    // listed as finished, or it would be kept as unfinished for good
                    registry.set_state(command_id, FAILED, Some(format!("command lane [{}] has stopped", lane_index)));
                }
            }
        });

        command_queue
    }

    fn lane_index(lane: &CommandLane, lane_count: usize) -> usize {
        match lane {
            _ if lane_count == 1 => 0,
            CommandLane::Bulk => 0,
            // only routed to a numbered lane when there is a single lane
            CommandLane::Unordered => 0,
            CommandLane::Keyed(key) => {
                let mut hasher = DefaultHasher::new();
                key.hash(&mut hasher);
                1 + (hasher.finish() % (lane_count as u64 - 1)) as usize
            }
        }
    }

    // execute commands and record their state in the registry
    async fn run_lane(receiver: Receiver<QueuedCommand>, registry: Arc<CommandRegistry>, pending_keys: Arc<PendingKeys>) {
        const LANE_NAME: &str = "command lane";
        let mut receiver = LaneReceiver { receiver, registry: registry.clone(), lane_name: LANE_NAME };
        let mut last_hash = vec![];
        while let Some(QueuedCommand { sequence, command, pending: _pending }) = receiver.recv().await {
            let unfinished = Unfinished::new(&registry, command.id(), LANE_NAME);
            let command_action_hash = command.action_hash();
            if last_hash == command_action_hash {
                Self::finish(command, Ok(())).await.ok();
                unfinished.finish(ABORTED, None);
            } else {
                pending_keys.wait_for_earlier(&command.depends_on(), sequence).await;

                registry.set_state(command.id(), RUNNING, None);
                match Self::execute_with_retries(command).await {
                    Ok(()) => {
                        unfinished.finish(COMPLETED, None);
                        // only a success makes an identical command redundant: one sent after
                        // a failure (e.g. the same write tried again) still runs
                        last_hash = command_action_hash;
                    }
                    Err(error) => {
                        unfinished.finish(FAILED, Some(error.to_string()));
                        last_hash = vec![];
                    }
                }
            }
        }
    }

    /// Runs unordered commands concurrently, up to `buffer_size` at once, each with its own
    /// retries, so commands that batch their work (e.g. chunk uploads) can be gathered.
    async fn run_unordered(receiver: Receiver<QueuedCommand>, registry: Arc<CommandRegistry>, buffer_size: usize) {
        const LANE_NAME: &str = "unordered command lane";
        let mut receiver = LaneReceiver { receiver, registry: registry.clone(), lane_name: LANE_NAME };
        let permits = Arc::new(Semaphore::new(buffer_size.max(1)));
        while let Some(QueuedCommand { command, .. }) = receiver.recv().await {
            // taken before waiting for a permit, so the command is failed if the lane stops meanwhile
            let unfinished = Unfinished::new(&registry, command.id(), LANE_NAME);
            let permit = permits.clone().acquire_owned().await.expect("unordered lane permits closed");
            let registry = registry.clone();
            tokio::spawn(async move {
                let _permit = permit;
                registry.set_state(command.id(), RUNNING, None);
                match Self::execute_with_retries(command).await {
                    Ok(()) => unfinished.finish(COMPLETED, None),
                    Err(error) => unfinished.finish(FAILED, Some(error.to_string())),
                }
            });
        }
    }

    // takes the command by value: a borrow held across an await would need `Command: Sync`
    /// Runs the command, retrying recoverable errors. Returns the last error if it failed.
    async fn execute_with_retries(command: Box<dyn Command>) -> Result<(), CommandError> {
        let mut attempt = 1;
        loop {
            match command.execute().await {
                Ok(_) => return Self::finish(command, Ok(())).await,
                Err(error) => {
                    match error {
                        CommandError::Unrecoverable(_) | CommandError::Unresolved(_) => {
                            error!("failed to execute command [{}] with single attempt (skipping): [{:?}]", command.id(), error);
                            return Self::finish(command, Err(error)).await;
                        },
                        CommandError::Recoverable(_) => {
                            if attempt <= 5 {
                                warn!("failed to execute command [{}] on attempt [{}] (retrying): [{:?}]", command.id(), attempt, error);
                                let backoff =  attempt * attempt;
                                sleep(Duration::from_secs(backoff)).await;
                                attempt += 1;
                            } else {
                                error!("failed to execute command [{}] after attempt [{}] (skipping): [{:?}]", command.id(), attempt, error);
                                return Self::finish(command, Err(error)).await;
                            }
                        }
                    }
                }
            }
        }
    }

    /// Tells the command its final outcome, then passes the outcome on.
    async fn finish(command: Box<dyn Command>, result: Result<(), CommandError>) -> Result<(), CommandError> {
        tokio::task::spawn_blocking(move || {
            command.finished(result.as_ref().err());
            result
        }).await.unwrap_or_else(|e| Err(CommandError::Unrecoverable(format!("command failed to finish: {}", e))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use async_trait::async_trait;
    use tokio::sync::{Mutex, Semaphore};
    use crate::client::command::command_details::CommandState;
    use crate::client::command::Command;
    use crate::client::command::error::CommandError;

    #[derive(Clone)]
    struct MockCommand {
        id: u128,
        action_hash: Vec<u8>,
        results: Arc<Mutex<Vec<Result<(), CommandError>>>>,
        lane: Option<CommandLane>,
        depends_on: Vec<Vec<u8>>,
        // when set, execute waits for a permit, so a test can hold the command running
        gate: Option<Arc<Semaphore>>,
        // ids of executed commands, in the order they started
        started: Arc<std::sync::Mutex<Vec<u128>>>,
        // ids of commands told they have finished, and whether they succeeded
        finished: Arc<std::sync::Mutex<Vec<(u128, bool)>>>,
        // when set, execute panics, as a bug in a command might
        panics: bool,
    }

    impl MockCommand {
        fn new(id: u128, action_hash: Vec<u8>, results: Vec<Result<(), CommandError>>) -> Self {
            Self {
                id,
                action_hash,
                results: Arc::new(Mutex::new(results)),
                lane: None,
                depends_on: vec![],
                gate: None,
                started: Arc::new(std::sync::Mutex::new(vec![])),
                finished: Arc::new(std::sync::Mutex::new(vec![])),
                panics: false,
            }
        }

        fn keyed(id: u128, key: u8, started: &Arc<std::sync::Mutex<Vec<u128>>>) -> Self {
            let mut command = Self::new(id, vec![id as u8], vec![]);
            command.lane = Some(CommandLane::Keyed(vec![key]));
            command.started = started.clone();
            command
        }

        fn bulk(id: u128, started: &Arc<std::sync::Mutex<Vec<u128>>>) -> Self {
            let mut command = Self::new(id, vec![id as u8], vec![]);
            command.lane = Some(CommandLane::Bulk);
            command.started = started.clone();
            command
        }

        fn unordered(id: u128, started: &Arc<std::sync::Mutex<Vec<u128>>>) -> Self {
            let mut command = Self::new(id, vec![id as u8], vec![]);
            command.lane = Some(CommandLane::Unordered);
            command.started = started.clone();
            command
        }

        fn gated(mut self, gate: &Arc<Semaphore>) -> Self {
            self.gate = Some(gate.clone());
            self
        }

        fn panicking(mut self) -> Self {
            self.panics = true;
            self
        }

        fn depending_on(mut self, key: u8) -> Self {
            self.depends_on = vec![vec![key]];
            self
        }
    }

    #[async_trait]
    impl Command for MockCommand {
        async fn execute(&self) -> Result<(), CommandError> {
            self.started.lock().unwrap().push(self.id);
            if let Some(gate) = &self.gate {
                gate.acquire().await.unwrap().forget();
            }
            if self.panics {
                panic!("command [{}] panicked", self.id);
            }
            let mut results = self.results.lock().await;
            if let Some(res) = results.pop() {
                res
            } else {
                Ok(())
            }
        }

        fn action_hash(&self) -> Vec<u8> {
            self.action_hash.clone()
        }

        fn id(&self) -> u128 {
            self.id
        }

        fn lane(&self) -> CommandLane {
            self.lane.clone().unwrap_or(CommandLane::Keyed(self.action_hash.clone()))
        }

        fn depends_on(&self) -> Vec<Vec<u8>> {
            self.depends_on.clone()
        }

        fn finished(&self, error: Option<&CommandError>) {
            self.finished.lock().unwrap().push((self.id, error.is_none()));
        }
    }

    async fn wait_for_state(registry: &CommandRegistry, command_id: u128, expected_state: CommandState) {
        for _ in 0..100 { // Wait up to 10 seconds (100 * 100ms)
            if registry.get(command_id).is_some_and(|details| details.state() == &expected_state) {
                return;
            }
            sleep(Duration::from_millis(100)).await;
        }
        panic!("Timed out waiting for command {} to reach state {:?}", command_id, expected_state);
    }

    async fn assert_stays_waiting(registry: &CommandRegistry, command_id: u128) {
        sleep(Duration::from_millis(300)).await;
        assert_eq!(registry.get(command_id).unwrap().state(), &CommandState::WAITING);
    }

    /// Finds two keys that hash to different keyed lanes.
    fn keys_on_different_lanes(lane_count: usize) -> (u8, u8) {
        let lane_of = |key: u8| Executor::lane_index(&CommandLane::Keyed(vec![key]), lane_count);
        let other = (1..=u8::MAX).find(|key| lane_of(*key) != lane_of(0)).unwrap();
        (0, other)
    }

    #[test]
    fn test_lane_index() {
        let key = CommandLane::Keyed(vec![1, 2, 3]);
        assert_eq!(Executor::lane_index(&key, 1), 0);
        assert_eq!(Executor::lane_index(&CommandLane::Bulk, 1), 0);
        assert_eq!(Executor::lane_index(&CommandLane::Bulk, 4), 0);
        let index = Executor::lane_index(&key, 4);
        assert!((1..4).contains(&index));
        assert_eq!(Executor::lane_index(&key, 4), index);
        assert_eq!(Executor::lane_index(&CommandLane::Unordered, 1), 0);
    }

    #[tokio::test]
    async fn test_commands_left_in_a_lane_that_panics_are_failed() {
        let registry = Arc::new(CommandRegistry::new(1000));
        let sender = Executor::start(10, 1, registry.clone());
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let gate = Arc::new(Semaphore::new(0));
        sender.send(Box::new(MockCommand::bulk(1, &started).gated(&gate).panicking())).await.unwrap();
        wait_for_state(&registry, 1, RUNNING).await;
        // these wait in the lane behind the command that will panic
        sender.send(Box::new(MockCommand::bulk(2, &started))).await.unwrap();
        sender.send(Box::new(MockCommand::bulk(3, &started))).await.unwrap();
        assert_stays_waiting(&registry, 3).await;

        gate.add_permits(1);
        for id in 1..=3 {
            wait_for_state(&registry, id, FAILED).await;
        }
        assert_eq!(registry.get(1).unwrap().properties().get("error").unwrap(), "command lane stopped before the command finished");
        assert_eq!(registry.get(3).unwrap().properties().get("error").unwrap(), "command lane has stopped");
        assert_eq!(*started.lock().unwrap(), vec![1]);

        // commands sent once the lane has stopped are failed by the dispatcher
        sender.send(Box::new(MockCommand::bulk(4, &started))).await.unwrap();
        wait_for_state(&registry, 4, FAILED).await;
    }

    #[tokio::test]
    async fn test_unordered_command_that_panics_is_failed() {
        let registry = Arc::new(CommandRegistry::new(1000));
        let sender = Executor::start(10, 2, registry.clone());
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        sender.send(Box::new(MockCommand::unordered(1, &started).panicking())).await.unwrap();
        wait_for_state(&registry, 1, FAILED).await;
        // only that command's task stopped, so the lane still runs others
        sender.send(Box::new(MockCommand::unordered(2, &started))).await.unwrap();
        wait_for_state(&registry, 2, COMPLETED).await;
    }

    #[tokio::test]
    async fn test_commands_are_told_once_they_have_finished() {
        let registry = Arc::new(CommandRegistry::new(1000));
        let sender = Executor::start(10, 1, registry.clone());
        let finished = Arc::new(std::sync::Mutex::new(vec![]));
        let unresolved = Err(CommandError::Unresolved("paid for".to_string()));
        let retried = Err(CommandError::Recoverable("try again".to_string()));
        // results are taken from the end; 3 repeats 2, so it is skipped
        for (id, action, results) in [(1, 1, vec![unresolved]), (2, 2, vec![Ok(()), retried]), (3, 2, vec![])] {
            let mut command = MockCommand::new(id, vec![action], results);
            command.finished = finished.clone();
            sender.send(Box::new(command)).await.unwrap();
        }
        wait_for_state(&registry, 1, FAILED).await;
        wait_for_state(&registry, 2, COMPLETED).await;
        wait_for_state(&registry, 3, ABORTED).await;
        assert_eq!(*finished.lock().unwrap(), vec![(1, false), (2, true), (3, true)]);
    }

    #[tokio::test]
    async fn test_unordered_commands_run_concurrently() {
        let registry = Arc::new(CommandRegistry::new(1000));
        let sender = Executor::start(10, 2, registry.clone());
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let gate = Arc::new(Semaphore::new(0));

        for id in 1..=3 {
            sender.send(Box::new(MockCommand::unordered(id, &started).gated(&gate))).await.unwrap();
        }
        // all three run at once, although none has finished
        for id in 1..=3 {
            wait_for_state(&registry, id, RUNNING).await;
        }
        assert_eq!(started.lock().unwrap().len(), 3);

        gate.add_permits(3);
        for id in 1..=3 {
            wait_for_state(&registry, id, COMPLETED).await;
        }
    }

    #[tokio::test]
    async fn test_unordered_commands_do_not_hold_up_keyed_lanes() {
        let registry = Arc::new(CommandRegistry::new(1000));
        let sender = Executor::start(10, 2, registry.clone());
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let gate = Arc::new(Semaphore::new(0));

        sender.send(Box::new(MockCommand::unordered(1, &started).gated(&gate))).await.unwrap();
        wait_for_state(&registry, 1, RUNNING).await;
        sender.send(Box::new(MockCommand::keyed(2, 0, &started))).await.unwrap();
        wait_for_state(&registry, 2, COMPLETED).await;

        gate.add_permits(1);
        wait_for_state(&registry, 1, COMPLETED).await;
    }

    #[tokio::test]
    async fn test_unordered_commands_run_one_at_a_time_on_a_single_lane() {
        let registry = Arc::new(CommandRegistry::new(1000));
        let sender = Executor::start(10, 1, registry.clone());
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let gate = Arc::new(Semaphore::new(0));

        sender.send(Box::new(MockCommand::unordered(1, &started).gated(&gate))).await.unwrap();
        sender.send(Box::new(MockCommand::unordered(2, &started))).await.unwrap();
        wait_for_state(&registry, 1, RUNNING).await;
        assert_stays_waiting(&registry, 2).await;

        gate.add_permits(1);
        wait_for_state(&registry, 2, COMPLETED).await;
    }

    #[tokio::test]
    async fn test_execute_success() {
        let registry = Arc::new(CommandRegistry::new(1000));
        let sender = Executor::start(10, 1, registry.clone());

        let command = MockCommand::new(1, vec![1], vec![Ok(())]);
        sender.send(Box::new(command)).await.unwrap();

        wait_for_state(&registry, 1, COMPLETED).await;
    }

    #[tokio::test]
    async fn test_execute_failure_recoverable() {
        let registry = Arc::new(CommandRegistry::new(1000));
        let sender = Executor::start(10, 1, registry.clone());

        // Fail twice with recoverable error, then succeed
        // Note: results are popped, so push in reverse order: Ok, Err, Err
        let results = vec![
            Ok(()),
            Err(CommandError::Recoverable("fail 2".to_string())),
            Err(CommandError::Recoverable("fail 1".to_string())),
        ];
        let command = MockCommand::new(2, vec![2], results);
        sender.send(Box::new(command)).await.unwrap();

        wait_for_state(&registry, 2, COMPLETED).await;
    }

    #[tokio::test]
    async fn test_execute_failure_unrecoverable() {
        let registry = Arc::new(CommandRegistry::new(1000));
        let sender = Executor::start(10, 1, registry.clone());

        let results = vec![
            Err(CommandError::Unrecoverable("fail".to_string())),
        ];
        let command = MockCommand::new(3, vec![3], results);
        sender.send(Box::new(command)).await.unwrap();

        wait_for_state(&registry, 3, FAILED).await;
        let details = registry.get(3).unwrap();
        assert_eq!(details.properties().get("error").unwrap(), "unrecoverable error: fail");
        assert!(details.terminated_at().is_some());
    }

    #[tokio::test]
    async fn test_execute_duplicate() {
        let registry = Arc::new(CommandRegistry::new(1000));
        let sender = Executor::start(10, 4, registry.clone());

        let command1 = MockCommand::new(4, vec![4], vec![Ok(())]);
        let command2 = MockCommand::new(5, vec![4], vec![Ok(())]); // Same hash as command1

        sender.send(Box::new(command1)).await.unwrap();
        // Wait for first to complete
        wait_for_state(&registry, 4, COMPLETED).await;

        sender.send(Box::new(command2)).await.unwrap();
        // Second should be aborted because hash matches last executed
        wait_for_state(&registry, 5, ABORTED).await;
    }

    #[tokio::test]
    async fn test_same_key_runs_in_order() {
        let registry = Arc::new(CommandRegistry::new(1000));
        let sender = Executor::start(10, 4, registry.clone());
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let gate = Arc::new(Semaphore::new(0));

        sender.send(Box::new(MockCommand::keyed(10, 7, &started).gated(&gate))).await.unwrap();
        sender.send(Box::new(MockCommand::keyed(11, 7, &started))).await.unwrap();
        wait_for_state(&registry, 10, RUNNING).await;
        // the second command waits behind the first, which is held running
        assert_stays_waiting(&registry, 11).await;

        gate.add_permits(1);
        wait_for_state(&registry, 11, COMPLETED).await;
        assert_eq!(*started.lock().unwrap(), vec![10, 11]);
    }

    #[tokio::test]
    async fn test_different_keys_run_concurrently() {
        let registry = Arc::new(CommandRegistry::new(1000));
        let sender = Executor::start(10, 4, registry.clone());
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let gate = Arc::new(Semaphore::new(0));
        let (key_a, key_b) = keys_on_different_lanes(4);

        sender.send(Box::new(MockCommand::keyed(20, key_a, &started).gated(&gate))).await.unwrap();
        sender.send(Box::new(MockCommand::keyed(21, key_b, &started))).await.unwrap();

        // completes while the first command is still held running
        wait_for_state(&registry, 21, COMPLETED).await;
        gate.add_permits(1);
        wait_for_state(&registry, 20, COMPLETED).await;
    }

    #[tokio::test]
    async fn test_single_thread_runs_everything_in_order() {
        let registry = Arc::new(CommandRegistry::new(1000));
        let sender = Executor::start(10, 1, registry.clone());
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let gate = Arc::new(Semaphore::new(0));

        sender.send(Box::new(MockCommand::bulk(30, &started).gated(&gate))).await.unwrap();
        sender.send(Box::new(MockCommand::keyed(31, 1, &started))).await.unwrap();
        wait_for_state(&registry, 30, RUNNING).await;
        assert_stays_waiting(&registry, 31).await;

        gate.add_permits(1);
        wait_for_state(&registry, 31, COMPLETED).await;
        assert_eq!(*started.lock().unwrap(), vec![30, 31]);
    }

    #[tokio::test]
    async fn test_bulk_does_not_block_keyed() {
        let registry = Arc::new(CommandRegistry::new(1000));
        let sender = Executor::start(10, 2, registry.clone());
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let gate = Arc::new(Semaphore::new(0));

        sender.send(Box::new(MockCommand::bulk(40, &started).gated(&gate))).await.unwrap();
        sender.send(Box::new(MockCommand::keyed(41, 1, &started))).await.unwrap();

        wait_for_state(&registry, 41, COMPLETED).await;
        gate.add_permits(1);
        wait_for_state(&registry, 40, COMPLETED).await;
    }

    #[tokio::test]
    async fn test_dependency_waits_for_earlier_command() {
        let registry = Arc::new(CommandRegistry::new(1000));
        let sender = Executor::start(10, 4, registry.clone());
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let gate = Arc::new(Semaphore::new(0));
        let (recipient, owner) = keys_on_different_lanes(4);

        // e.g. the recipient pointer is created, then the owner pointer is transferred to it
        sender.send(Box::new(MockCommand::keyed(50, recipient, &started).gated(&gate))).await.unwrap();
        sender.send(Box::new(MockCommand::keyed(51, owner, &started).depending_on(recipient))).await.unwrap();
        wait_for_state(&registry, 50, RUNNING).await;
        assert_stays_waiting(&registry, 51).await;

        gate.add_permits(1);
        wait_for_state(&registry, 51, COMPLETED).await;
        assert_eq!(*started.lock().unwrap(), vec![50, 51]);
    }

    #[tokio::test(start_paused = true)]
    async fn test_dependency_waits_as_long_as_it_takes() {
        let registry = Arc::new(CommandRegistry::new(1000));
        let sender = Executor::start(10, 4, registry.clone());
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let gate = Arc::new(Semaphore::new(0));
        let (recipient, owner) = keys_on_different_lanes(4);

        sender.send(Box::new(MockCommand::keyed(52, recipient, &started).gated(&gate))).await.unwrap();
        sender.send(Box::new(MockCommand::keyed(53, owner, &started).depending_on(recipient))).await.unwrap();
        wait_for_state(&registry, 52, RUNNING).await;

        // e.g. the recipient's payment is followed up for over an hour
        sleep(Duration::from_secs(2 * 60 * 60)).await;
        assert_stays_waiting(&registry, 53).await;

        gate.add_permits(1);
        wait_for_state(&registry, 53, COMPLETED).await;
        assert_eq!(*started.lock().unwrap(), vec![52, 53]);
    }

    #[tokio::test]
    async fn test_dependency_is_released_if_the_command_panics() {
        let registry = Arc::new(CommandRegistry::new(1000));
        let sender = Executor::start(10, 4, registry.clone());
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let gate = Arc::new(Semaphore::new(0));
        let (recipient, owner) = keys_on_different_lanes(4);

        sender.send(Box::new(MockCommand::keyed(54, recipient, &started).gated(&gate))).await.unwrap();
        sender.send(Box::new(MockCommand::keyed(55, owner, &started).depending_on(recipient))).await.unwrap();
        assert_stays_waiting(&registry, 55).await;

        gate.close(); // the running command panics
        wait_for_state(&registry, 55, COMPLETED).await;
    }

    #[tokio::test]
    async fn test_dependency_ignores_later_commands() {
        let registry = Arc::new(CommandRegistry::new(1000));
        let sender = Executor::start(10, 4, registry.clone());
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let gate = Arc::new(Semaphore::new(0));
        let (recipient, owner) = keys_on_different_lanes(4);

        sender.send(Box::new(MockCommand::keyed(60, owner, &started).depending_on(recipient))).await.unwrap();
        // sent after the dependent command, so not waited for
        sender.send(Box::new(MockCommand::keyed(61, recipient, &started).gated(&gate))).await.unwrap();

        wait_for_state(&registry, 60, COMPLETED).await;
        gate.add_permits(1);
        wait_for_state(&registry, 61, COMPLETED).await;
    }

    #[tokio::test]
    async fn test_resumed_commands_run_before_new_ones_once_ready() {
        let registry = Arc::new(CommandRegistry::new(1000));
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let online = Arc::new(Semaphore::new(0));
        let resumed: Vec<Box<dyn Command>> = vec![Box::new(MockCommand::keyed(80, 1, &started)), Box::new(MockCommand::keyed(81, 1, &started))];
        let ready = online.clone();
        let sender = Executor::start_with(10, 4, registry.clone(), resumed, async move { ready.acquire().await.unwrap().forget() });

        // listed straight away, although they cannot run yet
        assert!(registry.get(81).is_some());
        sender.send(Box::new(MockCommand::keyed(82, 1, &started))).await.unwrap();
        assert_stays_waiting(&registry, 80).await;
        assert!(started.lock().unwrap().is_empty());

        online.add_permits(1);
        wait_for_state(&registry, 82, COMPLETED).await;
        assert_eq!(*started.lock().unwrap(), vec![80, 81, 82]);
    }

    #[tokio::test]
    async fn test_execute_duplicate_after_failure_runs() {
        let registry = Arc::new(CommandRegistry::new(1000));
        let sender = Executor::start(10, 4, registry.clone());

        let command1 = MockCommand::new(70, vec![70], vec![Err(CommandError::Unrecoverable("fail".to_string()))]);
        let command2 = MockCommand::new(71, vec![70], vec![Ok(())]); // Same hash as command1

        sender.send(Box::new(command1)).await.unwrap();
        wait_for_state(&registry, 70, FAILED).await;

        // the first attempt failed, so the same action is tried again rather than aborted
        sender.send(Box::new(command2)).await.unwrap();
        wait_for_state(&registry, 71, COMPLETED).await;
    }

    #[tokio::test]
    async fn test_commands_are_listed_while_their_lane_is_full() {
        let registry = Arc::new(CommandRegistry::new(1000));
        let sender = Executor::start(1, 1, registry.clone());
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let gate = Arc::new(Semaphore::new(0));

        sender.send(Box::new(MockCommand::keyed(90, 1, &started).gated(&gate))).await.unwrap();
        wait_for_state(&registry, 90, RUNNING).await;
        // one waits on the lane and one in the queue, so the last is accepted but not passed on yet
        for id in 91..=93 {
            sender.send(Box::new(MockCommand::keyed(id, 1, &started))).await.unwrap();
            assert_eq!(registry.get(id).unwrap().state(), &CommandState::WAITING);
        }

        gate.add_permits(1);
        wait_for_state(&registry, 93, COMPLETED).await;
    }
}
