#![allow(dead_code)]

use rmcp::{handler::server::wrapper::Parameters, schemars, tool, tool_router, ErrorData};
use rmcp::model::{CallToolResult, ErrorCode};
use rmcp::schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use crate::controller::StoreType;
use crate::error::identity_error::IdentityError;
use crate::service::identity_service::{Claims, IdentityRequest};
use crate::tool::McpTool;

#[derive(Debug, Deserialize, JsonSchema)]
struct CreateIdentityRequest {
    #[schemars(description = "ML-DSA-65 public key of the next key, as hex. Send this or next_seed")]
    next_public_key: Option<String>,
    #[schemars(description = "Seed of the next key, as it will be given to --app-private-seed. Only its public key is used: it is not stored")]
    next_seed: Option<String>,
    #[schemars(description = "What to share, by key, e.g. {\"nickname\": \"alice\", \"website\": \"anttp://alice\"}. It is public and can never be deleted")]
    claims: Option<Claims>,
    #[schemars(description = "Store the document on disk or network (default: network). memory is deprecated, and is the same as disk")]
    store_type: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct RotateIdentityRequest {
    #[schemars(description = "Address of the identity, or of any document of its chain")]
    address: String,
    #[schemars(description = "ML-DSA-65 public key of the key after this one, as hex. Send this or next_seed")]
    next_public_key: Option<String>,
    #[schemars(description = "Seed of the key after this one. Only its public key is used: it is not stored")]
    next_seed: Option<String>,
    #[schemars(description = "What to share in the new document, by key. It is public and can never be deleted")]
    claims: Option<Claims>,
    #[schemars(description = "Addresses of earlier documents of the chain whose keys must no longer be trusted")]
    compromised: Option<Vec<String>>,
    #[schemars(description = "Store the document and its pointer on disk or network (default: network). memory is deprecated, and is the same as disk")]
    store_type: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ResolveIdentityRequest {
    #[schemars(description = "Address of the identity, or of any document of its chain")]
    address: String,
    #[schemars(description = "disk only looks up pointers in the local cache (default: network). memory is deprecated, and is the same as disk")]
    store_type: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct GetAppIdentityRequest {
    #[schemars(description = "disk only looks up pointers in the local cache (default: network). memory is deprecated, and is the same as disk")]
    store_type: Option<String>,
}

impl From<IdentityError> for ErrorData {
    fn from(error: IdentityError) -> Self {
        use actix_web::ResponseError;
        let code = match error.status_code().as_u16() {
            400 => ErrorCode::INVALID_PARAMS,
            404 => ErrorCode::RESOURCE_NOT_FOUND,
            _ => ErrorCode::INTERNAL_ERROR,
        };
        ErrorData::new(code, error.to_string(), None)
    }
}

fn store_type(store_type: Option<String>) -> StoreType {
    StoreType::from(store_type.unwrap_or_default())
}

#[tool_router(router = identity_tool_router, vis = "pub")]
impl McpTool {

    #[tool(description = "Create an identity: a document holding the public key of the app key, which commits to the next key so that it can be rotated. \
        Its address is the identity, which signatures can be verified with. Only use it with a fresh app seed: never when AntTP runs with \
        the next seed of an existing identity, which must be rotated with rotate_identity instead, or that identity's chain breaks for good")]
    async fn create_identity(
        &self,
        Parameters(CreateIdentityRequest { next_public_key, next_seed, claims, store_type: store }): Parameters<CreateIdentityRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        let request = IdentityRequest { next_public_key, next_seed, claims: claims.unwrap_or_default(), compromised: vec![] };
        Ok(CallToolResult::structured(json!(self.identity_service.create_identity(request, store_type(store)).await?)))
    }

    #[tool(description = "Rotate an identity to the app key, which must be the next key of its newest document (run AntTP with the next seed as its app seed). \
        Earlier documents can be marked as compromised")]
    async fn rotate_identity(
        &self,
        Parameters(RotateIdentityRequest { address, next_public_key, next_seed, claims, compromised, store_type: store }): Parameters<RotateIdentityRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        let request = IdentityRequest { next_public_key, next_seed, claims: claims.unwrap_or_default(), compromised: compromised.unwrap_or_default() };
        Ok(CallToolResult::structured(json!(self.identity_service.rotate_identity(address, request, store_type(store)).await?)))
    }

    #[tool(description = "Resolve an identity document: follow its chain to the identity and the newest document, check every link, \
        and return the key status of the document (current, superseded, compromised or unresolved)")]
    async fn resolve_identity(
        &self,
        Parameters(ResolveIdentityRequest { address, store_type: store }): Parameters<ResolveIdentityRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(CallToolResult::structured(json!(self.identity_service.resolve_identity(address, store_type(store)).await?)))
    }

    #[tool(description = "Get the identity document of the app key, found from the pointer at its own address")]
    async fn get_app_identity(
        &self,
        Parameters(GetAppIdentityRequest { store_type: store }): Parameters<GetAppIdentityRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(CallToolResult::structured(json!(self.identity_service.get_app_identity(store_type(store)).await?)))
    }
}
