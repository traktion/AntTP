use std::sync::Arc;
use actix_web::Error;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use crate::client::command::command_details::{CommandDetails, CommandErrorDetails, CommandPayload, CommandProgress, CommandQueuePosition, CommandState, Stage};
use crate::client::command::registry::CommandRegistry;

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

#[derive(utoipa::ToResponse, Serialize, Deserialize, Debug, Clone)]
pub struct CommandList(pub Vec<Command>);

#[derive(Debug)]
pub struct CommandService {
    registry: Arc<CommandRegistry>,
}

impl CommandService {
    pub fn new(registry: Arc<CommandRegistry>) -> Self {
        Self { registry }
    }

    pub async fn get_commands(&self) -> Result<CommandList, Error> {
        Ok(CommandList(self.registry.list().iter().map(Command::from).collect()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use crate::client::command::{Command as ClientCommand, CommandContext};
    use crate::client::command::command_details::{ErrorKind, QueueType};
    use crate::client::command::error::CommandError;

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

    #[tokio::test]
    async fn test_get_commands_lists_every_state() {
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

        let CommandList(commands) = CommandService::new(registry).get_commands().await.unwrap();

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

    #[tokio::test]
    async fn test_commands_are_listed_as_json() {
        let registry = Arc::new(CommandRegistry::new(10));
        registry.register(&TestCommand(1), CommandQueuePosition { queue_type: QueueType::Unordered, lane: 0 }, false);
        let CommandList(commands) = CommandService::new(registry).get_commands().await.unwrap();
        let json = serde_json::to_value(&commands[0]).unwrap();
        assert_eq!(json["state"], "WAITING");
        assert_eq!(json["stage"], "QUEUED");
        assert_eq!(json["queue"], serde_json::json!({"type": "UNORDERED", "lane": 0}));
        assert_eq!(json["payload"], serde_json::json!({"address": "abc", "chunks": 4}));
        assert_eq!(json["max_attempts"], 6);
        assert!(json["blocked_by"].as_array().unwrap().is_empty());
    }
}
