#![allow(dead_code)]

use crate::service::command_service::{CommandCount, CommandList};
use crate::tool::McpTool;
use rmcp::model::{CallToolResult, ErrorCode};
use rmcp::{tool, tool_router, ErrorData};
use serde_json::json;

impl From<CommandList> for CallToolResult {
    fn from(command_list: CommandList) -> CallToolResult {
        CallToolResult::structured(json!(command_list))
    }
}

impl From<CommandCount> for CallToolResult {
    fn from(command_count: CommandCount) -> CallToolResult {
        CallToolResult::structured(json!(command_count))
    }
}

#[tool_router(router = command_tool_router, vis = "pub")]
impl McpTool {

    #[tool(description = "Get list of commands queued or executed")]
    async fn get_commands(
        &self,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(self.command_service.get_commands().await
            .map_err(|e| ErrorData::new(ErrorCode::INTERNAL_ERROR, e.to_string(), None))?
            .into())
    }

    #[tool(description = "Flush the command queue: pay for and upload writes waiting for a batch to fill now, instead of when the batch window ends. Returns how many there were")]
    async fn flush_commands(
        &self,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(self.command_service.flush_commands().into())
    }

    #[tool(description = "Clear the command queue: permanently drop network writes that have not started, keeping those already paid for. Returns how many were dropped")]
    async fn clear_commands(
        &self,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(self.command_service.clear_commands().into())
    }
}
