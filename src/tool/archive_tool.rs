use std::collections::HashMap;
use std::io::Write;
use base64::prelude::BASE64_STANDARD;
use base64::Engine;
use actix_multipart::form::tempfile::TempFile;
use actix_multipart::form::MultipartForm;
use rmcp::{handler::server::{
    wrapper::Parameters,
}, schemars, tool, tool_router, ErrorData};
use rmcp::model::{CallToolResult, ErrorCode};
use rmcp::schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use crate::controller::StoreType;
use crate::error::archive_error::ArchiveError;
use crate::service::identity_filter_service::IdentityFilter;
use crate::service::archive_service::{ArchiveForm, ArchiveResponse, Upload, ArchiveRaw};
use crate::tool::McpTool;

#[derive(Debug, Deserialize, JsonSchema, Serialize)]
struct CreateArchiveRequest {
    #[schemars(description = "Base64 encoded content of the files to archive (map of filename to base64 content)")]
    files: HashMap<String, String>,
    #[schemars(description = "Optional shared target path (directory) for all files in the archive")]
    path: Option<String>,
    #[schemars(description = "Store archive on disk or network. memory is deprecated, and is the same as disk")]
    store_type: String,
}

#[derive(Debug, Deserialize, JsonSchema, Serialize)]
struct UpdateArchiveRequest {
    #[schemars(description = "Address of the archive")]
    address: String,
    #[schemars(description = "Base64 encoded content of the files to add to archive (map of filename to base64 content)")]
    files: HashMap<String, String>,
    #[schemars(description = "Optional shared target path (directory) for all files in the archive")]
    path: Option<String>,
    #[schemars(description = "Store archive on disk or network. memory is deprecated, and is the same as disk")]
    store_type: String,
}

#[derive(Debug, Deserialize, JsonSchema, Serialize)]
struct TruncateArchiveRequest {
    #[schemars(description = "Hex-encoded data address of the archive to truncate")]
    address: String,
    #[schemars(description = "The path within the archive to truncate (all files under this path will be removed)")]
    path: String,
    #[schemars(description = "Store archive on disk or network. memory is deprecated, and is the same as disk")]
    store_type: String,
}

#[derive(Debug, Deserialize, JsonSchema, Serialize)]
struct GetArchiveRequest {
    #[schemars(description = "Hex-encoded data address of the archive to retrieve")]
    address: String,
    #[schemars(description = "Path within the archive to a specific file to retrieve")]
    path: String,
    #[schemars(description = "Signed content to return: known (only that of your contacts marked as known, and your own), not-blocked (default) or all")]
    identity_filter: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema, Serialize)]
struct ListArchiveRequest {
    #[schemars(description = "Hex-encoded data address of the archive to list")]
    address: String,
    #[schemars(description = "Optional path within the archive to list (e.g. 'folder/')")]
    path: Option<String>,
    #[schemars(description = "Signed content to return: known (only that of your contacts marked as known, and your own), not-blocked (default) or all")]
    identity_filter: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema, Serialize)]
struct PushArchiveRequest {
    #[schemars(description = "Hex-encoded data address of the archive to push")]
    address: String,
    #[schemars(description = "Store archive on disk or network. memory is deprecated, and is the same as disk")]
    store_type: String,
}

impl From<ArchiveResponse> for CallToolResult {
    fn from(res: ArchiveResponse) -> CallToolResult {
        CallToolResult::structured(json!(res))
    }
}

impl From<Upload> for CallToolResult {
    fn from(upload: Upload) -> CallToolResult {
        CallToolResult::structured(json!(upload))
    }
}

impl From<ArchiveError> for ErrorData {
    fn from(error: ArchiveError) -> Self {
        ErrorData::new(ErrorCode::INTERNAL_ERROR, error.to_string(), None)
    }
}

impl From<ArchiveRaw> for CallToolResult {
    fn from(res: ArchiveRaw) -> CallToolResult {
        CallToolResult::structured(json!({
            "address": res.address,
            "items": res.items,
            "content": BASE64_STANDARD.encode(&res.content)
        }))
    }
}

#[tool_router(router = archive_tool_router, vis = "pub")]
impl McpTool {

    #[tool(description = "Create a new archive")]
    async fn create_archive(
        &self,
        Parameters(CreateArchiveRequest { files, path, store_type }): Parameters<CreateArchiveRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        let archive_form = Self::map_to_archive_multipart_form(files).await?;
        Ok(self.archive_service.create_archive(
            path,
            archive_form,
            StoreType::from(store_type)
        ).await?.into())
    }

    #[tool(description = "Update an existing archive")]
    async fn update_archive(
        &self,
        Parameters(UpdateArchiveRequest { address, files, path, store_type }): Parameters<UpdateArchiveRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        let archive_form = Self::map_to_archive_multipart_form(files).await?;
        Ok(self.archive_service.update_archive(
            address,
            path,
            archive_form,
            StoreType::from(store_type),
        ).await?.into())
    }

    #[tool(description = "Truncate an archive (delete file or directory)")]
    async fn truncate_archive(
        &self,
        Parameters(TruncateArchiveRequest { address, path, store_type }): Parameters<TruncateArchiveRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(self.archive_service.truncate_archive(
            address,
            path,
            StoreType::from(store_type),
        ).await?.into())
    }

