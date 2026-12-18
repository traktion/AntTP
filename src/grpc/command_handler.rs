use tonic::{Request, Response, Status};
use actix_web::web::Data;
use crate::client::command::command_details as details;
use crate::client::command::query::{self, CommandQuery};
use crate::error::command_query_error::CommandQueryError;
use crate::service::command_service::{CommandService, Command as ServiceCommand, CommandList as ServiceCommandList,
    CurrentCommand as ServiceCurrentCommand, Queue as ServiceQueue, QueueList as ServiceQueueList};

pub mod command_proto {
    tonic::include_proto!("command");
}

use command_proto::command_service_server::CommandService as CommandServiceTrait;
pub use command_proto::command_service_server::CommandServiceServer;
use command_proto::{Command, CommandList, CommandState, CurrentCommand, ErrorKind, GetCommandRequest, GetCommandsRequest, GetQueuesRequest,
    Payload, Progress, Queue, QueueInfo, QueueList, QueueType, SortOrder, Stage};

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

impl From<details::QueueType> for QueueType {
    fn from(queue_type: details::QueueType) -> Self {
        match queue_type {
            details::QueueType::Bulk => QueueType::Bulk,
            details::QueueType::Keyed => QueueType::Keyed,
            details::QueueType::Unordered => QueueType::Unordered,
            details::QueueType::Shared => QueueType::Shared,
        }
    }
}

impl From<details::CommandQueuePosition> for Queue {
    fn from(queue: details::CommandQueuePosition) -> Self {
        Queue { r#type: QueueType::from(queue.queue_type).into(), lane: queue.lane }
    }
}

/// A filter for an unspecified value is refused, rather than ignored, which would list every command.
fn bad_filter(name: &str) -> CommandQueryError {
    CommandQueryError::BadRequest(format!("unspecified or unknown {}", name))
}

impl TryFrom<CommandState> for details::CommandState {
    type Error = CommandQueryError;

    fn try_from(state: CommandState) -> Result<Self, CommandQueryError> {
        Ok(match state {
            CommandState::StateUnspecified => return Err(bad_filter("state")),
            CommandState::Waiting => details::CommandState::WAITING,
            CommandState::Running => details::CommandState::RUNNING,
            CommandState::Completed => details::CommandState::COMPLETED,
            CommandState::Aborted => details::CommandState::ABORTED,
            CommandState::Failed => details::CommandState::FAILED,
        })
    }
}

impl TryFrom<Stage> for details::Stage {
    type Error = CommandQueryError;

    fn try_from(stage: Stage) -> Result<Self, CommandQueryError> {
        Ok(match stage {
            Stage::Unspecified => return Err(bad_filter("stage")),
            Stage::Offline => details::Stage::Offline,
            Stage::Queued => details::Stage::Queued,
            Stage::Blocked => details::Stage::Blocked,
            Stage::Executing => details::Stage::Executing,
            Stage::Batching => details::Stage::Batching,
            Stage::Quoting => details::Stage::Quoting,
            Stage::Paying => details::Stage::Paying,
            Stage::CheckingPayment => details::Stage::CheckingPayment,
            Stage::Storing => details::Stage::Storing,
            Stage::Retrying => details::Stage::Retrying,
            Stage::Duplicate => details::Stage::Duplicate,
        })
    }
}

impl TryFrom<QueueType> for details::QueueType {
    type Error = CommandQueryError;

    fn try_from(queue_type: QueueType) -> Result<Self, CommandQueryError> {
        Ok(match queue_type {
            QueueType::Unspecified => return Err(bad_filter("queue")),
            QueueType::Bulk => details::QueueType::Bulk,
            QueueType::Keyed => details::QueueType::Keyed,
            QueueType::Unordered => details::QueueType::Unordered,
            QueueType::Shared => details::QueueType::Shared,
        })
    }
}

/// Converts the values of a repeated filter, which are sent as numbers.
fn filter_values<P, T>(values: &[i32], name: &str) -> Result<Vec<T>, CommandQueryError>
where P: TryFrom<i32>, T: TryFrom<P, Error = CommandQueryError> {
    values.iter().map(|value| P::try_from(*value).map_err(|_| bad_filter(name)).and_then(T::try_from)).collect()
}

impl TryFrom<GetCommandsRequest> for CommandQuery {
    type Error = CommandQueryError;

    fn try_from(request: GetCommandsRequest) -> Result<Self, CommandQueryError> {
        let order = match SortOrder::try_from(request.order).map_err(|_| bad_filter("order"))? {
            SortOrder::Unspecified => None,
            SortOrder::Desc => Some(query::SortOrder::Desc),
            SortOrder::Asc => Some(query::SortOrder::Asc),
        };
        Ok(CommandQuery {
            limit: request.limit.map(|limit| limit as usize),
            offset: request.offset as usize,
            order,
            state: filter_values::<CommandState, _>(&request.state, "state")?,
            stage: filter_values::<Stage, _>(&request.stage, "stage")?,
            queue: filter_values::<QueueType, _>(&request.queue, "queue")?,
            name: request.name,
            address: request.address,
            batch_id: request.batch_id,
            from: request.from,
            to: request.to,
            updated_since: request.updated_since,
        })
    }
}

impl From<CommandQueryError> for Status {
    fn from(error: CommandQueryError) -> Self {
        match error {
            CommandQueryError::BadRequest(_) => Status::invalid_argument(error.to_string()),
            CommandQueryError::NotFound(_) => Status::not_found(error.to_string()),
        }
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
            items: cl.items.into_iter().map(Command::from).collect(),
            total: cl.total as u64,
            limit: cl.limit as u32,
            offset: cl.offset as u32,
        }
    }
}

