use std::sync::Arc;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use crate::client::command::command_details::{CommandDetails, CommandErrorDetails, CommandPayload, CommandProgress, CommandQueuePosition, CommandState, QueueType, Stage};
use crate::client::command::executor::QueueInfo;
use crate::client::command::query::CommandQuery;
use crate::client::command::registry::CommandRegistry;
use crate::error::command_query_error::CommandQueryError;

/// A command, and what has happened to it. Times are in milliseconds since the Unix epoch.
#[derive(ToSchema, Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Command {
    /// A string, as it is too large for a JavaScript number.
    pub id: String,
    pub name: String,
    pub state: CommandState,
    /// What the command is doing, in more detail than its state. None once it is completed or failed.
    pub stage: Option<Stage>,
    pub queue: CommandQueuePosition,
    /// The IDs of the commands it is waiting for.
    pub blocked_by: Vec<String>,
    /// The attempt it is on, from 1. 0 until it runs.
    pub attempt: u32,
    pub max_attempts: u32,
    /// When it will be tried again, while it is retrying.
    pub next_attempt_at: Option<u64>,
    /// Why it failed, or why it is retrying.
    pub error: Option<CommandErrorDetails>,
    /// Whether it was resumed from disk after a restart.
    pub restored: bool,
    pub payload: CommandPayload,
    pub progress: Option<CommandProgress>,
    /// The payment batches its chunks were paid in, oldest first. Empty until a payment is confirmed.
    pub batch_ids: Vec<String>,
    pub waiting_at: u64,
    pub running_at: Option<u64>,
    pub terminated_at: Option<u64>,
    /// When anything about it last changed.
    pub updated_at: u64,
}

impl From<&CommandDetails> for Command {
    fn from(details: &CommandDetails) -> Self {
        Self {
            id: details.id().to_string(),
            name: details.name().clone(),
            state: *details.state(),
            stage: details.stage(),
            queue: *details.queue(),
            blocked_by: details.blocked_by().iter().map(u128::to_string).collect(),
            attempt: details.attempt(),
            max_attempts: details.max_attempts(),
            next_attempt_at: details.next_attempt_at(),
            error: details.error().cloned(),
            restored: details.restored(),
            payload: details.payload().clone(),
            progress: details.progress(),
            batch_ids: details.batch_ids().to_vec(),
            waiting_at: details.waiting_at(),
            running_at: details.running_at(),
            terminated_at: details.terminated_at(),
            updated_at: details.updated_at(),
        }
    }
}

/// A page of commands.
#[derive(ToSchema, Serialize, Deserialize, Debug, Clone)]
pub struct CommandList {
    pub items: Vec<Command>,
    /// How many commands match the filters, across all pages.
    pub total: usize,
    /// The limit used, which is lower than the one asked for if that was over the maximum.
    pub limit: usize,
    pub offset: usize,
}

/// A command at the front of its queue.
#[derive(ToSchema, Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct CurrentCommand {
    pub id: String,
    pub name: String,
    pub stage: Option<Stage>,
    /// The IDs of the commands it is waiting for.
    pub blocked_by: Vec<String>,
}

/// A queue, and the commands on it.
#[derive(ToSchema, Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Queue {
    #[serde(rename = "type")]
    pub queue_type: QueueType,
    pub lane: u32,
    /// How many commands can wait on the queue itself. Later ones are accepted while there is room
    /// in the buffer that all the queues share, so more can be waiting.
    pub capacity: usize,
    /// How many commands are waiting for their turn.
    pub waiting: usize,
    /// The commands that are running, or blocked at the front of the queue.
    pub current: Vec<CurrentCommand>,
}

#[derive(ToSchema, Serialize, Deserialize, Debug, Clone)]
pub struct QueueList {
    pub items: Vec<Queue>,
}

#[derive(Debug)]
pub struct CommandService {
    registry: Arc<CommandRegistry>,
    queues: Vec<QueueInfo>,
}

impl CommandService {
    /// `queues` are those run by the executor.
    pub fn new(registry: Arc<CommandRegistry>, queues: Vec<QueueInfo>) -> Self {
        Self { registry, queues }
    }

    pub fn get_commands(&self, query: &CommandQuery) -> CommandList {
        let (commands, total) = self.registry.query(query);
        CommandList { items: commands.iter().map(Command::from).collect(), total, limit: query.effective_limit(), offset: query.offset }
    }

