use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use actix_web::web::Data;
use indexmap::IndexMap;
use log::{debug, error, warn};
use tokio::sync::mpsc::{channel, Sender};
use tokio::sync::{watch, Mutex, OwnedSemaphorePermit, Semaphore};
use tokio::time::sleep;
use crate::client::command::Command;
use crate::client::command::command_details::{CommandDetails, CommandState};
use crate::client::command::command_details::CommandState::{ABORTED, COMPLETED, FAILED, RUNNING};
use crate::client::command::error::CommandError;
use crate::client::write_queue::waiting_writes::{QueuedWrite, WaitingWrite, WaitingWrites};

/// How many commands may be queued or running at once, for each slot of the command buffer. Writes
/// can wait for minutes, e.g. to fill a batch, without holding up those sent after them. Less than
/// the number of commands listed, so that those still waiting are not dropped from the list.
const UNFINISHED_PER_SLOT: usize = 64;

/// Runs each command in a task of its own, once nothing it has to wait for is left:
///
/// - commands sent before it with the same key, so their order is kept
/// - commands it depends on, or that store content it needs
/// - the network, if an earlier run left commands to resume
/// - enough chunks to fill a batch (see [`WaitingWrites`])
/// - for commands with a key (e.g. pointer writes), one of the command threads
///
/// Commands wait without taking up a thread, so one that waits only holds up those that need it.
/// With a single thread, every command shares a key, so they run one at a time.
pub struct Executor {}

/// An earlier command, as seen by those that wait for it.
#[derive(Clone)]
struct Earlier {
    action_hash: Vec<u8>,
    /// Whether the command succeeded, once it has finished. Closed without a value if it panicked.
    outcome: watch::Receiver<Option<bool>>,
}

impl Earlier {
    fn is_pending(&self) -> bool {
        self.outcome.borrow().is_none() && self.outcome.has_changed().is_ok()
    }

    fn has_succeeded(&self) -> bool {
        *self.outcome.borrow() == Some(true)
    }

    /// Waits until the command has finished, and returns whether it succeeded. Every command
    /// finishes in the end (following up an unclear payment has its own time limit), and only
    /// waits for those sent before it, so this cannot deadlock.
    async fn succeeded(mut self) -> bool {
        self.outcome.wait_for(Option::is_some).await.is_ok_and(|outcome| *outcome == Some(true))
    }
}

/// The commands sent for each key, or that store the content at an address: those that have not
/// finished, the last one that succeeded, and the last one.
struct Sent {
    by_key: HashMap<Vec<u8>, Vec<Earlier>>,
    /// How many keys to remember, before forgetting those with nothing left to finish.
    limit: usize,
}

impl Sent {
    fn get(&self, key: &Option<Vec<u8>>) -> Vec<Earlier> {
        key.as_ref().and_then(|key| self.by_key.get(key)).cloned().unwrap_or_default()
    }

    fn add(&mut self, key: Vec<u8>, command: Earlier) {
        if self.by_key.len() >= self.limit {
            self.by_key.retain(|_, commands| commands.iter().any(Earlier::is_pending));
        }
        let commands = self.by_key.entry(key).or_default();
        let last_success = commands.iter().rposition(Earlier::has_succeeded);
        let mut index = 0..;
        commands.retain(|command| index.next() == last_success || command.is_pending());
        commands.push(command);
    }
}

/// What a command has to wait for before it runs.
struct Prerequisites {
    /// Commands sent before it with the same key. It is skipped if it repeats the last one.
    same_key: Vec<Earlier>,
    depends_on: Vec<Earlier>,
    needs: Vec<Earlier>,
    ready: watch::Receiver<bool>,
    threads: Option<Arc<Semaphore>>,
}

/// What to do with a command once it need not wait any longer.
enum Next {
    /// Run it, holding a thread if it needs one.
    Run(Option<OwnedSemaphorePermit>),
    Skip,
    Fail(String),
}