impl From<ServiceCurrentCommand> for CurrentCommand {
    fn from(c: ServiceCurrentCommand) -> Self {
        CurrentCommand { id: c.id, name: c.name, stage: Stage::from(c.stage).into(), blocked_by: c.blocked_by }
    }
}

impl From<ServiceQueue> for QueueInfo {
    fn from(q: ServiceQueue) -> Self {
        QueueInfo {
            r#type: QueueType::from(q.queue_type).into(),
            lane: q.lane,
            capacity: q.capacity as u32,
            waiting: q.waiting as u32,
            current: q.current.into_iter().map(CurrentCommand::from).collect(),
        }
    }
}

impl From<ServiceQueueList> for QueueList {
    fn from(ql: ServiceQueueList) -> Self {
        QueueList { items: ql.items.into_iter().map(QueueInfo::from).collect() }
    }
}

#[tonic::async_trait]
impl CommandServiceTrait for CommandHandler {
    async fn get_commands(
        &self,
        request: Request<GetCommandsRequest>,
    ) -> Result<Response<CommandList>, Status> {
        let query = CommandQuery::try_from(request.into_inner())?;
        Ok(Response::new(self.command_service.get_commands(&query).into()))
    }

    async fn get_command(
        &self,
        request: Request<GetCommandRequest>,
    ) -> Result<Response<Command>, Status> {
        Ok(Response::new(self.command_service.get_command(&request.into_inner().id)?.into()))
    }

    async fn get_queues(
        &self,
        _request: Request<GetQueuesRequest>,
    ) -> Result<Response<QueueList>, Status> {
        Ok(Response::new(self.command_service.get_queues().into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tonic::Code;
    use crate::client::command::executor::Executor;
    use crate::client::command::registry::CommandRegistry;

    fn handler() -> CommandHandler {
        CommandHandler::new(Data::new(CommandService::new(Arc::new(CommandRegistry::new(10)), Executor::queues(8, 2))))
    }

    #[tokio::test]
    async fn test_get_commands() {
        let response = handler().get_commands(Request::new(GetCommandsRequest::default())).await.unwrap().into_inner();
        assert_eq!((response.items.len(), response.total, response.limit, response.offset), (0, 0, 100, 0));

        let unspecified = GetCommandsRequest { state: vec![0], ..Default::default() };
        assert_eq!(handler().get_commands(Request::new(unspecified)).await.unwrap_err().code(), Code::InvalidArgument);
    }

    #[tokio::test]
    async fn test_get_command_that_is_not_listed() {
        for (id, code) in [("1", Code::NotFound), ("abc", Code::InvalidArgument)] {
            let request = Request::new(GetCommandRequest { id: id.to_string() });
            assert_eq!(handler().get_command(request).await.unwrap_err().code(), code);
        }
    }

    #[tokio::test]
    async fn test_get_queues() {
        let queues = handler().get_queues(Request::new(GetQueuesRequest {})).await.unwrap().into_inner().items;
        let types: Vec<_> = queues.iter().map(|queue| (queue.r#type(), queue.lane, queue.capacity)).collect();
        assert_eq!(types, vec![(QueueType::Bulk, 0, 8), (QueueType::Keyed, 1, 8), (QueueType::Unordered, 0, 8)]);
    }

    #[test]
    fn test_query_from_request() {
        let request = GetCommandsRequest {
            limit: Some(5),
            offset: 10,
            order: SortOrder::Asc.into(),
            state: vec![CommandState::Failed.into(), CommandState::Aborted.into()],
            stage: vec![Stage::CheckingPayment.into()],
            queue: vec![QueueType::Shared.into()],
            name: vec!["n".to_string()],
            address: Some("ab".to_string()),
            batch_id: Some("b".to_string()),
            from: Some(1),
            to: Some(2),
            updated_since: Some(3),
        };
        assert_eq!(CommandQuery::try_from(request).unwrap(), CommandQuery {
            limit: Some(5),
            offset: 10,
            order: Some(query::SortOrder::Asc),
            state: vec![details::CommandState::FAILED, details::CommandState::ABORTED],
            stage: vec![details::Stage::CheckingPayment],
            queue: vec![details::QueueType::Shared],
            name: vec!["n".to_string()],
            address: Some("ab".to_string()),
            batch_id: Some("b".to_string()),
            from: Some(1),
            to: Some(2),
            updated_since: Some(3),
        });
        assert_eq!(CommandQuery::try_from(GetCommandsRequest::default()).unwrap(), CommandQuery::default());
        // a value from a newer client
        assert!(CommandQuery::try_from(GetCommandsRequest { stage: vec![99], ..Default::default() }).is_err());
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