    pub fn get_command(&self, id: &str) -> Result<Command, CommandQueryError> {
        let command_id = id.parse().map_err(|_| CommandQueryError::BadRequest(format!("[{}] is not a command ID", id)))?;
        self.registry.get(command_id).as_ref().map(Command::from).ok_or_else(|| CommandQueryError::NotFound(id.to_string()))
    }

    /// Every queue, including empty ones.
    pub fn get_queues(&self) -> QueueList {
        // counted from the listed commands, as those accepted but not passed on to their queue yet,
        // and those blocked at the front of it, are not on the queue itself
        let unfinished = self.registry.unfinished();
        let items = self.queues.iter().map(|queue| {
            let (current, waiting): (Vec<_>, Vec<_>) = unfinished.iter()
                .filter(|details| *details.queue() == queue.position)
                .partition(|details| *details.state() == CommandState::RUNNING || details.stage() == Some(Stage::Blocked));
            Queue {
                queue_type: queue.position.queue_type,
                lane: queue.position.lane,
                capacity: queue.capacity,
                waiting: waiting.len(),
                current: current.into_iter().map(|details| CurrentCommand {
                    id: details.id().to_string(),
                    name: details.name().clone(),
                    stage: details.stage(),
                    blocked_by: details.blocked_by().iter().map(u128::to_string).collect(),
                }).collect(),
            }
        }).collect();
        QueueList { items }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use crate::client::command::{Command as ClientCommand, CommandContext};
    use crate::client::command::command_details::ErrorKind;
    use crate::client::command::error::CommandError;
    use crate::client::command::executor::Executor;
    use crate::client::command::query::SortOrder;

    struct TestCommand(u128);

    #[async_trait]
    impl ClientCommand for TestCommand {
        async fn execute(&self, _: &CommandContext) -> Result<(), CommandError> { Ok(()) }
        fn action_hash(&self) -> Vec<u8> { vec![] }
        fn id(&self) -> u128 { self.0 }
        fn name(&self) -> String { "TestCommand".to_string() }
        fn payload(&self) -> CommandPayload {
            CommandPayload { address: Some("abc".to_string()), chunks: Some(4), ..Default::default() }
        }
    }

    #[test]
    fn test_get_commands_lists_every_state() {
        let registry = Arc::new(CommandRegistry::new(10));
        let queue = CommandQueuePosition { queue_type: QueueType::Keyed, lane: 2 };
        for id in 1..=5 {
            registry.register(&TestCommand(id), queue, id == 1);
        }
        registry.set_state(2, CommandState::RUNNING);
        let ctx = CommandContext::new(registry.clone(), 2);
        ctx.progress(1, 4);
        ctx.batch("batch");
        let _chunk = ctx.track_chunk(Stage::Paying);
        registry.set_state(3, CommandState::COMPLETED);
        registry.set_state(4, CommandState::ABORTED);
        registry.fail(5, &CommandError::Unrecoverable("no funds".to_string()));

        let commands = CommandService::new(registry, vec![]).get_commands(&CommandQuery { order: Some(SortOrder::Asc), ..Default::default() }).items;

        let states: Vec<_> = commands.iter().map(|c| (c.state, c.stage)).collect();
        assert_eq!(states, vec![
            (CommandState::WAITING, Some(Stage::Offline)),
            (CommandState::RUNNING, Some(Stage::Paying)),
            (CommandState::COMPLETED, None),
            (CommandState::ABORTED, Some(Stage::Duplicate)),
            (CommandState::FAILED, None),
        ]);
        assert!(commands[0].restored && !commands[1].restored);
        assert!(commands[0].running_at.is_none() && commands[0].terminated_at.is_none());
        assert!(commands[1].running_at.is_some() && commands[1].terminated_at.is_none());
        assert_eq!((commands[1].progress, commands[1].batch_ids.clone()), (Some(CommandProgress { stored: 1, total: 4 }), vec!["batch".to_string()]));
        assert!(commands[4].terminated_at.is_some());

        let failed = &commands[4];
        assert_eq!((failed.id.as_str(), failed.name.as_str(), failed.queue), ("5", "TestCommand", queue));
        assert_eq!(failed.payload.address.as_deref(), Some("abc"));
        let error = failed.error.as_ref().unwrap();
        assert_eq!((error.kind, error.message.as_str()), (ErrorKind::Unrecoverable, "no funds"));
        // commands that did not fail carry no error
        assert!(commands[3].error.is_none());
    }

    #[test]
    fn test_commands_are_listed_as_json() {
        let registry = Arc::new(CommandRegistry::new(10));
        registry.register(&TestCommand(1), CommandQueuePosition { queue_type: QueueType::Unordered, lane: 0 }, false);
        let commands = CommandService::new(registry, vec![]).get_commands(&CommandQuery { order: Some(SortOrder::Asc), ..Default::default() }).items;
        let json = serde_json::to_value(&commands[0]).unwrap();
        assert_eq!(json["state"], "WAITING");
        assert_eq!(json["stage"], "QUEUED");
        assert_eq!(json["queue"], serde_json::json!({"type": "UNORDERED", "lane": 0}));
        assert_eq!(json["payload"], serde_json::json!({"address": "abc", "chunks": 4}));
        assert_eq!(json["max_attempts"], 6);
        assert!(json["blocked_by"].as_array().unwrap().is_empty());
    }

    #[test]
    fn test_get_commands_shows_the_page_and_total() {
        let registry = Arc::new(CommandRegistry::new(10));
        for id in 1..=3 {
            registry.register(&TestCommand(id), CommandQueuePosition { queue_type: QueueType::Bulk, lane: 0 }, false);
        }
        let service = CommandService::new(registry, vec![]);
        let list = service.get_commands(&CommandQuery { limit: Some(1), offset: 1, ..Default::default() });
        assert_eq!((list.items[0].id.as_str(), list.items.len(), list.total, list.limit, list.offset), ("2", 1, 3, 1, 1));
        assert_eq!(service.get_commands(&CommandQuery::default()).limit, 100);
        assert_eq!(service.get_commands(&CommandQuery { limit: Some(5000), ..Default::default() }).limit, 1000);
    }

    #[test]
    fn test_get_command() {
        let registry = Arc::new(CommandRegistry::new(10));
        registry.register(&TestCommand(u128::MAX), CommandQueuePosition { queue_type: QueueType::Bulk, lane: 0 }, false);
        let service = CommandService::new(registry, vec![]);
        let id = u128::MAX.to_string();
        assert_eq!(service.get_command(&id).unwrap().id, id);
        assert_eq!(service.get_command("1").unwrap_err(), CommandQueryError::NotFound("1".to_string()));
        assert!(matches!(service.get_command("abc"), Err(CommandQueryError::BadRequest(_))));
    }

    #[test]
    fn test_get_queues_lists_empty_waiting_and_blocked_queues() {
        let registry = Arc::new(CommandRegistry::new(10));
        let keyed = CommandQueuePosition { queue_type: QueueType::Keyed, lane: 1 };
        let unordered = CommandQueuePosition { queue_type: QueueType::Unordered, lane: 0 };
        for (id, queue) in [(1, unordered), (2, unordered), (3, keyed), (4, keyed), (5, keyed)] {
            registry.register(&TestCommand(id), queue, false);
        }
        registry.set_state(1, CommandState::RUNNING);
        registry.set_state(2, CommandState::COMPLETED);
        registry.update(3, |details| {
            details.set_stage(Stage::Blocked);
            details.set_blocked_by(vec![1]);
        });

        let queues = CommandService::new(registry, Executor::queues(8, 2)).get_queues().items;
        let current = |id: &str, stage, blocked_by: Vec<String>| CurrentCommand { id: id.to_string(), name: "TestCommand".to_string(), stage: Some(stage), blocked_by };
        assert_eq!(queues, vec![
            Queue { queue_type: QueueType::Bulk, lane: 0, capacity: 8, waiting: 0, current: vec![] },
            Queue { queue_type: QueueType::Keyed, lane: 1, capacity: 8, waiting: 2, current: vec![current("3", Stage::Blocked, vec!["1".to_string()])] },
            Queue { queue_type: QueueType::Unordered, lane: 0, capacity: 8, waiting: 0, current: vec![current("1", Stage::Executing, vec![])] },
        ]);
    }
}