impl Prerequisites {
    async fn wait(mut self, action_hash: Vec<u8>, waiting: &WaitingWrite) -> Next {
        let mut repeats = false;
        for earlier in self.same_key {
            // only a success makes an identical command redundant: one sent after a failure (e.g.
            // the same write tried again) still runs
            let is_same = earlier.action_hash == action_hash;
            repeats = earlier.succeeded().await && is_same;
        }
        if repeats {
            return Next::Skip;
        }
        for earlier in self.depends_on {
            earlier.succeeded().await;
        }
        // content sent more than once only has to be stored once. If it was not sent, it may still
        // be on the network, e.g. stored by someone else.
        let mut is_stored = self.needs.is_empty();
        for earlier in self.needs {
            is_stored |= earlier.succeeded().await;
        }
        if !is_stored {
            return Next::Fail("the content it points to was not stored: send that again first".to_string());
        }
        let _ = self.ready.wait_for(|ready| *ready).await;
        waiting.released().await;
        Next::Run(match self.threads {
            Some(threads) => Some(threads.acquire_owned().await.expect("command threads closed")),
            None => None,
        })
    }
}

impl Executor {
    /// Starts with commands saved by an earlier run. All commands are listed straight away, and run
    /// once `ready` completes. Those sent later follow the saved ones, so writes to a pointer keep
    /// their order.
    pub async fn start(buffer_size: usize, threads: usize, executor_map: Data<Mutex<IndexMap<u128, CommandDetails>>>, waiting_writes: Arc<WaitingWrites>,
                       resumed: Vec<Box<dyn Command>>, ready: impl Future<Output = ()> + Send + 'static) -> Sender<Box<dyn Command>> {
        let (ready_sender, ready_receiver) = watch::channel(resumed.is_empty());
        if !resumed.is_empty() {
            tokio::spawn(async move {
                ready.await;
                ready_sender.send_replace(true);
            });
        }
        for command in &resumed {
            executor_map.get_ref().lock().await.insert(command.id(), CommandDetails::new(command));
        }

        let unfinished = Arc::new(Semaphore::new(buffer_size.max(1) * UNFINISHED_PER_SLOT));
        let mut dispatcher = Dispatcher {
            executor_map: executor_map.clone(),
            buffer_size,
            is_single: threads <= 1,
            threads: Arc::new(Semaphore::new(threads.max(1))),
            sent: Sent { by_key: HashMap::new(), limit: buffer_size.max(1) * UNFINISHED_PER_SLOT * 4 },
            waiting_writes,
            ready: ready_receiver,
        };

        let (command_queue_sender, mut command_queue_receiver) = channel::<Box<dyn Command>>(buffer_size.max(1));
        tokio::spawn(async move {
            for command in resumed {
                dispatcher.dispatch(command, None);
            }
            loop {
                let slot = unfinished.clone().acquire_owned().await.expect("command slots closed");
                let Some(command) = command_queue_receiver.recv().await else { break };
                let command_details = CommandDetails::new(&command);
                debug!("command buffered: [{:?}]", command_details);
                executor_map.get_ref().lock().await.insert(command.id(), command_details);
                dispatcher.dispatch(command, Some(slot));
            }
        });

        command_queue_sender
    }
}

/// Starts a task for each command, in the order they were sent.
struct Dispatcher {
    executor_map: Data<Mutex<IndexMap<u128, CommandDetails>>>,
    buffer_size: usize,
    is_single: bool,
    threads: Arc<Semaphore>,
    sent: Sent,
    waiting_writes: Arc<WaitingWrites>,
    ready: watch::Receiver<bool>,
}

