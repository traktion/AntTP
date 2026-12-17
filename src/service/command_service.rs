use std::sync::Arc;
use actix_web::Error;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use crate::client::command::registry::CommandRegistry;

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

#[derive(Debug)]
pub struct CommandService {
    registry: Arc<CommandRegistry>,
}

impl CommandService {
    pub fn new(registry: Arc<CommandRegistry>) -> Self {
        Self { registry }
    }

    pub async fn get_commands(&self) -> Result<CommandList, Error> {
        let listed = self.registry.list();
        let mut commands = Vec::<Command>::with_capacity(listed.len());

        listed.iter().for_each(|v|{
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
    use async_trait::async_trait;
    use indexmap::IndexMap;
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

    #[tokio::test]
    async fn test_get_commands_lists_every_state() {
        let registry = Arc::new(CommandRegistry::new(10));
        for id in 1..=5 {
            registry.register(&TestCommand(id));
        }
        registry.set_state(2, CommandState::RUNNING, None);
        registry.set_state(3, CommandState::COMPLETED, None);
        registry.set_state(4, CommandState::ABORTED, None);
        registry.set_state(5, CommandState::FAILED, Some("unrecoverable error: no funds".to_string()));

        let CommandList(commands) = CommandService::new(registry).get_commands().await.unwrap();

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
