use std::collections::{BTreeMap, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;
use std::time::Duration;
use log::{error, warn};
use tokio::sync::mpsc::{channel, Receiver};
use tokio::sync::{Notify, Semaphore};
use tokio::time::sleep;
use crate::client::command::{Command, CommandContext, CommandLane};
use crate::client::command::command_details::{now, CommandQueuePosition, CommandState, QueueType, Stage, MAX_ATTEMPTS};
use crate::client::command::command_details::CommandState::{ABORTED, COMPLETED, RUNNING};
use crate::client::command::error::CommandError;
use crate::client::command::queue::CommandQueue;
use crate::client::command::registry::CommandRegistry;
use crate::client::task_group::TaskGroup;

/// The most commands with different keys that a lane runs at once.
const KEYED_CONCURRENCY: usize = 16;

/// Runs commands on a number of lanes. With more than one lane, lane 0 is kept for bulk
/// commands (e.g. whole uploads), which run one at a time, so they do not hold up smaller writes.
/// The other lanes run commands with a key: those with the same key one at a time, in the order
/// they were sent, and those with different keys concurrently, so they can share a payment.
/// Unordered commands (e.g. chunks) run concurrently on a lane of their own, up to the buffer
/// size at once. With one lane, every command runs on it, one at a time.
pub struct Executor {}

/// One of the queues the executor runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueueInfo {
    pub position: CommandQueuePosition,
    pub capacity: usize,
}

struct QueuedCommand {
    sequence: u64,
    command: Box<dyn Command>,
    /// Held until the command has finished.
    pending: Option<PendingKey>,
}

/// Tracks the commands sent but not yet finished for each key, by sequence number, so a command
/// can wait for earlier ones.
#[derive(Debug, Default)]
pub(crate) struct PendingKeys {
    pending: std::sync::Mutex<HashMap<Vec<u8>, BTreeMap<u64, u128>>>,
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
/// panicked, so it is not listed as unfinished for good. If AntTP is stopping, it has not failed:
/// a saved command is resumed by the next start.
struct Unfinished {
    tasks: TaskGroup,
    registry: Arc<CommandRegistry>,
    command_id: Option<u128>,
    lane_name: &'static str,
}

impl Unfinished {
    fn new(tasks: &TaskGroup, registry: &Arc<CommandRegistry>, command_id: u128, lane_name: &'static str) -> Self {
        Self { tasks: tasks.clone(), registry: registry.clone(), command_id: Some(command_id), lane_name }
    }

    /// Records the command's final state, with the error if it failed; it is no longer failed on drop.
    fn finish(mut self, state: CommandState, error: Option<CommandError>) {
        if let Some(command_id) = self.command_id.take() {
            match error {
                Some(error) => self.registry.fail(command_id, &error),
                None => self.registry.set_state(command_id, state),
            }
        }
    }
}

impl Drop for Unfinished {
    fn drop(&mut self) {
        if let Some(command_id) = self.command_id.take() && !self.tasks.is_stopping() {
            error!("{} stopped before command [{}] finished", self.lane_name, command_id);
            self.registry.fail(command_id, &CommandError::Unrecoverable(format!("{} stopped before the command finished", self.lane_name)));
        }
    }
}

/// A lane's receiver. When the lane's task ends for any reason, e.g. a panic, the lane takes no
/// more commands and those still waiting in it are marked as failed, as they will never run, unless
/// AntTP is stopping (see [`Unfinished`]).
struct LaneReceiver {
    tasks: TaskGroup,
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
        if self.tasks.is_stopping() {
            return;
        }
        while let Ok(QueuedCommand { command, .. }) = self.receiver.try_recv() {
            error!("{} has stopped: dropping command [{}]", self.lane_name, command.id());
            self.registry.fail(command.id(), &CommandError::Unrecoverable(format!("{} has stopped", self.lane_name)));
        }
    }
}

impl PendingKeys {
    /// Marks the key of a keyed lane as pending. Other lanes have no key to wait for.
    fn add(self: &Arc<Self>, lane: &CommandLane, sequence: u64, command_id: u128) -> Option<PendingKey> {
        let CommandLane::Keyed(key) = lane else { return None };
        self.pending.lock().unwrap().entry(key.clone()).or_default().insert(sequence, command_id);
        Some(PendingKey { keys: self.clone(), key: key.clone(), sequence })
    }

    fn is_pending(&self, key: &[u8]) -> bool {
        self.pending.lock().unwrap().contains_key(key)
    }