impl Dispatcher {
    fn dispatch(&mut self, command: Box<dyn Command>, slot: Option<OwnedSemaphorePermit>) {
        let action_hash = command.action_hash();
        let own_key = command.key();
        let key = if self.is_single { Some(vec![]) } else { own_key.clone() };
        let prerequisites = Prerequisites {
            same_key: self.sent.get(&key),
            depends_on: self.sent.get(&command.depends_on()),
            // one that is paid for was not paid for until its content was there, so just store it
            needs: if command.may_be_paid() { vec![] } else { self.sent.get(&command.needs()) },
            ready: self.ready.clone(),
            // in order with a single thread, so there is no need to wait for it
            threads: (key.is_some() && !self.is_single).then(|| self.threads.clone()),
        };
        let (outcome, receiver) = watch::channel(None);
        let earlier = Earlier { action_hash: action_hash.clone(), outcome: receiver };
        let keys: std::collections::HashSet<Vec<u8>> = [key, own_key, command.stores()].into_iter().flatten().collect();
        keys.into_iter().for_each(|key| self.sent.add(key, earlier.clone()));

        let waiting = self.waiting_writes.add(QueuedWrite {
            order: command.order(), chunks: command.chunk_count(), may_be_paid: command.may_be_paid(),
        });
        let (executor_map, buffer_size) = (self.executor_map.clone(), self.buffer_size);
        tokio::spawn(async move {
            let _slot = slot;
            let has_succeeded = Executor::run(command, action_hash, prerequisites, waiting, &executor_map, buffer_size).await;
            outcome.send_replace(Some(has_succeeded));
        });
    }
}

impl Executor {
    /// Runs a command once it need not wait any longer, and returns whether it succeeded.
    async fn run(command: Box<dyn Command>, action_hash: Vec<u8>, prerequisites: Prerequisites, waiting: WaitingWrite,
                 executor_map: &Data<Mutex<IndexMap<u128, CommandDetails>>>, buffer_size: usize) -> bool {
        let command_id = command.id();
        let next = tokio::select! {
            biased;
            _ = waiting.cleared() => None,
            next = prerequisites.wait(action_hash, &waiting) => Some(next),
        };
        // cannot be cleared from here on
        let was_cleared = !waiting.start();
        let (state, error) = match next {
            Some(_) | None if was_cleared => {
                let error = CommandError::Unrecoverable("cleared from the queue before it started".to_string());
                let _ = Self::finish(command, Err(error.clone())).await;
                (ABORTED, Some(error))
            }
            Some(Next::Skip) => {
                Self::finish(command, Ok(())).await.ok();
                (ABORTED, None)
            }
            Some(Next::Fail(reason)) => {
                error!("command [{}] cannot run: {}", command_id, reason);
                (FAILED, Self::finish(command, Err(CommandError::Unrecoverable(reason))).await.err())
            }
            Some(Next::Run(_thread)) => {
                Self::update_executor_map(executor_map, buffer_size, command_id, RUNNING, None).await;
                match Self::execute_with_retries(command).await {
                    Ok(()) => (COMPLETED, None),
                    Err(error) => (FAILED, Some(error)),
                }
            }
            None => unreachable!("only a cleared command stops waiting"),
        };
        // a repeat of a command that succeeded counts as a success
        let has_succeeded = state == COMPLETED || (state == ABORTED && !was_cleared);
        Self::update_executor_map(executor_map, buffer_size, command_id, state, error.map(|error| error.to_string())).await;
        has_succeeded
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
    use crate::client::write_queue::queue_store::next_order;

    #[derive(Clone)]
    struct MockCommand {
        id: u128,
        action_hash: Vec<u8>,
        results: Arc<Mutex<Vec<Result<(), CommandError>>>>,
        key: Option<Vec<u8>>,
        stores: Option<u8>,
        depends_on: Option<u8>,
        needs: Option<u8>,
        chunks: usize,
        order: u64,
        may_be_paid: bool,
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
                key: Some(action_hash.clone()),
                action_hash,
                results: Arc::new(Mutex::new(results)),
                stores: None,
                depends_on: None,
                needs: None,
                chunks: 0,
                order: 0,
                may_be_paid: false,
                gate: None,
                started: Arc::new(std::sync::Mutex::new(vec![])),
                finished: Arc::new(std::sync::Mutex::new(vec![])),
            }
        }