    #[tool(description = "Get a file from an archive")]
    async fn get_archive(
        &self,
        Parameters(GetArchiveRequest { address, path, identity_filter }): Parameters<GetArchiveRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        let identity_filter = IdentityFilter::parse(identity_filter.as_deref()).map_err(ArchiveError::from)?;
        Ok(self.archive_service.get_archive_binary(address, Some(path), identity_filter, StoreType::Network).await?.into())
    }

    #[tool(description = "List files and directories in an archive")]
    async fn list_archive(
        &self,
        Parameters(ListArchiveRequest { address, path, identity_filter }): Parameters<ListArchiveRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        let identity_filter = IdentityFilter::parse(identity_filter.as_deref()).map_err(ArchiveError::from)?;
        Ok(self.archive_service.get_archive(address, path, identity_filter, StoreType::Network).await?.into())
    }

    #[tool(description = "Push a staged archive from cache to a target store type (default: network)")]
    async fn push_archive(
        &self,
        Parameters(PushArchiveRequest { address, store_type }): Parameters<PushArchiveRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(self.archive_service.push_archive(
            address,
            StoreType::from(store_type),
        ).await?.into())
    }

    /// Decodes the files and writes them to temporary files on a blocking thread, as they may be
    /// large and this runs on an HTTP worker (see #319).
    pub(crate) async fn map_to_archive_multipart_form(files: HashMap<String, String>) -> Result<MultipartForm<ArchiveForm>, ErrorData> {
        tokio::task::spawn_blocking(move || Self::write_temp_files(files)).await
            .map_err(|e| ErrorData::new(ErrorCode::INTERNAL_ERROR, format!("Failed to write temp files: {}", e), None))?
    }

    fn write_temp_files(files: HashMap<String, String>) -> Result<MultipartForm<ArchiveForm>, ErrorData> {
        let mut temp_files = Vec::new();

        for (name, content_base64) in files {
            let content = BASE64_STANDARD.decode(content_base64).map_err(|e| 
                ErrorData::new(ErrorCode::INVALID_PARAMS, format!("Invalid base64 content for file {}: {}", name, e), None)
            )?;
            
            let mut temp_file = tempfile::NamedTempFile::new().map_err(|e|
                ErrorData::new(ErrorCode::INTERNAL_ERROR, format!("Failed to create temp file: {}", e), None)
            )?;
            temp_file.write_all(&content).map_err(|e|
                ErrorData::new(ErrorCode::INTERNAL_ERROR, format!("Failed to write to temp file: {}", e), None)
            )?;

            temp_files.push(TempFile {
                file: temp_file,
                file_name: Some(name),
                content_type: None,
                size: content.len(),
            });
        }
        Ok(MultipartForm(ArchiveForm { files: temp_files }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_create_archive_request_serialization() {
        let mut files = HashMap::new();
        files.insert("test.txt".to_string(), "SGVsbG8gd29ybGQ=".to_string());
        let request = CreateArchiveRequest {
            files,
            path: None,
            store_type: "disk".to_string(),
        };
        let json = serde_json::to_string(&request).unwrap();
        let deserialized: CreateArchiveRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.store_type, "disk");
        assert_eq!(deserialized.files.get("test.txt").unwrap(), "SGVsbG8gd29ybGQ=");
    }

    #[tokio::test]
    async fn test_update_archive_request_serialization() {
        let mut files = HashMap::new();
        files.insert("test2.txt".to_string(), "VXBkYXRlZA==".to_string());
        let request = UpdateArchiveRequest {
            address: "0x123".to_string(),
            files,
            path: Some("secret".to_string()),
            store_type: "disk".to_string(),
        };
        let json = serde_json::to_string(&request).unwrap();
        let deserialized: UpdateArchiveRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.address, "0x123");
        assert_eq!(deserialized.store_type, "disk");
        assert_eq!(deserialized.files.get("test2.txt").unwrap(), "VXBkYXRlZA==");
        assert_eq!(deserialized.path, Some("secret".to_string()));
    }

    #[tokio::test]
    async fn test_truncate_archive_request_serialization() {
        let request = TruncateArchiveRequest {
            address: "0x123".to_string(),
            path: "folder/".to_string(),
            store_type: "disk".to_string(),
        };
        let json = serde_json::to_string(&request).unwrap();
        let deserialized: TruncateArchiveRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.address, "0x123");
        assert_eq!(deserialized.path, "folder/");
        assert_eq!(deserialized.store_type, "disk");
    }

    #[tokio::test]
    async fn test_list_archive_request_serialization() {
        let request = ListArchiveRequest {
            address: "0x123".to_string(),
            path: Some("folder/".to_string()),
            identity_filter: None,
        };
        let json = serde_json::to_string(&request).unwrap();
        let deserialized: ListArchiveRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.address, "0x123");
        assert_eq!(deserialized.path, Some("folder/".to_string()));
    }

    #[tokio::test]
    async fn test_get_archive_request_serialization() {
        let request = GetArchiveRequest {
            address: "0x123".to_string(),
            path: "file.txt".to_string(),
            identity_filter: None,
        };
        let json = serde_json::to_string(&request).unwrap();
        let deserialized: GetArchiveRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.address, "0x123");
        assert_eq!(deserialized.path, "file.txt");
    }

    #[tokio::test]
    async fn test_push_archive_request_serialization() {
        let request = PushArchiveRequest {
            address: "0x123".to_string(),
            store_type: "network".to_string(),
        };
        let json = serde_json::to_string(&request).unwrap();
        let deserialized: PushArchiveRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.address, "0x123");
        assert_eq!(deserialized.store_type, "network");
    }
}