    /// The IDs of the commands with `key` that were sent before `sequence` and are pending.
    pub(crate) fn earlier(&self, key: &[u8], sequence: u64) -> Vec<u128> {
        let pending = self.pending.lock().unwrap();
        pending.get(key).into_iter()
            .flat_map(|commands| commands.range(..sequence).map(|(_, command_id)| *command_id))
            .collect()
    }

    /// Waits until no command with `key` that was sent before `sequence` is pending,
    /// showing the command as blocked by them meanwhile. Only earlier commands are waited for, and
    /// every command finishes in the end (following up an unclear payment has its own time limit),
    /// so this cannot deadlock.
    pub(crate) async fn wait_for_earlier(&self, key: &[u8], sequence: u64, registry: &CommandRegistry, command_id: u128) {
        let mut shown = vec![];
        loop {
            let finished = self.finished.notified();
            tokio::pin!(finished);
            finished.as_mut().enable();
            let earlier = self.earlier(key, sequence);
            if earlier.is_empty() {
                return;
            }
            if earlier != shown {
                registry.update(command_id, |details| {
                    details.set_stage(Stage::Blocked);
                    details.set_blocked_by(earlier.clone());
                });
                shown = earlier;
            }
            finished.await;
        }
    }
}

impl Executor {
    pub fn start(buffer_size: usize, threads: usize, registry: Arc<CommandRegistry>) -> CommandQueue {
        Self::start_with(buffer_size, threads, registry, vec![], async {}, TaskGroup::default())
    }

