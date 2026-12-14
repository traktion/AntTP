use std::collections::{BTreeSet, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;
use std::time::Duration;
use actix_web::web::Data;
use indexmap::IndexMap;
use log::{debug, error, warn};
use tokio::sync::mpsc::{channel, Receiver, Sender};
use tokio::sync::{Mutex, Notify, Semaphore};
use tokio::time::sleep;
use crate::client::command::{Command, CommandLane};
use crate::client::command::command_details::{CommandDetails, CommandState};
use crate::client::command::command_details::CommandState::{ABORTED, COMPLETED, FAILED, RUNNING};
use crate::client::command::error::CommandError;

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
    pub async fn start(buffer_size: usize, threads: usize, executor_map: Data<Mutex<IndexMap<u128, CommandDetails>>>) -> Sender<Box<dyn Command>> {
        Self::start_with(buffer_size, threads, executor_map, vec![], async {}).await
    }

    /// Starts with commands saved by an earlier run. They are listed straight away and run once
    /// `ready` completes. Commands sent meanwhile follow them, so writes to a pointer keep their order.
    pub async fn start_with(buffer_size: usize, threads: usize, executor_map: Data<Mutex<IndexMap<u128, CommandDetails>>>,
                            resumed: Vec<Box<dyn Command>>, ready: impl Future<Output = ()> + Send + 'static) -> Sender<Box<dyn Command>> {
        let lane_count = threads.max(1);
        let pending_keys = Arc::new(PendingKeys::default());

        let mut lane_senders = Vec::with_capacity(lane_count);
        for _ in 0..lane_count {
            let (lane_sender, lane_receiver) = channel::<QueuedCommand>(buffer_size);
            lane_senders.push(lane_sender);
            tokio::spawn(Self::run_lane(lane_receiver, executor_map.clone(), buffer_size, pending_keys.clone()));
        }

        let unordered_sender = if lane_count > 1 {
            let (unordered_sender, unordered_receiver) = channel::<QueuedCommand>(buffer_size);
            tokio::spawn(Self::run_unordered(unordered_receiver, executor_map.clone(), buffer_size));
            Some(unordered_sender)
        } else {
            None
        };

        // read the queue, insert command details into the executor map and pass each command to its lane
        let (command_queue_sender, mut command_queue_receiver) = channel::<Box<dyn Command>>(buffer_size);
        for command in &resumed {
            executor_map.get_ref().lock().await.insert(command.id(), CommandDetails::new(command));
        }
        tokio::spawn(async move {
            let mut sequence = 0u64;
            if !resumed.is_empty() {
                ready.await;
            }
            let mut resumed = resumed.into_iter();
            loop {
                let command = match resumed.next() {
                    Some(command) => command,
                    None => {
                        let Some(command) = command_queue_receiver.recv().await else { break };
                        let command_details = CommandDetails::new(&command);
                        debug!("command buffered: [{:?}]", command_details);
                        executor_map.get_ref().lock().await.insert(command.id(), command_details);
                        command
                    }
                };

                sequence += 1;
                let lane = command.lane();
                if let (CommandLane::Unordered, Some(unordered_sender)) = (&lane, &unordered_sender) {
                    let command_id = command.id();
                    if unordered_sender.send(QueuedCommand { sequence, command, pending: None }).await.is_err() {
                        error!("unordered command lane has stopped: dropping command [{}]", command_id);
                    }
                    continue;
                }
                let lane_index = Self::lane_index(&lane, lane_count);
                let pending = pending_keys.add(&lane, sequence);
                let command_id = command.id();
                if lane_senders[lane_index].send(QueuedCommand { sequence, command, pending }).await.is_err() {
                    error!("command lane [{}] has stopped: dropping command [{}]", lane_index, command_id);
                }
            }
        });

        command_queue_sender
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

    // execute commands and update command details in the executor map
    async fn run_lane(mut receiver: Receiver<QueuedCommand>, executor_map: Data<Mutex<IndexMap<u128, CommandDetails>>>,
                      buffer_size: usize, pending_keys: Arc<PendingKeys>) {
        let mut last_hash = vec![];
        while let Some(QueuedCommand { sequence, command, pending: _pending }) = receiver.recv().await {
            let command_action_hash = command.action_hash();
            if last_hash == command_action_hash {
                let command_id = command.id();
                Self::finish(command, Ok(())).await.ok();
                Self::update_executor_map(&executor_map, buffer_size, command_id, ABORTED, None).await;
            } else {
                pending_keys.wait_for_earlier(&command.depends_on(), sequence).await;

                let command_id = command.id();
                Self::update_executor_map(&executor_map, buffer_size, command_id, RUNNING, None).await;
                match Self::execute_with_retries(command).await {
                    Ok(()) => {
                        Self::update_executor_map(&executor_map, buffer_size, command_id, COMPLETED, None).await;
                        // only a success makes an identical command redundant: one sent after
                        // a failure (e.g. the same write tried again) still runs
                        last_hash = command_action_hash;
                    }
                    Err(error) => {
                        Self::update_executor_map(&executor_map, buffer_size, command_id, FAILED, Some(error.to_string())).await;
                        last_hash = vec![];
                    }
                }
            }
        }
    }

    /// Runs unordered commands concurrently, up to `buffer_size` at once, each with its own
    /// retries, so commands that batch their work (e.g. chunk uploads) can be gathered.
    async fn run_unordered(mut receiver: Receiver<QueuedCommand>, executor_map: Data<Mutex<IndexMap<u128, CommandDetails>>>,
                           buffer_size: usize) {
        let permits = Arc::new(Semaphore::new(buffer_size.max(1)));
        while let Some(QueuedCommand { command, .. }) = receiver.recv().await {
            let permit = permits.clone().acquire_owned().await.expect("unordered lane permits closed");
            let executor_map = executor_map.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let command_id = command.id();
                Self::update_executor_map(&executor_map, buffer_size, command_id, RUNNING, None).await;
                match Self::execute_with_retries(command).await {
                    Ok(()) => Self::update_executor_map(&executor_map, buffer_size, command_id, COMPLETED, None).await,
                    Err(error) => Self::update_executor_map(&executor_map, buffer_size, command_id, FAILED, Some(error.to_string())).await,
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

    /*async fn log_executor_map(executor_map: &Data<Mutex<IndexMap<u128, CommandDetails>>>) {
        let mut executor_map_string = String::new();
        executor_map.lock().await.iter().for_each(|(_, v)| executor_map_string += &format!("{:?},", v).as_str());
        debug!("command queue {:?}", executor_map_string);
    }*/

    async fn update_executor_map(executor_map: &Data<Mutex<IndexMap<u128, CommandDetails>>>, buffer_size: usize, command_id: u128,
                                 command_state: CommandState, error: Option<String>) {
        let maybe_command_details = match executor_map.get_ref().lock().await.get(&command_id) {
            Some(command_details) => {
                let mut new_command_details = command_details.clone();
                new_command_details.set_state(command_state);
                if let Some(error) = error {
                    new_command_details.set_error(error);
                }
                Some(new_command_details)
            },
            None => None, // should never happen
        };
        if let Some(command_detail) = maybe_command_details {
            executor_map.get_ref().lock().await.insert(command_id.clone(), command_detail.clone());
            debug!("command status: [{:?}]", command_detail);
        }
        if executor_map.get_ref().lock().await.len() > (buffer_size * 128) {
            // todo: tune size/content to prevent useful records scrolling out of the map
            // todo: improve performance as this is O(n)
            executor_map.get_ref().lock().await.shift_remove_index(0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use async_trait::async_trait;
    use tokio::sync::Semaphore;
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

    async fn wait_for_state(executor_map: &Data<Mutex<IndexMap<u128, CommandDetails>>>, command_id: u128, expected_state: CommandState) {
        for _ in 0..100 { // Wait up to 10 seconds (100 * 100ms)
            let map = executor_map.lock().await;
            if let Some(details) = map.get(&command_id) {
                if details.state() == &expected_state {
                    return;
                }
            }
            drop(map);
            sleep(Duration::from_millis(100)).await;
        }
        panic!("Timed out waiting for command {} to reach state {:?}", command_id, expected_state);
    }

    async fn assert_stays_waiting(executor_map: &Data<Mutex<IndexMap<u128, CommandDetails>>>, command_id: u128) {
        sleep(Duration::from_millis(300)).await;
        let map = executor_map.lock().await;
        assert_eq!(map.get(&command_id).unwrap().state(), &CommandState::WAITING);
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
    async fn test_commands_are_told_once_they_have_finished() {
        let executor_map = Data::new(Mutex::new(IndexMap::new()));
        let sender = Executor::start(10, 1, executor_map.clone()).await;
        let finished = Arc::new(std::sync::Mutex::new(vec![]));
        let unresolved = Err(CommandError::Unresolved("paid for".to_string()));
        let retried = Err(CommandError::Recoverable("try again".to_string()));
        // results are taken from the end; 3 repeats 2, so it is skipped
        for (id, action, results) in [(1, 1, vec![unresolved]), (2, 2, vec![Ok(()), retried]), (3, 2, vec![])] {
            let mut command = MockCommand::new(id, vec![action], results);
            command.finished = finished.clone();
            sender.send(Box::new(command)).await.unwrap();
        }
        wait_for_state(&executor_map, 1, FAILED).await;
        wait_for_state(&executor_map, 2, COMPLETED).await;
        wait_for_state(&executor_map, 3, ABORTED).await;
        assert_eq!(*finished.lock().unwrap(), vec![(1, false), (2, true), (3, true)]);
    }

    #[tokio::test]
    async fn test_unordered_commands_run_concurrently() {
        let executor_map = Data::new(Mutex::new(IndexMap::new()));
        let sender = Executor::start(10, 2, executor_map.clone()).await;
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let gate = Arc::new(Semaphore::new(0));

        for id in 1..=3 {
            sender.send(Box::new(MockCommand::unordered(id, &started).gated(&gate))).await.unwrap();
        }
        // all three run at once, although none has finished
        for id in 1..=3 {
            wait_for_state(&executor_map, id, RUNNING).await;
        }
        assert_eq!(started.lock().unwrap().len(), 3);

        gate.add_permits(3);
        for id in 1..=3 {
            wait_for_state(&executor_map, id, COMPLETED).await;
        }
    }

    #[tokio::test]
    async fn test_unordered_commands_do_not_hold_up_keyed_lanes() {
        let executor_map = Data::new(Mutex::new(IndexMap::new()));
        let sender = Executor::start(10, 2, executor_map.clone()).await;
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let gate = Arc::new(Semaphore::new(0));

        sender.send(Box::new(MockCommand::unordered(1, &started).gated(&gate))).await.unwrap();
        wait_for_state(&executor_map, 1, RUNNING).await;
        sender.send(Box::new(MockCommand::keyed(2, 0, &started))).await.unwrap();
        wait_for_state(&executor_map, 2, COMPLETED).await;

        gate.add_permits(1);
        wait_for_state(&executor_map, 1, COMPLETED).await;
    }

    #[tokio::test]
    async fn test_unordered_commands_run_one_at_a_time_on_a_single_lane() {
        let executor_map = Data::new(Mutex::new(IndexMap::new()));
        let sender = Executor::start(10, 1, executor_map.clone()).await;
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let gate = Arc::new(Semaphore::new(0));

        sender.send(Box::new(MockCommand::unordered(1, &started).gated(&gate))).await.unwrap();
        sender.send(Box::new(MockCommand::unordered(2, &started))).await.unwrap();
        wait_for_state(&executor_map, 1, RUNNING).await;
        assert_stays_waiting(&executor_map, 2).await;

        gate.add_permits(1);
        wait_for_state(&executor_map, 2, COMPLETED).await;
    }

    #[tokio::test]
    async fn test_execute_success() {
        let executor_map = Data::new(Mutex::new(IndexMap::new()));
        let sender = Executor::start(10, 1, executor_map.clone()).await;

        let command = MockCommand::new(1, vec![1], vec![Ok(())]);
        sender.send(Box::new(command)).await.unwrap();

        wait_for_state(&executor_map, 1, COMPLETED).await;
    }

    #[tokio::test]
    async fn test_execute_failure_recoverable() {
        let executor_map = Data::new(Mutex::new(IndexMap::new()));
        let sender = Executor::start(10, 1, executor_map.clone()).await;

        // Fail twice with recoverable error, then succeed
        // Note: results are popped, so push in reverse order: Ok, Err, Err
        let results = vec![
            Ok(()),
            Err(CommandError::Recoverable("fail 2".to_string())),
            Err(CommandError::Recoverable("fail 1".to_string())),
        ];
        let command = MockCommand::new(2, vec![2], results);
        sender.send(Box::new(command)).await.unwrap();

        wait_for_state(&executor_map, 2, COMPLETED).await;
    }

    #[tokio::test]
    async fn test_execute_failure_unrecoverable() {
        let executor_map = Data::new(Mutex::new(IndexMap::new()));
        let sender = Executor::start(10, 1, executor_map.clone()).await;

        let results = vec![
            Err(CommandError::Unrecoverable("fail".to_string())),
        ];
        let command = MockCommand::new(3, vec![3], results);
        sender.send(Box::new(command)).await.unwrap();

        wait_for_state(&executor_map, 3, FAILED).await;
        let map = executor_map.lock().await;
        assert_eq!(map.get(&3).unwrap().properties().get("error").unwrap(), "unrecoverable error: fail");
        assert!(map.get(&3).unwrap().terminated_at().is_some());
    }

    #[tokio::test]
    async fn test_execute_duplicate() {
        let executor_map = Data::new(Mutex::new(IndexMap::new()));
        let sender = Executor::start(10, 4, executor_map.clone()).await;

        let command1 = MockCommand::new(4, vec![4], vec![Ok(())]);
        let command2 = MockCommand::new(5, vec![4], vec![Ok(())]); // Same hash as command1

        sender.send(Box::new(command1)).await.unwrap();
        // Wait for first to complete
        wait_for_state(&executor_map, 4, COMPLETED).await;

        sender.send(Box::new(command2)).await.unwrap();
        // Second should be aborted because hash matches last executed
        wait_for_state(&executor_map, 5, ABORTED).await;
    }

    #[tokio::test]
    async fn test_same_key_runs_in_order() {
        let executor_map = Data::new(Mutex::new(IndexMap::new()));
        let sender = Executor::start(10, 4, executor_map.clone()).await;
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let gate = Arc::new(Semaphore::new(0));

        sender.send(Box::new(MockCommand::keyed(10, 7, &started).gated(&gate))).await.unwrap();
        sender.send(Box::new(MockCommand::keyed(11, 7, &started))).await.unwrap();
        wait_for_state(&executor_map, 10, RUNNING).await;
        // the second command waits behind the first, which is held running
        assert_stays_waiting(&executor_map, 11).await;

        gate.add_permits(1);
        wait_for_state(&executor_map, 11, COMPLETED).await;
        assert_eq!(*started.lock().unwrap(), vec![10, 11]);
    }

    #[tokio::test]
    async fn test_different_keys_run_concurrently() {
        let executor_map = Data::new(Mutex::new(IndexMap::new()));
        let sender = Executor::start(10, 4, executor_map.clone()).await;
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let gate = Arc::new(Semaphore::new(0));
        let (key_a, key_b) = keys_on_different_lanes(4);

        sender.send(Box::new(MockCommand::keyed(20, key_a, &started).gated(&gate))).await.unwrap();
        sender.send(Box::new(MockCommand::keyed(21, key_b, &started))).await.unwrap();

        // completes while the first command is still held running
        wait_for_state(&executor_map, 21, COMPLETED).await;
        gate.add_permits(1);
        wait_for_state(&executor_map, 20, COMPLETED).await;
    }

    #[tokio::test]
    async fn test_single_thread_runs_everything_in_order() {
        let executor_map = Data::new(Mutex::new(IndexMap::new()));
        let sender = Executor::start(10, 1, executor_map.clone()).await;
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let gate = Arc::new(Semaphore::new(0));

        sender.send(Box::new(MockCommand::bulk(30, &started).gated(&gate))).await.unwrap();
        sender.send(Box::new(MockCommand::keyed(31, 1, &started))).await.unwrap();
        wait_for_state(&executor_map, 30, RUNNING).await;
        assert_stays_waiting(&executor_map, 31).await;

        gate.add_permits(1);
        wait_for_state(&executor_map, 31, COMPLETED).await;
        assert_eq!(*started.lock().unwrap(), vec![30, 31]);
    }

    #[tokio::test]
    async fn test_bulk_does_not_block_keyed() {
        let executor_map = Data::new(Mutex::new(IndexMap::new()));
        let sender = Executor::start(10, 2, executor_map.clone()).await;
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let gate = Arc::new(Semaphore::new(0));

        sender.send(Box::new(MockCommand::bulk(40, &started).gated(&gate))).await.unwrap();
        sender.send(Box::new(MockCommand::keyed(41, 1, &started))).await.unwrap();

        wait_for_state(&executor_map, 41, COMPLETED).await;
        gate.add_permits(1);
        wait_for_state(&executor_map, 40, COMPLETED).await;
    }

    #[tokio::test]
    async fn test_dependency_waits_for_earlier_command() {
        let executor_map = Data::new(Mutex::new(IndexMap::new()));
        let sender = Executor::start(10, 4, executor_map.clone()).await;
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let gate = Arc::new(Semaphore::new(0));
        let (recipient, owner) = keys_on_different_lanes(4);

        // e.g. the recipient pointer is created, then the owner pointer is transferred to it
        sender.send(Box::new(MockCommand::keyed(50, recipient, &started).gated(&gate))).await.unwrap();
        sender.send(Box::new(MockCommand::keyed(51, owner, &started).depending_on(recipient))).await.unwrap();
        wait_for_state(&executor_map, 50, RUNNING).await;
        assert_stays_waiting(&executor_map, 51).await;

        gate.add_permits(1);
        wait_for_state(&executor_map, 51, COMPLETED).await;
        assert_eq!(*started.lock().unwrap(), vec![50, 51]);
    }

    #[tokio::test(start_paused = true)]
    async fn test_dependency_waits_as_long_as_it_takes() {
        let executor_map = Data::new(Mutex::new(IndexMap::new()));
        let sender = Executor::start(10, 4, executor_map.clone()).await;
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let gate = Arc::new(Semaphore::new(0));
        let (recipient, owner) = keys_on_different_lanes(4);

        sender.send(Box::new(MockCommand::keyed(52, recipient, &started).gated(&gate))).await.unwrap();
        sender.send(Box::new(MockCommand::keyed(53, owner, &started).depending_on(recipient))).await.unwrap();
        wait_for_state(&executor_map, 52, RUNNING).await;

        // e.g. the recipient's payment is followed up for over an hour
        sleep(Duration::from_secs(2 * 60 * 60)).await;
        assert_stays_waiting(&executor_map, 53).await;

        gate.add_permits(1);
        wait_for_state(&executor_map, 53, COMPLETED).await;
        assert_eq!(*started.lock().unwrap(), vec![52, 53]);
    }

    #[tokio::test]
    async fn test_dependency_is_released_if_the_command_panics() {
        let executor_map = Data::new(Mutex::new(IndexMap::new()));
        let sender = Executor::start(10, 4, executor_map.clone()).await;
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let gate = Arc::new(Semaphore::new(0));
        let (recipient, owner) = keys_on_different_lanes(4);

        sender.send(Box::new(MockCommand::keyed(54, recipient, &started).gated(&gate))).await.unwrap();
        sender.send(Box::new(MockCommand::keyed(55, owner, &started).depending_on(recipient))).await.unwrap();
        assert_stays_waiting(&executor_map, 55).await;

        gate.close(); // the running command panics
        wait_for_state(&executor_map, 55, COMPLETED).await;
    }

    #[tokio::test]
    async fn test_dependency_ignores_later_commands() {
        let executor_map = Data::new(Mutex::new(IndexMap::new()));
        let sender = Executor::start(10, 4, executor_map.clone()).await;
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let gate = Arc::new(Semaphore::new(0));
        let (recipient, owner) = keys_on_different_lanes(4);

        sender.send(Box::new(MockCommand::keyed(60, owner, &started).depending_on(recipient))).await.unwrap();
        // sent after the dependent command, so not waited for
        sender.send(Box::new(MockCommand::keyed(61, recipient, &started).gated(&gate))).await.unwrap();

        wait_for_state(&executor_map, 60, COMPLETED).await;
        gate.add_permits(1);
        wait_for_state(&executor_map, 61, COMPLETED).await;
    }

    #[tokio::test]
    async fn test_resumed_commands_run_before_new_ones_once_ready() {
        let executor_map = Data::new(Mutex::new(IndexMap::new()));
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let online = Arc::new(Semaphore::new(0));
        let resumed: Vec<Box<dyn Command>> = vec![Box::new(MockCommand::keyed(80, 1, &started)), Box::new(MockCommand::keyed(81, 1, &started))];
        let ready = online.clone();
        let sender = Executor::start_with(10, 4, executor_map.clone(), resumed, async move { ready.acquire().await.unwrap().forget() }).await;

        sender.send(Box::new(MockCommand::keyed(82, 1, &started))).await.unwrap();
        assert_stays_waiting(&executor_map, 80).await;
        assert!(started.lock().unwrap().is_empty());

        online.add_permits(1);
        wait_for_state(&executor_map, 82, COMPLETED).await;
        assert_eq!(*started.lock().unwrap(), vec![80, 81, 82]);
    }

    #[tokio::test]
    async fn test_execute_duplicate_after_failure_runs() {
        let executor_map = Data::new(Mutex::new(IndexMap::new()));
        let sender = Executor::start(10, 4, executor_map.clone()).await;

        let command1 = MockCommand::new(70, vec![70], vec![Err(CommandError::Unrecoverable("fail".to_string()))]);
        let command2 = MockCommand::new(71, vec![70], vec![Ok(())]); // Same hash as command1

        sender.send(Box::new(command1)).await.unwrap();
        wait_for_state(&executor_map, 70, FAILED).await;

        // the first attempt failed, so the same action is tried again rather than aborted
        sender.send(Box::new(command2)).await.unwrap();
        wait_for_state(&executor_map, 71, COMPLETED).await;
    }
}
