#![allow(dead_code)]

use rmcp::{handler::server::{
    wrapper::Parameters,
}, schemars, tool, tool_router, ErrorData};
use rmcp::model::{CallToolResult, ErrorCode};
use rmcp::schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use crate::controller::{StoreType, DataSeed};
use crate::error::pointer_error::PointerError;
use crate::service::pointer_service::Pointer;
use crate::tool::McpTool;

#[derive(Debug, Deserialize, JsonSchema)]
struct CreatePointerRequest {
    #[schemars(description = "Name of the pointer")]
    name: String,
    #[schemars(description = "Content target of the pointer (hex address)")]
    content: String,
    #[schemars(description = "Target type of the content: chunk (default) or pointer")]
    target_kind: Option<String>,
    #[schemars(description = "Make the pointer final so it can never change: a pointer target transfers the address to that pointer, a chunk target freezes it (default: false)")]
    is_final: Option<bool>,
    #[schemars(description = "Store pointer on disk or network. memory is deprecated, and is the same as disk")]
    store_type: String,
    #[schemars(description = "Seed of the key that owns the pointer: personal (default), resolver, or a custom seed in the format of a name")]
    data_seed: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct UpdatePointerRequest {
    #[schemars(description = "Address of the pointer")]
    address: String,
    #[schemars(description = "Name of the pointer")]
    name: String,
    #[schemars(description = "Content target of the pointer (hex address)")]
    content: String,
    #[schemars(description = "Target type of the content: chunk (default) or pointer")]
    target_kind: Option<String>,
    #[schemars(description = "Make the pointer final so it can never change: a pointer target transfers the address to that pointer, a chunk target freezes it (default: false)")]
    is_final: Option<bool>,
    #[schemars(description = "Store pointer on disk or network. memory is deprecated, and is the same as disk")]
    store_type: String,
    #[schemars(description = "Seed of the key that owns the pointer: personal (default), resolver, or a custom seed in the format of a name")]
    data_seed: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct GetPointerRequest {
    #[schemars(description = "Address or name of the pointer")]
    address: String,
    #[schemars(description = "Seed of the key that owns the pointer: personal (default), resolver, or a custom seed in the format of a name")]
    data_seed: Option<String>,
}

impl From<Pointer> for CallToolResult {
    fn from(pointer: Pointer) -> CallToolResult {
        CallToolResult::structured(json!(pointer))
    }
}

impl From<PointerError> for ErrorData {
    fn from(pointer_error: PointerError) -> Self {
        ErrorData::new(ErrorCode::INTERNAL_ERROR, pointer_error.to_string(), None)
    }
}

#[tool_router(router = pointer_tool_router, vis = "pub")]
impl McpTool {

    #[tool(description = "Create a new pointer")]
    async fn create_pointer(
        &self,
        Parameters(CreatePointerRequest { name, content, target_kind, is_final, store_type, data_seed }): Parameters<CreatePointerRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        let pointer = Pointer::new(Some(name), content, None, None, None, target_kind).with_final(is_final.unwrap_or(false));
        Ok(self.pointer_service.create_pointer(
            pointer,
            StoreType::from(store_type),
            DataSeed::try_from(data_seed.unwrap_or_default()).map_err(PointerError::from)?
        ).await?.into())
    }

    #[tool(description = "Update an existing pointer")]
    async fn update_pointer(
        &self,
        Parameters(UpdatePointerRequest { address, name, content, target_kind, is_final, store_type, data_seed }): Parameters<UpdatePointerRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        let pointer = Pointer::new(Some(name), content, None, None, None, target_kind).with_final(is_final.unwrap_or(false));
        Ok(self.pointer_service.update_pointer(
            address,
            pointer,
            StoreType::from(store_type),
            DataSeed::try_from(data_seed.unwrap_or_default()).map_err(PointerError::from)?
        ).await?.into())
    }

    #[tool(description = "Get a pointer by its address or name")]
    async fn get_pointer(
        &self,
        Parameters(GetPointerRequest { address, data_seed }): Parameters<GetPointerRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(self.pointer_service.get_pointer(address, DataSeed::try_from(data_seed.unwrap_or_default()).map_err(PointerError::from)?).await?.into())
    }
}