    /// Starts with commands saved by an earlier run. They are listed straight away and run once
    /// `ready` completes. Commands sent meanwhile follow them, so writes to a pointer keep their order.
    /// Everything runs in `tasks`: stopping it stops every command where it is, and accepts no more.
    pub fn start_with(buffer_size: usize, threads: usize, registry: Arc<CommandRegistry>,
                      resumed: Vec<Box<dyn Command>>, ready: impl Future<Output = ()> + Send + 'static, tasks: TaskGroup) -> CommandQueue {
        let lane_count = threads.max(1);
        let pending_keys = Arc::new(PendingKeys::default());

        let mut lane_senders = Vec::with_capacity(lane_count);
        for lane_index in 0..lane_count {
            let (lane_sender, lane_receiver) = channel::<QueuedCommand>(buffer_size);
            lane_senders.push(lane_sender);
            if lane_index == 0 {
                tasks.spawn(Self::run_lane(tasks.clone(), lane_receiver, registry.clone(), pending_keys.clone()));
            } else {
                tasks.spawn(Self::run_keyed(tasks.clone(), lane_receiver, registry.clone(), pending_keys.clone()));
            }
        }

        let unordered_sender = if lane_count > 1 {
            let (unordered_sender, unordered_receiver) = channel::<QueuedCommand>(buffer_size);
            tasks.spawn(Self::run_unordered(tasks.clone(), unordered_receiver, registry.clone(), buffer_size));
            Some(unordered_sender)
        } else {
            None
        };

        // read the queue and pass each command to its lane. Commands are listed as they are accepted,
        // so they can be looked up while they wait for room here
        let (command_queue_sender, mut command_queue_receiver) = channel::<Box<dyn Command>>(buffer_size);
        for command in &resumed {
            registry.register(command.as_ref(), Self::queue_position(&command.lane(), lane_count), true);
        }
        let command_queue = CommandQueue::new(command_queue_sender, registry.clone(), lane_count);
        tasks.spawn(async move {
            let mut sequence = 0u64;
            if !resumed.is_empty() {
                ready.await;
                for command in &resumed {
                    registry.update(command.id(), |details| if details.stage() == Some(Stage::Offline) {
                        details.set_stage(Stage::Queued);
                    });
                }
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
                        registry.fail(command_id, &CommandError::Unrecoverable("unordered command lane has stopped".to_string()));
                    }
                    continue;
                }
                let lane_index = Self::lane_index(&lane, lane_count);
                let command_id = command.id();
                let pending = pending_keys.add(&lane, sequence, command_id);
                if lane_senders[lane_index].send(QueuedCommand { sequence, command, pending }).await.is_err() {
                    error!("command lane [{}] has stopped: dropping command [{}]", lane_index, command_id);
                    // listed as finished, or it would be kept as unfinished for good
                    registry.fail(command_id, &CommandError::Unrecoverable(format!("command lane [{}] has stopped", lane_index)));
                }
            }
        });

        command_queue
    }

    /// The queue a command on `lane` runs on. The same command always runs on the same queue.
    pub(crate) fn queue_position(lane: &CommandLane, lane_count: usize) -> CommandQueuePosition {
        let queue_type = match lane {
            _ if lane_count <= 1 => QueueType::Shared,
            CommandLane::Bulk => QueueType::Bulk,
            CommandLane::Keyed(_) => QueueType::Keyed,
            CommandLane::Unordered => QueueType::Unordered,
        };
        CommandQueuePosition { queue_type, lane: Self::lane_index(lane, lane_count.max(1)) as u32 }
    }

    /// Every queue an executor started with these settings runs, and how many commands can wait on
    /// each before later ones wait to be passed on.
    pub fn queues(buffer_size: usize, threads: usize) -> Vec<QueueInfo> {
        let queue = |queue_type, lane| QueueInfo { position: CommandQueuePosition { queue_type, lane }, capacity: buffer_size };
        if threads <= 1 {
            return vec![queue(QueueType::Shared, 0)];
        }
        let mut queues = vec![queue(QueueType::Bulk, 0)];
        queues.extend((1..threads as u32).map(|lane| queue(QueueType::Keyed, lane)));
        queues.push(queue(QueueType::Unordered, 0));
        queues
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
    async fn run_lane(tasks: TaskGroup, receiver: Receiver<QueuedCommand>, registry: Arc<CommandRegistry>, pending_keys: Arc<PendingKeys>) {
        const LANE_NAME: &str = "command lane";
        let mut receiver = LaneReceiver { tasks: tasks.clone(), receiver, registry: registry.clone(), lane_name: LANE_NAME };
        let mut last_hash = vec![];
        while let Some(QueuedCommand { sequence, command, pending: _pending }) = receiver.recv().await {
            let command_id = command.id();
            let unfinished = Unfinished::new(&tasks, &registry, command_id, LANE_NAME);
            let command_action_hash = command.action_hash();
            if last_hash == command_action_hash {
                Self::finish(command, Ok(())).await.ok();
                unfinished.finish(ABORTED, None);
            } else {

                registry.set_state(command_id, RUNNING);
                let ctx = CommandContext::new(registry.clone(), command_id).with_earlier(pending_keys.clone(), sequence);
                match Self::execute_with_retries(command, &ctx).await {
                    Ok(()) => {
                        unfinished.finish(COMPLETED, None);
                        // only a success makes an identical command redundant: one sent after
                        // a failure (e.g. the same write tried again) still runs
                        last_hash = command_action_hash;
                    }
                    Err(error) => {
                        unfinished.finish(CommandState::FAILED, Some(error));
                        last_hash = vec![];
                    }
                }
            }
        }
    }

    /// Runs commands with different keys concurrently, and those with the same key in order.
    async fn run_keyed(tasks: TaskGroup, receiver: Receiver<QueuedCommand>, registry: Arc<CommandRegistry>, pending_keys: Arc<PendingKeys>) {
        const LANE_NAME: &str = "keyed command lane";
        let mut receiver = LaneReceiver { tasks: tasks.clone(), receiver, registry: registry.clone(), lane_name: LANE_NAME };
        // commands are given permits in the order they were sent, and only wait for earlier ones, so
        // those that hold a permit while they wait cannot deadlock
        let permits = Arc::new(Semaphore::new(KEYED_CONCURRENCY));
        // the action of the last command to succeed, for the last key to finish and any still pending
        let last_hashes: Arc<std::sync::Mutex<HashMap<Vec<u8>, Vec<u8>>>> = Default::default();
        while let Some(QueuedCommand { sequence, command, pending }) = receiver.recv().await {
            let unfinished = Unfinished::new(&tasks, &registry, command.id(), LANE_NAME);
            let permit = permits.clone().acquire_owned().await.expect("keyed lane permits closed");
            let (registry, pending_keys, last_hashes) = (registry.clone(), pending_keys.clone(), last_hashes.clone());
            tasks.spawn(async move {
                let (_permit, pending) = (permit, pending);
                let command_id = command.id();
                let key = pending.as_ref().map(|pending| pending.key.clone()).unwrap_or_default();
                pending_keys.wait_for_earlier(&key, sequence, &registry, command_id).await;
                let action_hash = command.action_hash();
                if last_hashes.lock().unwrap().get(&key) == Some(&action_hash) {
                    Self::finish(command, Ok(())).await.ok();
                    unfinished.finish(ABORTED, None);
                    return;
                }

                registry.set_state(command_id, RUNNING);
                let ctx = CommandContext::new(registry.clone(), command_id).with_earlier(pending_keys.clone(), sequence);
                match Self::execute_with_retries(command, &ctx).await {
                    Ok(()) => {
                        unfinished.finish(COMPLETED, None);
                        let mut last_hashes = last_hashes.lock().unwrap();
                        last_hashes.retain(|key, _| pending_keys.is_pending(key));
                        last_hashes.insert(key, action_hash);
                    }
                    Err(error) => {
                        unfinished.finish(CommandState::FAILED, Some(error));
                        last_hashes.lock().unwrap().remove(&key);
                    }
                }
            });
        }
    }

    /// Runs unordered commands concurrently, up to `buffer_size` at once, each with its own
    /// retries, so commands that batch their work (e.g. chunk uploads) can be gathered.
    async fn run_unordered(tasks: TaskGroup, receiver: Receiver<QueuedCommand>, registry: Arc<CommandRegistry>, buffer_size: usize) {
        const LANE_NAME: &str = "unordered command lane";
        let mut receiver = LaneReceiver { tasks: tasks.clone(), receiver, registry: registry.clone(), lane_name: LANE_NAME };
        let permits = Arc::new(Semaphore::new(buffer_size.max(1)));
        while let Some(QueuedCommand { command, .. }) = receiver.recv().await {
            // taken before waiting for a permit, so the command is failed if the lane stops meanwhile
            let unfinished = Unfinished::new(&tasks, &registry, command.id(), LANE_NAME);
            let permit = permits.clone().acquire_owned().await.expect("unordered lane permits closed");
            let registry = registry.clone();
            tasks.spawn(async move {
                let _permit = permit;
                let ctx = CommandContext::new(registry.clone(), command.id());
                registry.set_state(command.id(), RUNNING);
                match Self::execute_with_retries(command, &ctx).await {
                    Ok(()) => unfinished.finish(COMPLETED, None),
                    Err(error) => unfinished.finish(CommandState::FAILED, Some(error)),
                }
            });
        }
    }

    // takes the command by value: a borrow held across an await would need `Command: Sync`
    /// Runs the command, retrying recoverable errors, up to [`MAX_ATTEMPTS`] times in all. Returns the
    /// last error if it failed.
    async fn execute_with_retries(command: Box<dyn Command>, ctx: &CommandContext) -> Result<(), CommandError> {
        let registry = ctx.registry();
        let mut attempt = 1;
        loop {
            registry.update(command.id(), |details| details.start_attempt(attempt));
            match command.execute(ctx).await {
                Ok(_) => return Self::finish(command, Ok(())).await,
                Err(error) => {
                    match error {
                        CommandError::Unrecoverable(_) | CommandError::Unresolved(_) => {
                            error!("failed to execute command [{}] with single attempt (skipping): [{:?}]", command.id(), error);
                            return Self::finish(command, Err(error)).await;
                        },
                        CommandError::Recoverable(_) => {
                            if attempt < MAX_ATTEMPTS {
                                warn!("failed to execute command [{}] on attempt [{}] (retrying): [{:?}]", command.id(), attempt, error);
                                let backoff = Duration::from_secs(u64::from(attempt * attempt));
                                registry.update(command.id(), |details| details.set_retrying(&error, now() + backoff.as_millis() as u64));
                                sleep(backoff).await;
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

    /// Tells the command its final outcome, then passes the outcome on. If the command failed but may
    /// have been paid for, the error is made unresolved, so that it is not taken as safe to send again.
    async fn finish(command: Box<dyn Command>, result: Result<(), CommandError>) -> Result<(), CommandError> {
        tokio::task::spawn_blocking(move || {
            let result = result.map_err(|error| match error {
                CommandError::Recoverable(reason) | CommandError::Unrecoverable(reason) if command.may_be_paid() => CommandError::Unresolved(reason),
                error => error,
            });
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
    use crate::client::command::command_details::{CommandState, ErrorKind};
    use crate::client::command::command_details::CommandState::FAILED;
    use crate::client::command::Command;
    use crate::client::command::error::CommandError;

    #[derive(Clone)]
    struct MockCommand {
        id: u128,
        action_hash: Vec<u8>,
        results: Arc<Mutex<Vec<Result<(), CommandError>>>>,
        lane: Option<CommandLane>,
        // when set, execute first waits for the earlier commands with this key
        waits_for: Option<u8>,
        // when set, execute waits for a permit, so a test can hold the command running
        gate: Option<Arc<Semaphore>>,
        // ids of executed commands, in the order they started
        started: Arc<std::sync::Mutex<Vec<u128>>>,
        // ids of commands told they have finished, and whether they succeeded
        finished: Arc<std::sync::Mutex<Vec<(u128, bool)>>>,
        // when set, execute panics, as a bug in a command might
        panics: bool,
        may_be_paid: bool,
    }

    impl MockCommand {
        fn new(id: u128, action_hash: Vec<u8>, results: Vec<Result<(), CommandError>>) -> Self {
            Self {
                id,
                action_hash,
                results: Arc::new(Mutex::new(results)),
                lane: None,
                waits_for: None,
                gate: None,
                started: Arc::new(std::sync::Mutex::new(vec![])),
                finished: Arc::new(std::sync::Mutex::new(vec![])),
                panics: false,
                may_be_paid: false,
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

        fn waiting_for(mut self, key: u8) -> Self {
            self.waits_for = Some(key);
            self
        }
    }

    #[async_trait]
    impl Command for MockCommand {
        async fn execute(&self, ctx: &CommandContext) -> Result<(), CommandError> {
            if let Some(key) = self.waits_for {
                ctx.wait_for_earlier(&[key]).await;
                ctx.stage(Stage::Executing);
            }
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

        fn may_be_paid(&self) -> bool {
            self.may_be_paid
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

    async fn wait_for_stage(registry: &CommandRegistry, command_id: u128, expected_stage: Stage) {
        for _ in 0..100 {
            if registry.get(command_id).is_some_and(|details| details.stage() == Some(expected_stage)) {
                return;
            }
            sleep(Duration::from_millis(100)).await;
        }
        panic!("Timed out waiting for command {} to reach stage {:?}", command_id, expected_stage);
    }

    fn error_of(registry: &CommandRegistry, command_id: u128) -> (ErrorKind, String) {
        let error = registry.get(command_id).unwrap().error().cloned().unwrap();
        (error.kind, error.message)
    }

    async fn assert_stays_waiting(registry: &CommandRegistry, command_id: u128) {
        sleep(Duration::from_millis(300)).await;
        assert_eq!(registry.get(command_id).unwrap().state(), &CommandState::WAITING);
    }

    async fn assert_stays_blocked(registry: &CommandRegistry, command_id: u128) {
        sleep(Duration::from_millis(300)).await;
        assert_eq!(registry.get(command_id).unwrap().stage(), Some(Stage::Blocked));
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
        assert_eq!(error_of(&registry, 1), (ErrorKind::Unrecoverable, "command lane stopped before the command finished".to_string()));
        assert_eq!(error_of(&registry, 3), (ErrorKind::Unrecoverable, "command lane has stopped".to_string()));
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
        assert_eq!(error_of(&registry, 3), (ErrorKind::Unrecoverable, "fail".to_string()));
        assert_eq!((details.attempt(), details.stage()), (1, None));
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
        assert_eq!(registry.get(4).unwrap().stage(), None);

        sender.send(Box::new(command2)).await.unwrap();
        // Second should be aborted because hash matches last executed
        wait_for_state(&registry, 5, ABORTED).await;
        assert_eq!(registry.get(5).unwrap().stage(), Some(Stage::Duplicate));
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
    async fn test_different_keys_on_the_same_lane_run_concurrently() {
        let registry = Arc::new(CommandRegistry::new(1000));
        // only one lane takes commands with a key
        let sender = Executor::start(10, 2, registry.clone());
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let gate = Arc::new(Semaphore::new(0));

        sender.send(Box::new(MockCommand::keyed(22, 1, &started).gated(&gate))).await.unwrap();
        sender.send(Box::new(MockCommand::keyed(23, 1, &started))).await.unwrap();
        sender.send(Box::new(MockCommand::keyed(24, 2, &started))).await.unwrap();
        wait_for_state(&registry, 24, COMPLETED).await;
        // the one with the same key still waits
        assert_stays_waiting(&registry, 23).await;
        assert_eq!(registry.get(23).unwrap().blocked_by(), [22]);
        gate.add_permits(1);
        wait_for_state(&registry, 23, COMPLETED).await;
    }

    #[tokio::test(start_paused = true)]
    async fn test_command_can_wait_until_an_earlier_one_is_paying() {
        let registry = Arc::new(CommandRegistry::new(1000));
        let keys = Arc::new(PendingKeys::default());
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let position = CommandQueuePosition { queue_type: QueueType::Keyed, lane: 1 };
        registry.register(&MockCommand::keyed(1, 1, &started), position, false);
        registry.set_state(1, RUNNING);
        let earlier_ctx = CommandContext::new(registry.clone(), 1);
        let earlier = keys.add(&CommandLane::Keyed(vec![1]), 1, 1);
        let ctx = CommandContext::new(registry.clone(), 2).with_earlier(keys.clone(), 2);

        // an unclear payment may turn out not to have been made
        for stage in [Stage::Quoting, Stage::Retrying, Stage::CheckingPayment] {
            earlier_ctx.stage(stage);
            assert!(tokio::time::timeout(Duration::from_secs(60 * 60), ctx.wait_until_paying(&[1])).await.is_err(), "{:?}", stage);
        }
        for stage in [Stage::Paying, Stage::Storing] {
            earlier_ctx.stage(stage);
            assert!(ctx.wait_until_paying(&[1]).await);
        }
        // it fails before it pays
        earlier_ctx.stage(Stage::Quoting);
        let (is_paying, _) = tokio::join!(ctx.wait_until_paying(&[1]), async {
            sleep(Duration::from_secs(60)).await;
            drop(earlier);
        });
        assert!(!is_paying);
        // later ones don't count
        let _later = keys.add(&CommandLane::Keyed(vec![3]), 3, 3);
        assert!(!ctx.wait_until_paying(&[3]).await);
    }

    #[tokio::test]
    async fn test_duplicate_is_skipped_although_another_key_finished_in_between() {
        let registry = Arc::new(CommandRegistry::new(1000));
        let sender = Executor::start(10, 2, registry.clone());
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let (first_gate, other_gate) = (Arc::new(Semaphore::new(0)), Arc::new(Semaphore::new(0)));
        let duplicate = |id| {
            let mut command = MockCommand::keyed(id, 1, &started);
            command.action_hash = vec![9];
            command
        };
        sender.send(Box::new(duplicate(25).gated(&first_gate))).await.unwrap();
        sender.send(Box::new(duplicate(26))).await.unwrap();
        sender.send(Box::new(MockCommand::keyed(27, 2, &started).gated(&other_gate))).await.unwrap();
        other_gate.add_permits(1);
        wait_for_state(&registry, 27, COMPLETED).await;
        first_gate.add_permits(1);
        wait_for_state(&registry, 26, ABORTED).await;
        assert_eq!(*started.lock().unwrap().iter().filter(|id| **id == 26).collect::<Vec<_>>(), Vec::<&u128>::new());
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
        sender.send(Box::new(MockCommand::keyed(51, owner, &started).waiting_for(recipient))).await.unwrap();
        wait_for_state(&registry, 50, RUNNING).await;
        assert_stays_blocked(&registry, 51).await;
        let blocked = registry.get(51).unwrap();
        assert_eq!((blocked.stage(), blocked.blocked_by()), (Some(Stage::Blocked), &[50][..]));

        gate.add_permits(1);
        wait_for_state(&registry, 51, COMPLETED).await;
        assert!(registry.get(51).unwrap().blocked_by().is_empty());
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
        sender.send(Box::new(MockCommand::keyed(53, owner, &started).waiting_for(recipient))).await.unwrap();
        wait_for_state(&registry, 52, RUNNING).await;

        // e.g. the recipient's payment is followed up for over an hour
        sleep(Duration::from_secs(2 * 60 * 60)).await;
        assert_stays_blocked(&registry, 53).await;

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
        sender.send(Box::new(MockCommand::keyed(55, owner, &started).waiting_for(recipient))).await.unwrap();
        assert_stays_blocked(&registry, 55).await;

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

        sender.send(Box::new(MockCommand::keyed(60, owner, &started).waiting_for(recipient))).await.unwrap();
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
        let sender = Executor::start_with(10, 4, registry.clone(), resumed, async move { ready.acquire().await.unwrap().forget() }, TaskGroup::default());

        // listed straight away, although they cannot run yet
        let restored = registry.get(81).unwrap();
        assert!(restored.restored());
        assert_eq!(restored.stage(), Some(Stage::Offline));
        sender.send(Box::new(MockCommand::keyed(82, 1, &started))).await.unwrap();
        assert_stays_waiting(&registry, 80).await;
        let new = registry.get(82).unwrap();
        assert!(!new.restored());
        assert_eq!(new.stage(), Some(Stage::Queued));
        assert!(started.lock().unwrap().is_empty());

        online.add_permits(1);
        wait_for_state(&registry, 82, COMPLETED).await;
        assert!(registry.get(80).unwrap().restored());
        assert_eq!(*started.lock().unwrap(), vec![80, 81, 82]);
    }

    #[tokio::test]
    async fn test_stopped_commands_are_not_finished_or_failed() {
        for lane_count in [1, 4] {
            let registry = Arc::new(CommandRegistry::new(1000));
            let tasks = TaskGroup::default();
            let sender = Executor::start_with(10, lane_count, registry.clone(), vec![], async {}, tasks.clone());
            let started = Arc::new(std::sync::Mutex::new(vec![]));
            let gate = Arc::new(Semaphore::new(0));
            let commands = [
                MockCommand::keyed(90, 1, &started).gated(&gate), MockCommand::keyed(91, 1, &started),
                MockCommand::bulk(92, &started).gated(&gate), MockCommand::bulk(93, &started),
                MockCommand::unordered(94, &started).gated(&gate),
            ];
            let finished: Vec<_> = commands.iter().map(|command| command.finished.clone()).collect();
            for command in commands {
                sender.send(Box::new(command)).await.unwrap();
            }
            wait_for_state(&registry, 90, RUNNING).await;

            tasks.stop().await;
            gate.add_permits(10);
            sleep(Duration::from_millis(100)).await;
            // told of no outcome, so a saved command stays on disk to be resumed
            assert!(finished.iter().all(|finished| finished.lock().unwrap().is_empty()));
            assert!((90..=94).all(|id| registry.get(id).unwrap().state() != &FAILED));
            assert!(sender.send(Box::new(MockCommand::keyed(95, 1, &started))).await.is_err());
        }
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

    #[test]
    fn test_queue_position() {
        let keyed = Executor::queue_position(&CommandLane::Keyed(vec![1, 2, 3]), 4);
        assert_eq!(keyed.queue_type, QueueType::Keyed);
        assert_eq!(keyed.lane as usize, Executor::lane_index(&CommandLane::Keyed(vec![1, 2, 3]), 4));
        assert_eq!(Executor::queue_position(&CommandLane::Keyed(vec![1, 2, 3]), 4), keyed);
        assert_eq!(Executor::queue_position(&CommandLane::Bulk, 4), CommandQueuePosition { queue_type: QueueType::Bulk, lane: 0 });
        assert_eq!(Executor::queue_position(&CommandLane::Unordered, 4), CommandQueuePosition { queue_type: QueueType::Unordered, lane: 0 });
        for lane in [CommandLane::Bulk, CommandLane::Keyed(vec![1]), CommandLane::Unordered] {
            assert_eq!(Executor::queue_position(&lane, 1), CommandQueuePosition { queue_type: QueueType::Shared, lane: 0 });
        }
    }

    #[test]
    fn test_every_command_runs_on_a_listed_queue() {
        for threads in [0, 1, 2, 4] {
            let queues: Vec<_> = Executor::queues(10, threads).iter().map(|queue| queue.position).collect();
            let keyed = (0..=u8::MAX).map(|key| CommandLane::Keyed(vec![key]));
            let used: Vec<_> = keyed.chain([CommandLane::Bulk, CommandLane::Unordered])
                .map(|lane| Executor::queue_position(&lane, threads)).collect();
            assert!(used.iter().all(|queue| queues.contains(queue)), "{} threads", threads);
            assert!(queues.iter().all(|queue| used.contains(queue)), "{} threads", threads);
        }
        assert_eq!(Executor::queues(10, 4).len(), 5);
        assert_eq!(Executor::queues(10, 1)[0].capacity, 10);
    }

    #[tokio::test]
    async fn test_commands_are_queued_then_executing() {
        let registry = Arc::new(CommandRegistry::new(1000));
        let sender = Executor::start(10, 1, registry.clone());
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let gate = Arc::new(Semaphore::new(0));
        sender.send(Box::new(MockCommand::bulk(1, &started).gated(&gate))).await.unwrap();
        sender.send(Box::new(MockCommand::bulk(2, &started))).await.unwrap();
        wait_for_state(&registry, 1, RUNNING).await;
        let running = registry.get(1).unwrap();
        assert_eq!((running.stage(), running.attempt(), running.max_attempts()), (Some(Stage::Executing), 1, 6));
        assert_eq!(registry.get(2).unwrap().stage(), Some(Stage::Queued));
        assert_eq!(registry.get(2).unwrap().attempt(), 0);
        gate.add_permits(1);
        wait_for_state(&registry, 2, COMPLETED).await;
    }

    #[tokio::test(start_paused = true)]
    async fn test_retries_show_their_progress_and_error() {
        let registry = Arc::new(CommandRegistry::new(1000));
        let sender = Executor::start(10, 1, registry.clone());
        let results = vec![Ok(()), Err(CommandError::Recoverable("fail 2".to_string())), Err(CommandError::Recoverable("fail 1".to_string()))];
        sender.send(Box::new(MockCommand::new(1, vec![1], results))).await.unwrap();

        wait_for_stage(&registry, 1, Stage::Retrying).await;
        let retrying = registry.get(1).unwrap();
        assert_eq!(retrying.attempt(), 1);
        assert_eq!(error_of(&registry, 1), (ErrorKind::Recoverable, "fail 1".to_string()));
        // waits 1 second after the first attempt
        let next_attempt_at = retrying.next_attempt_at().unwrap();
        assert!(next_attempt_at > retrying.error().unwrap().at && next_attempt_at <= retrying.error().unwrap().at + 1_000);

        wait_for_state(&registry, 1, COMPLETED).await;
        let completed = registry.get(1).unwrap();
        assert_eq!(completed.attempt(), 3);
        assert!(completed.error().is_none() && completed.next_attempt_at().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn test_recoverable_error_fails_after_the_last_attempt() {
        let registry = Arc::new(CommandRegistry::new(1000));
        let sender = Executor::start(10, 1, registry.clone());
        let results = (0..MAX_ATTEMPTS).map(|_| Err(CommandError::Recoverable("down".to_string()))).collect();
        sender.send(Box::new(MockCommand::new(1, vec![1], results))).await.unwrap();
        // waits 1 + 4 + 9 + 16 + 25 seconds between attempts
        sleep(Duration::from_secs(55)).await;
        wait_for_state(&registry, 1, FAILED).await;
        let failed = registry.get(1).unwrap();
        assert_eq!((failed.attempt(), failed.stage(), failed.next_attempt_at()), (MAX_ATTEMPTS, None, None));
        assert_eq!(error_of(&registry, 1), (ErrorKind::Recoverable, "down".to_string()));
    }

    #[tokio::test(start_paused = true)]
    async fn test_paid_command_is_unresolved_when_it_fails() {
        let registry = Arc::new(CommandRegistry::new(1000));
        let sender = Executor::start(10, 1, registry.clone());
        let out_of_attempts = (0..MAX_ATTEMPTS).map(|_| Err(CommandError::Recoverable("down".to_string()))).collect();
        let refused = vec![Err(CommandError::Unrecoverable("down".to_string()))];
        for (id, results) in [(1, out_of_attempts), (2, refused)] {
            let mut command = MockCommand::new(id, vec![id as u8], results);
            command.may_be_paid = true;
            sender.send(Box::new(command)).await.unwrap();
        }
        // waits 1 + 4 + 9 + 16 + 25 seconds between attempts
        sleep(Duration::from_secs(55)).await;
        for id in [1, 2] {
            wait_for_state(&registry, id, FAILED).await;
            assert_eq!(error_of(&registry, id), (ErrorKind::Unresolved, "down".to_string()));
        }
    }

    #[tokio::test]
    async fn test_unresolved_error_keeps_its_kind() {
        let registry = Arc::new(CommandRegistry::new(1000));
        let sender = Executor::start(10, 1, registry.clone());
        sender.send(Box::new(MockCommand::new(1, vec![1], vec![Err(CommandError::Unresolved("paid for".to_string()))]))).await.unwrap();
        wait_for_state(&registry, 1, FAILED).await;
        assert_eq!(error_of(&registry, 1), (ErrorKind::Unresolved, "paid for".to_string()));
        assert_eq!(registry.get(1).unwrap().attempt(), 1);
    }

    #[tokio::test]
    async fn test_blocked_by_lists_each_earlier_command_until_it_finishes() {
        let registry = Arc::new(CommandRegistry::new(1000));
        let sender = Executor::start(10, 4, registry.clone());
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let first_gate = Arc::new(Semaphore::new(0));
        let second_gate = Arc::new(Semaphore::new(0));
        let (recipient, owner) = keys_on_different_lanes(4);

        sender.send(Box::new(MockCommand::keyed(1, recipient, &started).gated(&first_gate))).await.unwrap();
        sender.send(Box::new(MockCommand::keyed(2, recipient, &started).gated(&second_gate))).await.unwrap();
        sender.send(Box::new(MockCommand::keyed(3, owner, &started).waiting_for(recipient))).await.unwrap();
        wait_for_stage(&registry, 3, Stage::Blocked).await;
        assert_eq!(registry.get(3).unwrap().blocked_by(), [1, 2]);

        first_gate.add_permits(1);
        wait_for_state(&registry, 1, COMPLETED).await;
        for _ in 0..100 {
            if registry.get(3).unwrap().blocked_by() == [2] {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(registry.get(3).unwrap().blocked_by(), [2]);
        assert_eq!(registry.get(3).unwrap().stage(), Some(Stage::Blocked));

        second_gate.add_permits(1);
        wait_for_state(&registry, 3, COMPLETED).await;
        assert!(registry.get(3).unwrap().blocked_by().is_empty());
    }
}
