use std::sync::Arc;
use actix_web::Error;
use actix_web::web::Data;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use utoipa::ToSchema;
use crate::client::command::command_details::CommandDetails;
use crate::client::write_queue::waiting_writes::WaitingWrites;

#[derive(ToSchema, Serialize, Deserialize, Debug, Clone)]
pub struct Command {
    pub id: String,
    pub name: String,
    pub properties: Vec<Property>,
    pub state: String,
    pub waiting_at: u128,
    pub running_at: Option<u128>,
    pub terminated_at: Option<u128>,
}

impl Command {
    pub fn new(id: String, name: String, properties: Vec<Property>, state: String, waiting_at: u128,
               running_at: Option<u128>, terminated_at: Option<u128>) -> Self {
        Self { id, name, properties, state, waiting_at, running_at, terminated_at }
    }
}

#[derive(ToSchema, Serialize, Deserialize, Debug, Clone)]
pub struct Property {
    pub name: String,
    pub value: String,
}

impl Property {
    pub fn new(name: String, value: String) -> Self {
        Self { name, value }
    }
}

#[derive(utoipa::ToResponse, Serialize, Deserialize, Debug, Clone)]
pub struct CommandList(pub Vec<Command>);

/// How many commands were affected.
#[derive(utoipa::ToResponse, ToSchema, Serialize, Deserialize, Debug, Clone)]
pub struct CommandCount {
    pub commands: u64,
}

pub struct CommandService {
    commands_map: Data<Mutex<IndexMap<u128, CommandDetails>>>,
    waiting_writes: Arc<WaitingWrites>,
}

impl CommandService {
    pub fn new(commands_map: Data<Mutex<IndexMap<u128, CommandDetails>>>, waiting_writes: Arc<WaitingWrites>) -> Self {
        Self { commands_map, waiting_writes }
    }

    /// Sends the writes that are waiting for a batch to fill now.
    pub fn flush_commands(&self) -> CommandCount {
        CommandCount { commands: self.waiting_writes.flush() as u64 }
    }

    /// Drops the writes that have not started, unless they are paid for.
    pub fn clear_commands(&self) -> CommandCount {
        CommandCount { commands: self.waiting_writes.clear() as u64 }
    }

    pub async fn get_commands(&self) -> Result<CommandList, Error> {
        let commands_map = self.commands_map.get_ref().lock().await;
        let mut commands = Vec::<Command>::with_capacity(commands_map.len());

        commands_map.values().for_each(|v|{
            let mut properties = Vec::<Property>::with_capacity(v.properties().len());
            v.properties().iter().for_each(|(k, v)|properties.push(Property::new(k.clone(), v.clone())));
            commands.push(
                Command::new(v.id().to_string(), v.name().clone(), properties, v.state().to_string(),
                             v.waiting_at(), v.running_at(), v.terminated_at())
            )
        });

        Ok(CommandList(commands))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use async_trait::async_trait;
    use crate::client::command::Command as ClientCommand;
    use crate::client::command::command_details::CommandState;
    use crate::client::command::error::CommandError;

    struct TestCommand(u128);

    #[async_trait]
    impl ClientCommand for TestCommand {
        async fn execute(&self) -> Result<(), CommandError> { Ok(()) }
        fn action_hash(&self) -> Vec<u8> { vec![] }
        fn id(&self) -> u128 { self.0 }
        fn name(&self) -> String { "TestCommand".to_string() }
        fn properties(&self) -> IndexMap<String, String> {
            IndexMap::from([("address".to_string(), "abc".to_string())])
        }
    }

    fn details(id: u128, state: Option<CommandState>, error: Option<&str>) -> CommandDetails {
        let command: Box<dyn ClientCommand> = Box::new(TestCommand(id));
        let mut details = CommandDetails::new(&command);
        if let Some(state) = state {
            details.set_state(state);
        }
        if let Some(error) = error {
            details.set_error(error.to_string());
        }
        details
    }

    #[tokio::test]
    async fn test_get_commands_lists_every_state() {
        let commands_map = Data::new(Mutex::new(IndexMap::new()));
        {
            let mut map = commands_map.lock().await;
            map.insert(1, details(1, None, None));
            map.insert(2, details(2, Some(CommandState::RUNNING), None));
            map.insert(3, details(3, Some(CommandState::COMPLETED), None));
            map.insert(4, details(4, Some(CommandState::ABORTED), None));
            map.insert(5, details(5, Some(CommandState::FAILED), Some("unrecoverable error: no funds")));
        }

        let CommandList(commands) = CommandService::new(commands_map, WaitingWrites::new(Duration::ZERO, 1)).get_commands().await.unwrap();

        let states: Vec<&str> = commands.iter().map(|c| c.state.as_str()).collect();
        assert_eq!(states, vec!["WAITING", "RUNNING", "COMPLETED", "ABORTED", "FAILED"]);
        assert!(commands[0].running_at.is_none() && commands[0].terminated_at.is_none());
        assert!(commands[1].running_at.is_some() && commands[1].terminated_at.is_none());
        assert!(commands[4].terminated_at.is_some());

        let failed = &commands[4];
        assert_eq!(failed.id, "5");
        assert_eq!(failed.name, "TestCommand");
        let properties: Vec<(&str, &str)> = failed.properties.iter().map(|p| (p.name.as_str(), p.value.as_str())).collect();
        assert_eq!(properties, vec![("address", "abc"), ("error", "unrecoverable error: no funds")]);
        // commands that did not fail carry no error
        assert!(commands[3].properties.iter().all(|p| p.name != "error"));
    }
}
