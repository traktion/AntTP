#![allow(dead_code)]

use crate::client::command::query::CommandQuery;
use crate::error::command_query_error::CommandQueryError;
use crate::service::command_service::{Command, CommandList, QueueList};
use crate::tool::McpTool;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ErrorCode};
use rmcp::schemars::JsonSchema;
use rmcp::{schemars, tool, tool_router, ErrorData};
use serde::Deserialize;
use serde_json::json;

#[derive(Debug, Deserialize, JsonSchema)]
struct GetCommandRequest {
    #[schemars(description = "ID of the command, as returned in command_ids")]
    id: String,
}

impl From<CommandList> for CallToolResult {
    fn from(command_list: CommandList) -> CallToolResult {
        CallToolResult::structured(json!(command_list))
    }
}

impl From<Command> for CallToolResult {
    fn from(command: Command) -> CallToolResult {
        CallToolResult::structured(json!(command))
    }
}

impl From<QueueList> for CallToolResult {
    fn from(queue_list: QueueList) -> CallToolResult {
        CallToolResult::structured(json!(queue_list))
    }
}

impl From<CommandQueryError> for ErrorData {
    fn from(error: CommandQueryError) -> Self {
        let code = match error {
            CommandQueryError::BadRequest(_) => ErrorCode::INVALID_PARAMS,
            CommandQueryError::NotFound(_) => ErrorCode::RESOURCE_NOT_FOUND,
        };
        ErrorData::new(code, error.to_string(), None)
    }
}

#[tool_router(router = command_tool_router, vis = "pub")]
impl McpTool {

    #[tool(description = "Get a page of the commands queued or executed, newest first, with the total that match the filters")]
    async fn get_commands(
        &self,
        Parameters(query): Parameters<CommandQuery>,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(self.command_service.get_commands(&query).into())
    }

    #[tool(description = "Get a command by its ID")]
    async fn get_command(
        &self,
        Parameters(GetCommandRequest { id }): Parameters<GetCommandRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(self.command_service.get_command(&id)?.into())
    }

    #[tool(description = "Get the list of queues that commands run on, with how many are waiting and the current commands of each")]
    async fn get_queues(
        &self,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(self.command_service.get_queues().into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::command::command_details::CommandState;

    #[test]
    fn test_command_tools_describe_their_parameters() {
        let tools = McpTool::command_tool_router().list_all();
        let names: Vec<_> = tools.iter().map(|tool| tool.name.to_string()).collect();
        for name in ["get_commands", "get_command", "get_queues"] {
            assert!(names.iter().any(|listed| listed == name), "{} is not in {:?}", name, names);
        }
        let get_commands = tools.iter().find(|tool| tool.name == "get_commands").unwrap();
        let schema = json!(get_commands.input_schema);
        assert!(schema["properties"]["updated_since"]["description"].is_string(), "{}", schema);
        assert!(schema.to_string().contains("CHECKING_PAYMENT"), "{}", schema);
        // every parameter is optional
        assert!(schema.get("required").is_none(), "{}", schema);
    }

    #[test]
    fn test_get_commands_parameters() {
        let query: CommandQuery = serde_json::from_value(json!({ "state": ["FAILED", "ABORTED"], "limit": 5 })).unwrap();
        assert_eq!((query.state, query.limit), (vec![CommandState::FAILED, CommandState::ABORTED], Some(5)));
        assert_eq!(serde_json::from_value::<CommandQuery>(json!({})).unwrap(), CommandQuery::default());
    }
}
