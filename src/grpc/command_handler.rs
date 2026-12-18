use tonic::{Request, Response, Status};
use actix_web::web::Data;
use crate::client::command::command_details as details;
use crate::service::command_service::{CommandService, Command as ServiceCommand, CommandList as ServiceCommandList};

pub mod command_proto {
    tonic::include_proto!("command");
}

use command_proto::command_service_server::CommandService as CommandServiceTrait;
pub use command_proto::command_service_server::CommandServiceServer;
use command_proto::{Command, CommandList, CommandState, ErrorKind, GetCommandsRequest, Payload, Progress, Queue, QueueType, Stage};

pub struct CommandHandler {
    command_service: Data<CommandService>,
}

impl CommandHandler {
    pub fn new(command_service: Data<CommandService>) -> Self {
        Self { command_service }
    }
}

impl From<details::CommandState> for CommandState {
    fn from(state: details::CommandState) -> Self {
        match state {
            details::CommandState::WAITING => CommandState::Waiting,
            details::CommandState::RUNNING => CommandState::Running,
            details::CommandState::COMPLETED => CommandState::Completed,
            details::CommandState::ABORTED => CommandState::Aborted,
            details::CommandState::FAILED => CommandState::Failed,
        }
    }
}

impl From<Option<details::Stage>> for Stage {
    fn from(stage: Option<details::Stage>) -> Self {
        match stage {
            None => Stage::Unspecified,
            Some(details::Stage::Offline) => Stage::Offline,
            Some(details::Stage::Queued) => Stage::Queued,
            Some(details::Stage::Blocked) => Stage::Blocked,
            Some(details::Stage::Executing) => Stage::Executing,
            Some(details::Stage::Batching) => Stage::Batching,
            Some(details::Stage::Quoting) => Stage::Quoting,
            Some(details::Stage::Paying) => Stage::Paying,
            Some(details::Stage::CheckingPayment) => Stage::CheckingPayment,
            Some(details::Stage::Storing) => Stage::Storing,
            Some(details::Stage::Retrying) => Stage::Retrying,
            Some(details::Stage::Duplicate) => Stage::Duplicate,
        }
    }
}

impl From<details::CommandQueuePosition> for Queue {
    fn from(queue: details::CommandQueuePosition) -> Self {
        let queue_type = match queue.queue_type {
            details::QueueType::Bulk => QueueType::Bulk,
            details::QueueType::Keyed => QueueType::Keyed,
            details::QueueType::Unordered => QueueType::Unordered,
        };
        Queue { r#type: queue_type.into(), lane: queue.lane }
    }
}

impl From<details::CommandErrorDetails> for command_proto::Error {
    fn from(error: details::CommandErrorDetails) -> Self {
        let kind = match error.kind {
            details::ErrorKind::Recoverable => ErrorKind::Recoverable,
            details::ErrorKind::Unrecoverable => ErrorKind::Unrecoverable,
            details::ErrorKind::Unresolved => ErrorKind::Unresolved,
        };
        command_proto::Error { kind: kind.into(), message: error.message, at: error.at }
    }
}

impl From<details::CommandPayload> for Payload {
    fn from(payload: details::CommandPayload) -> Self {
        Payload { address: payload.address, target: payload.target, size: payload.size, chunks: payload.chunks }
    }
}

impl From<details::CommandProgress> for Progress {
    fn from(progress: details::CommandProgress) -> Self {
        Progress { stored: progress.stored, total: progress.total }
    }
}

impl From<ServiceCommand> for Command {
    fn from(c: ServiceCommand) -> Self {
        Command {
            id: c.id,
            name: c.name,
            state: CommandState::from(c.state).into(),
            stage: Stage::from(c.stage).into(),
            queue: Some(c.queue.into()),
            blocked_by: c.blocked_by,
            attempt: c.attempt,
            max_attempts: c.max_attempts,
            next_attempt_at: c.next_attempt_at,
            error: c.error.map(Into::into),
            restored: c.restored,
            payload: Some(c.payload.into()),
            progress: c.progress.map(Into::into),
            batch_ids: c.batch_ids,
            waiting_at: c.waiting_at,
            running_at: c.running_at,
            terminated_at: c.terminated_at,
            updated_at: c.updated_at,
        }
    }
}

impl From<ServiceCommandList> for CommandList {
    fn from(cl: ServiceCommandList) -> Self {
        CommandList {
            commands: cl.0.into_iter().map(Command::from).collect(),
        }
    }
}

#[tonic::async_trait]
impl CommandServiceTrait for CommandHandler {
    async fn get_commands(
        &self,
        _request: Request<GetCommandsRequest>,
    ) -> Result<Response<CommandList>, Status> {
        let result = self.command_service.get_commands().await
            .map_err(|e| Status::internal(e.to_string()))?;

        Ok(Response::new(CommandList::from(result)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use crate::client::command::registry::CommandRegistry;

    #[tokio::test]
    async fn test_get_commands() {
        let command_service = Data::new(CommandService::new(Arc::new(CommandRegistry::new(10))));
        let handler = CommandHandler::new(command_service);

        let request = Request::new(GetCommandsRequest {});
        let response = handler.get_commands(request).await.unwrap();

        assert_eq!(response.into_inner().commands.len(), 0);
    }

    #[test]
    fn test_command_from_service() {
        let service_command = ServiceCommand {
            id: "id1".to_string(),
            name: "name1".to_string(),
            state: details::CommandState::RUNNING,
            stage: Some(details::Stage::CheckingPayment),
            queue: details::CommandQueuePosition { queue_type: details::QueueType::Keyed, lane: 3 },
            blocked_by: vec!["7".to_string()],
            attempt: 2,
            max_attempts: 6,
            next_attempt_at: Some(300),
            error: Some(details::CommandErrorDetails { kind: details::ErrorKind::Unresolved, message: "paid for".to_string(), at: 250 }),
            restored: true,
            payload: details::CommandPayload { address: Some("abc".to_string()), chunks: Some(4), ..Default::default() },
            progress: Some(details::CommandProgress { stored: 1, total: 4 }),
            batch_ids: vec!["b1".to_string(), "b2".to_string()],
            waiting_at: 100,
            running_at: Some(200),
            terminated_at: None,
            updated_at: 250,
        };
        let command = Command::from(service_command);
        assert_eq!((command.id.as_str(), command.name.as_str()), ("id1", "name1"));
        assert_eq!((command.state(), command.stage()), (CommandState::Running, Stage::CheckingPayment));
        let queue = command.queue.unwrap();
        assert_eq!((queue.r#type(), queue.lane), (QueueType::Keyed, 3));
        assert_eq!(command.blocked_by, vec!["7"]);
        assert_eq!((command.attempt, command.max_attempts, command.next_attempt_at), (2, 6, Some(300)));
        let error = command.error.unwrap();
        assert_eq!((error.kind(), error.message.as_str(), error.at), (ErrorKind::Unresolved, "paid for", 250));
        assert!(command.restored);
        assert_eq!(command.payload.unwrap(), Payload { address: Some("abc".to_string()), target: None, size: None, chunks: Some(4) });
        assert_eq!(command.progress.unwrap(), Progress { stored: 1, total: 4 });
        assert_eq!(command.batch_ids, vec!["b1", "b2"]);
        assert_eq!((command.waiting_at, command.running_at, command.terminated_at, command.updated_at), (100, Some(200), None, 250));
    }

    #[test]
    fn test_finished_command_has_no_stage() {
        assert_eq!(Stage::from(None), Stage::Unspecified);
    }
}