        fn keyed(id: u128, key: u8, started: &Arc<std::sync::Mutex<Vec<u128>>>) -> Self {
            let mut command = Self::new(id, vec![id as u8], vec![]);
            command.key = Some(vec![key]);
            command.started = started.clone();
            command
        }

        fn unordered(id: u128, started: &Arc<std::sync::Mutex<Vec<u128>>>) -> Self {
            let mut command = Self::new(id, vec![id as u8], vec![]);
            command.key = None;
            command.started = started.clone();
            command
        }

        fn gated(mut self, gate: &Arc<Semaphore>) -> Self {
            self.gate = Some(gate.clone());
            self
        }

        fn depending_on(mut self, key: u8) -> Self {
            self.depends_on = Some(key);
            self
        }

        fn storing(mut self, address: u8) -> Self {
            self.stores = Some(address);
            self
        }

        fn needing(mut self, address: u8) -> Self {
            self.needs = Some(address);
            self
        }

        fn failing(self) -> Self {
            self.results.try_lock().unwrap().push(Err(CommandError::Unrecoverable("fail".to_string())));
            self
        }

        /// A write that stores a number of chunks, queued now.
        fn with_chunks(mut self, chunks: usize) -> Self {
            self.chunks = chunks;
            self.order = next_order();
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

        fn key(&self) -> Option<Vec<u8>> {
            self.key.clone()
        }

        fn stores(&self) -> Option<Vec<u8>> {
            self.stores.map(|address| vec![address])
        }

        fn depends_on(&self) -> Option<Vec<u8>> {
            self.depends_on.map(|key| vec![key])
        }

        fn needs(&self) -> Option<Vec<u8>> {
            self.needs.map(|address| vec![address])
        }

        fn chunk_count(&self) -> usize {
            self.chunks
        }

        fn order(&self) -> u64 {
            self.order
        }

        fn may_be_paid(&self) -> bool {
            self.may_be_paid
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

    async fn start(buffer_size: usize, threads: usize, executor_map: &Data<Mutex<IndexMap<u128, CommandDetails>>>) -> Sender<Box<dyn Command>> {
        let waiting_writes = WaitingWrites::new(Duration::ZERO, 1);
        Executor::start(buffer_size, threads, executor_map.clone(), waiting_writes, vec![], async {}).await
    }

    type Started = Arc<std::sync::Mutex<Vec<u128>>>;

    /// An executor that holds chunks back for an hour, or until there are 4.
    async fn start_with_window() -> (Sender<Box<dyn Command>>, Arc<WaitingWrites>, Data<Mutex<IndexMap<u128, CommandDetails>>>, Started) {
        let executor_map = Data::new(Mutex::new(IndexMap::new()));
        let waiting_writes = WaitingWrites::new(Duration::from_secs(60 * 60), 4);
        let sender = Executor::start(10, 4, executor_map.clone(), waiting_writes.clone(), vec![], async {}).await;
        (sender, waiting_writes, executor_map, Started::default())
    }

    #[tokio::test]
    async fn test_commands_are_told_once_they_have_finished() {
        let executor_map = Data::new(Mutex::new(IndexMap::new()));
        let sender = start(10, 1, &executor_map).await;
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
        let sender = start(10, 2, &executor_map).await;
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
    async fn test_unordered_commands_do_not_hold_up_keyed_ones() {
        let executor_map = Data::new(Mutex::new(IndexMap::new()));
        let sender = start(10, 2, &executor_map).await;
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
    async fn test_unordered_commands_run_one_at_a_time_on_a_single_thread() {
        let executor_map = Data::new(Mutex::new(IndexMap::new()));
        let sender = start(10, 1, &executor_map).await;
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
        let sender = start(10, 1, &executor_map).await;

        let command = MockCommand::new(1, vec![1], vec![Ok(())]);
        sender.send(Box::new(command)).await.unwrap();

        wait_for_state(&executor_map, 1, COMPLETED).await;
    }

    #[tokio::test]
    async fn test_execute_failure_recoverable() {
        let executor_map = Data::new(Mutex::new(IndexMap::new()));
        let sender = start(10, 1, &executor_map).await;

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
        let sender = start(10, 1, &executor_map).await;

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
        let sender = start(10, 4, &executor_map).await;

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
        let sender = start(10, 4, &executor_map).await;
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
        let sender = start(10, 4, &executor_map).await;
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let gate = Arc::new(Semaphore::new(0));
        let (key_a, key_b) = (1, 2);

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
        let sender = start(10, 1, &executor_map).await;
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let gate = Arc::new(Semaphore::new(0));

        sender.send(Box::new(MockCommand::unordered(30, &started).gated(&gate))).await.unwrap();
        sender.send(Box::new(MockCommand::keyed(31, 1, &started))).await.unwrap();
        wait_for_state(&executor_map, 30, RUNNING).await;
        assert_stays_waiting(&executor_map, 31).await;

        gate.add_permits(1);
        wait_for_state(&executor_map, 31, COMPLETED).await;
        assert_eq!(*started.lock().unwrap(), vec![30, 31]);
    }

    #[tokio::test]
    async fn test_dependency_waits_for_earlier_command() {
        let executor_map = Data::new(Mutex::new(IndexMap::new()));
        let sender = start(10, 4, &executor_map).await;
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let gate = Arc::new(Semaphore::new(0));
        let (recipient, owner) = (1, 2);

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
        let sender = start(10, 4, &executor_map).await;
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let gate = Arc::new(Semaphore::new(0));
        let (recipient, owner) = (1, 2);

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
        let sender = start(10, 4, &executor_map).await;
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let gate = Arc::new(Semaphore::new(0));
        let (recipient, owner) = (1, 2);

        sender.send(Box::new(MockCommand::keyed(54, recipient, &started).gated(&gate))).await.unwrap();
        sender.send(Box::new(MockCommand::keyed(55, owner, &started).depending_on(recipient))).await.unwrap();
        assert_stays_waiting(&executor_map, 55).await;

        gate.close(); // the running command panics
        wait_for_state(&executor_map, 55, COMPLETED).await;
    }

    #[tokio::test]
    async fn test_dependency_ignores_later_commands() {
        let executor_map = Data::new(Mutex::new(IndexMap::new()));
        let sender = start(10, 4, &executor_map).await;
        let started = Arc::new(std::sync::Mutex::new(vec![]));
        let gate = Arc::new(Semaphore::new(0));
        let (recipient, owner) = (1, 2);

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
        let sender = Executor::start(10, 4, executor_map.clone(), WaitingWrites::new(Duration::ZERO, 1), resumed, async move { ready.acquire().await.unwrap().forget() }).await;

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
        let sender = start(10, 4, &executor_map).await;

        let command1 = MockCommand::new(70, vec![70], vec![Err(CommandError::Unrecoverable("fail".to_string()))]);
        let command2 = MockCommand::new(71, vec![70], vec![Ok(())]); // Same hash as command1

        sender.send(Box::new(command1)).await.unwrap();
        wait_for_state(&executor_map, 70, FAILED).await;

        // the first attempt failed, so the same action is tried again rather than aborted
        sender.send(Box::new(command2)).await.unwrap();
        wait_for_state(&executor_map, 71, COMPLETED).await;
    }

    #[tokio::test]
    async fn test_waiting_commands_do_not_take_up_threads() {
        let executor_map = Data::new(Mutex::new(IndexMap::new()));
        let sender = start(10, 2, &executor_map).await;
        let started = Started::default();
        let gate = Arc::new(Semaphore::new(0));

        // many pointers wait for content, and more writes wait behind the first
        sender.send(Box::new(MockCommand::unordered(100, &started).gated(&gate).storing(99))).await.unwrap();
        for id in 101..150 {
            sender.send(Box::new(MockCommand::keyed(id, (id % 40) as u8, &started).needing(99))).await.unwrap();
        }
        sender.send(Box::new(MockCommand::keyed(200, 60, &started))).await.unwrap();
        wait_for_state(&executor_map, 200, COMPLETED).await;
        assert_eq!(*started.lock().unwrap(), vec![100, 200]);

        gate.add_permits(1);
        wait_for_state(&executor_map, 149, COMPLETED).await;
    }

    #[tokio::test]
    async fn test_threads_limit_how_many_keyed_commands_run() {
        let executor_map = Data::new(Mutex::new(IndexMap::new()));
        let sender = start(10, 2, &executor_map).await;
        let started = Started::default();
        let gate = Arc::new(Semaphore::new(0));
        for id in 1..=3 {
            sender.send(Box::new(MockCommand::keyed(id, id as u8, &started).gated(&gate))).await.unwrap();
        }
        wait_for_state(&executor_map, 2, RUNNING).await;
        assert_stays_waiting(&executor_map, 3).await;
        gate.add_permits(3);
        wait_for_state(&executor_map, 3, COMPLETED).await;
    }

    #[tokio::test]
    async fn test_pointer_fails_if_its_content_was_not_stored() {
        let executor_map = Data::new(Mutex::new(IndexMap::new()));
        let sender = start(10, 4, &executor_map).await;
        let started = Started::default();
        let gate = Arc::new(Semaphore::new(0));

        sender.send(Box::new(MockCommand::unordered(1, &started).gated(&gate).storing(9).failing())).await.unwrap();
        sender.send(Box::new(MockCommand::keyed(2, 1, &started).needing(9))).await.unwrap();
        // the content is sent again, which is enough for pointers sent after that
        sender.send(Box::new(MockCommand::unordered(3, &started).gated(&gate).storing(9))).await.unwrap();
        sender.send(Box::new(MockCommand::keyed(4, 2, &started).needing(9))).await.unwrap();
        assert_stays_waiting(&executor_map, 2).await;

        gate.add_permits(2);
        wait_for_state(&executor_map, 2, FAILED).await;
        wait_for_state(&executor_map, 4, COMPLETED).await;
        assert!(!started.lock().unwrap().contains(&2));

        // once stored, it stays stored, even if sending it once more fails
        sender.send(Box::new(MockCommand::unordered(6, &started).storing(9).failing())).await.unwrap();
        wait_for_state(&executor_map, 6, FAILED).await;
        sender.send(Box::new(MockCommand::keyed(7, 4, &started).needing(9))).await.unwrap();
        wait_for_state(&executor_map, 7, COMPLETED).await;

        // content that was not sent may be on the network, e.g. stored by someone else
        sender.send(Box::new(MockCommand::keyed(5, 3, &started).needing(8))).await.unwrap();
        wait_for_state(&executor_map, 5, COMPLETED).await;
    }

    #[tokio::test]
    async fn test_pointer_sent_after_its_content_failed_fails_too() {
        let executor_map = Data::new(Mutex::new(IndexMap::new()));
        let sender = start(10, 4, &executor_map).await;
        let started = Started::default();
        sender.send(Box::new(MockCommand::unordered(1, &started).storing(9).failing())).await.unwrap();
        wait_for_state(&executor_map, 1, FAILED).await;
        sender.send(Box::new(MockCommand::keyed(2, 1, &started).needing(9))).await.unwrap();
        wait_for_state(&executor_map, 2, FAILED).await;

        // one that is already paid for is stored regardless, as its payment does not last
        let mut paid = MockCommand::keyed(3, 2, &started).needing(9);
        paid.may_be_paid = true;
        sender.send(Box::new(paid)).await.unwrap();
        wait_for_state(&executor_map, 3, COMPLETED).await;
        assert_eq!(*started.lock().unwrap(), vec![1, 3]);
    }

    #[tokio::test]
    async fn test_chunks_and_the_pointers_to_them_wait_for_a_full_batch() {
        let (sender, _writes, executor_map, started) = start_with_window().await;
        sender.send(Box::new(MockCommand::unordered(1, &started).with_chunks(1).storing(9))).await.unwrap();
        sender.send(Box::new(MockCommand::keyed(2, 1, &started).needing(9))).await.unwrap();
        sender.send(Box::new(MockCommand::unordered(3, &started).with_chunks(2))).await.unwrap();
        for id in 1..=3 {
            assert_stays_waiting(&executor_map, id).await;
        }
        sender.send(Box::new(MockCommand::unordered(4, &started).with_chunks(1))).await.unwrap();
        for id in 1..=4 {
            wait_for_state(&executor_map, id, COMPLETED).await;
        }
    }

    #[tokio::test]
    async fn test_flush_runs_what_is_held_back() {
        let (sender, writes, executor_map, started) = start_with_window().await;
        sender.send(Box::new(MockCommand::unordered(1, &started).with_chunks(1).storing(9))).await.unwrap();
        sender.send(Box::new(MockCommand::keyed(2, 1, &started).needing(9))).await.unwrap();
        assert_stays_waiting(&executor_map, 1).await;
        assert_eq!(writes.flush(), 1);
        wait_for_state(&executor_map, 2, COMPLETED).await;
    }

    #[tokio::test]
    async fn test_cleared_commands_never_run() {
        let (sender, writes, executor_map, started) = start_with_window().await;
        let gate = Arc::new(Semaphore::new(0));
        let finished = Arc::new(std::sync::Mutex::new(vec![]));
        let running = MockCommand::keyed(1, 1, &started).gated(&gate);
        let chunk = MockCommand::unordered(2, &started).with_chunks(1).storing(9);
        let pointer = MockCommand::keyed(3, 2, &started).needing(9);
        let behind = MockCommand::keyed(4, 1, &started);
        for mut command in [running, chunk, pointer, behind] {
            command.finished = finished.clone();
            sender.send(Box::new(command)).await.unwrap();
        }
        assert_stays_waiting(&executor_map, 4).await;

        assert_eq!(writes.clear(), 3);
        for id in 2..=4 {
            wait_for_state(&executor_map, id, ABORTED).await;
        }
        assert!(executor_map.lock().await.get(&2).unwrap().properties()["error"].contains("cleared"));
        // one sent afterwards still waits for the one that was running, not just for those cleared
        sender.send(Box::new(MockCommand::keyed(5, 1, &started))).await.unwrap();
        assert_stays_waiting(&executor_map, 5).await;

        gate.add_permits(1);
        wait_for_state(&executor_map, 5, COMPLETED).await;
        assert_eq!(*started.lock().unwrap(), vec![1, 5]);
        let mut finished = finished.lock().unwrap().clone();
        finished.sort();
        assert_eq!(finished, vec![(1, true), (2, false), (3, false), (4, false)], "each is told, so it is deleted from disk");
    }

    #[tokio::test]
    async fn test_saved_commands_can_be_cleared_while_offline() {
        let executor_map = Data::new(Mutex::new(IndexMap::new()));
        let started = Started::default();
        let writes = WaitingWrites::new(Duration::ZERO, 1);
        let resumed: Vec<Box<dyn Command>> = vec![Box::new(MockCommand::keyed(1, 1, &started))];
        let _sender = Executor::start(10, 4, executor_map.clone(), writes.clone(), resumed, std::future::pending()).await;
        assert_stays_waiting(&executor_map, 1).await;
        assert_eq!(writes.clear(), 1);
        wait_for_state(&executor_map, 1, ABORTED).await;
        assert!(started.lock().unwrap().is_empty());
    }
}
