#![allow(dead_code)]

use std::collections::HashMap;
use rmcp::{handler::server::{
    wrapper::Parameters,
}, schemars, tool, tool_router, ErrorData};
use rmcp::model::{CallToolResult};
use rmcp::schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use crate::controller::{DataSeed, StoreType};
use crate::error::pointer_error::PointerError;
use crate::model::pnr::{PnrRecord, PnrRecordType, PnrZone, PnrZoneRecord};
use crate::service::identity_filter_service::IdentityFilter;
use crate::tool::McpTool;

#[derive(Debug, Deserialize, JsonSchema)]
struct PnrRequest {
    #[schemars(description = "Name of the PNR zone, without dots")]
    name: String,
    #[schemars(description = "Target address of the default PNR record")]
    address: String,
    #[schemars(description = "Time To Live (TTL) for the default PNR record (default: 60)")]
    ttl: u64,
    #[schemars(description = "Store PNR zone on disk or network. memory is deprecated, and is the same as disk")]
    store_type: String,
    #[schemars(description = "Namespace of the name: resolver (default), personal, or a custom seed in the format of a name")]
    data_seed: Option<String>,
    #[schemars(description = "Whether to sign the zone with the app key, which needs an identity for the app key (see create_identity). Signing publicly links the names of an author. A new zone isn't signed without it, and an update keeps whether the zone is signed unless it is set")]
    is_signed: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct UpdatePnrRequest {
    #[schemars(description = "Existing name of the PNR zone to update")]
    name: String,
    #[schemars(description = "Target address of the default PNR record")]
    address: String,
    #[schemars(description = "Time To Live (TTL) for the default PNR record (default: 60)")]
    ttl: u64,
    #[schemars(description = "Store PNR zone on disk or network. memory is deprecated, and is the same as disk")]
    store_type: String,
    #[schemars(description = "Namespace of the name: resolver (default), personal, or a custom seed in the format of a name")]
    data_seed: Option<String>,
    #[schemars(description = "Whether to sign the zone with the app key, which needs an identity for the app key (see create_identity). Signing publicly links the names of an author. A new zone isn't signed without it, and an update keeps whether the zone is signed unless it is set")]
    is_signed: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ImmutablePnrRecord {
    #[schemars(description = "Target address of an A record (64 hex characters), or the address of the first document of an identity for an ID record. Leave it out for a TXT record")]
    address: Option<String>,
    #[schemars(description = "Text of a TXT record, which is stored in the zone. It is public, and can be empty. Leave it out for an A or ID record")]
    text: Option<String>,
    #[schemars(description = "Time To Live (TTL) for the PNR record (default: 60)")]
    ttl: Option<u64>,
    #[schemars(description = "Type of the PNR record: A for an address (default), TXT for a text, or ID for an identity")]
    record_type: Option<PnrRecordType>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ImmutablePnrRequest {
    #[schemars(description = "Name of the PNR zone, without dots")]
    name: String,
    #[schemars(description = "Records of the zone, by name. The empty name is the record of the bare name, e.g. an ID record there makes http://<name>/ serve the latest document of the identity")]
    records: HashMap<String, ImmutablePnrRecord>,
    #[schemars(description = "Store PNR zone on disk or network. memory is deprecated, and is the same as disk")]
    store_type: String,
    #[schemars(description = "Namespace of the name: resolver (default), personal, or a custom seed in the format of a name")]
    data_seed: Option<String>,
    #[schemars(description = "Whether to sign the zone with the app key, which needs an identity for the app key (see create_identity). Signing publicly links the names of an author. The zone isn't signed without it")]
    is_signed: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct UpdatePnrRecordRequest {
    #[schemars(description = "Existing name of the PNR zone to update. For a name beneath it (e.g. blog.mysite), the record is beneath that name")]
    name: String,
    #[schemars(description = "Name of the PNR record to add/update")]
    record: String,
    #[schemars(description = "Target address of an A record. Leave it out for a TXT record")]
    address: Option<String>,
    #[schemars(description = "Text of a TXT record, which is stored in the zone. It is public, and can be empty. Leave it out for an A record")]
    text: Option<String>,
    #[schemars(description = "Time To Live (TTL) for the PNR record (default: 60)")]
    ttl: u64,
    #[schemars(description = "Type of the PNR record: A for an address (default), or TXT for a text. ID records are only allowed in immutable zones")]
    record_type: Option<PnrRecordType>,
    #[schemars(description = "Store PNR zone on disk or network. memory is deprecated, and is the same as disk")]
    store_type: String,
    #[schemars(description = "Namespace of the name: resolver (default), personal, or a custom seed in the format of a name")]
    data_seed: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct GetPnrRequest {
    #[schemars(description = "Name of a PNR zone, or of a record in it (e.g. blog.mysite), which returns the zone with only that record")]
    name: String,
    #[schemars(description = "Namespace of the name: resolver (default), personal, or a custom seed in the format of a name")]
    data_seed: Option<String>,
    #[schemars(description = "Verifies a signed zone. `declared` uses the identity document that the zone says signed it, which shows who signed it, but not that they are who you expect. A public key, or the address of an identity document, must also be that of the signer: an address matches zones signed by any document of the same identity. Without it, nothing is verified")]
    signer_public_key: Option<String>,
    #[schemars(description = "disk only looks up the pointers of the signer's identity in the local cache (default: network). memory is deprecated, and is the same as disk")]
    store_type: Option<String>,
    #[schemars(description = "Signed content to return: known (only that of your contacts marked as known, and your own), not-blocked (default) or all")]
    identity_filter: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct GetPnrRecordRequest {
    #[schemars(description = "Name of the PNR zone. For a name beneath it (e.g. blog.mysite), the record is beneath that name")]
    name: String,
    #[schemars(description = "Name of the PNR record, or empty for the default one")]
    record: String,
    #[schemars(description = "Namespace of the name: resolver (default), personal, or a custom seed in the format of a name")]
    data_seed: Option<String>,
    #[schemars(description = "Verifies a signed zone. `declared` uses the identity document that the zone says signed it, which shows who signed it, but not that they are who you expect. A public key, or the address of an identity document, must also be that of the signer: an address matches zones signed by any document of the same identity. Without it, nothing is verified")]
    signer_public_key: Option<String>,
    #[schemars(description = "disk only looks up the pointers of the signer's identity, or of the identity of an ID record, in the local cache (default: network). memory is deprecated, and is the same as disk")]
    store_type: Option<String>,
    #[schemars(description = "Signed content to return: known (only that of your contacts marked as known, and your own), not-blocked (default) or all")]
    identity_filter: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct PnrResponse {
    #[schemars(description = "Name of the PNR zone")]
    name: String,
    #[schemars(description = "Target address of the default PNR record")]
    address: String,
    #[schemars(description = "Time To Live (TTL) for the default PNR record (default: 60)")]
    ttl: u64,
    #[schemars(description = "Resolver pointer address")]
    resolver_address: String,
    #[schemars(description = "Personal pointer address")]
    personal_address: String,
}

impl From<PnrZone> for CallToolResult {
    fn from(pnr_zone: PnrZone) -> CallToolResult {
        CallToolResult::structured(json!(pnr_zone))
    }
}

impl From<PnrZoneRecord> for CallToolResult {
    fn from(pnr_record: PnrZoneRecord) -> CallToolResult {
        CallToolResult::structured(json!(pnr_record))
    }
}

#[tool_router(router = pnr_tool_router, vis = "pub")]
impl McpTool {

    #[tool(description = "Create PNR zone with default PNR record")]
    async fn create_pnr_zone(
        &self,
        Parameters(PnrRequest { name, address, ttl, store_type, data_seed, is_signed }): Parameters<PnrRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        let ttl_or_default = if ttl == 0 { 60 } else { ttl };
        let mut pnr_zone = PnrZone::new(
            name,
            HashMap::from([("".to_string(), PnrRecord::a(address.clone(), ttl_or_default))]),
            None,
            None
        );
        pnr_zone.is_signed = is_signed;
        Ok(self.pnr_service.create_mutable_pnr(
            pnr_zone, StoreType::from(store_type), DataSeed::for_pnr(data_seed).map_err(PointerError::from)?
        ).await?.into())
    }

    #[tool(description = "Update PNR zone with default PNR record")]
    async fn update_pnr_zone(
        &self,
        Parameters(UpdatePnrRequest { name, address, ttl, store_type, data_seed, is_signed }): Parameters<UpdatePnrRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        let ttl_or_default = if ttl == 0 { 60 } else { ttl };
        let mut pnr_zone = PnrZone::new(
            name.clone(),
            HashMap::from([("".to_string(), PnrRecord::a(address.clone(), ttl_or_default))]),
            None,
            None
        );
        pnr_zone.is_signed = is_signed;
        Ok(self.pnr_service.update_pnr(
            name, pnr_zone, StoreType::from(store_type), DataSeed::for_pnr(data_seed).map_err(PointerError::from)?
        ).await?.into())
    }

    #[tool(description = "Update or add PNR record to an existing PNR zone")]
    async fn update_pnr_record(
        &self,
        Parameters(UpdatePnrRecordRequest { name, record, address, text, ttl, record_type, store_type, data_seed }): Parameters<UpdatePnrRecordRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        let ttl_or_default = if ttl == 0 { 60 } else { ttl };
        let record_type = record_type.unwrap_or(PnrRecordType::A);
        let pnr_record = PnrRecord { address, text, record_type, ttl: ttl_or_default };
        Ok(self.pnr_service.update_pnr_record(
            name, record, pnr_record, StoreType::from(store_type), DataSeed::for_pnr(data_seed).map_err(PointerError::from)?
        ).await?.into())
    }

    #[tool(description = "Create an immutable PNR zone, which can never be changed, not even by its owner. It can have ID records, which lead to an identity")]
    async fn create_immutable_pnr_zone(
        &self,
        Parameters(ImmutablePnrRequest { name, records, store_type, data_seed, is_signed }): Parameters<ImmutablePnrRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        let records = records.into_iter().map(|(key, record)| (key, PnrRecord {
            address: record.address,
            text: record.text,
            record_type: record.record_type.unwrap_or(PnrRecordType::A),
            ttl: record.ttl.filter(|ttl| *ttl != 0).unwrap_or(60),
        })).collect();
        let mut pnr_zone = PnrZone::new(name, records, None, None);
        pnr_zone.is_signed = is_signed;
        Ok(self.pnr_service.create_immutable_pnr(
            pnr_zone, StoreType::from(store_type), DataSeed::for_pnr(data_seed).map_err(PointerError::from)?
        ).await?.into())
    }

    #[tool(description = "Get PNR zone by name. A signed zone has its signer in `signature`, with the verification result if signer_public_key is given: a valid signature shows who holds the key, not who they are")]
    async fn get_pnr_zone(
        &self,
        Parameters(GetPnrRequest { name, data_seed, signer_public_key, store_type, identity_filter }): Parameters<GetPnrRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        let data_seed = DataSeed::for_pnr(data_seed).map_err(PointerError::from)?;
        Ok(self.pnr_service.get_pnr(name, data_seed, StoreType::from(store_type.unwrap_or_default()), signer_public_key, IdentityFilter::parse(identity_filter.as_deref()).map_err(PointerError::from)?).await?.into())
    }

    #[tool(description = "Get one record of a PNR zone, with the version and signature of the zone. An ID record has its identity too, resolved to the head of its chain")]
    async fn get_pnr_record(
        &self,
        Parameters(GetPnrRecordRequest { name, record, data_seed, signer_public_key, store_type, identity_filter }): Parameters<GetPnrRecordRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        let data_seed = DataSeed::for_pnr(data_seed).map_err(PointerError::from)?;
        Ok(self.pnr_service.get_pnr_record(name, record, data_seed, StoreType::from(store_type.unwrap_or_default()), signer_public_key, IdentityFilter::parse(identity_filter.as_deref()).map_err(PointerError::from)?).await?.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_get_pnr_request_serialization() {
        let json = r#"{
            "name": "test_pnr"
        }"#;
        let request: GetPnrRequest = serde_json::from_str(json).unwrap();
        assert_eq!(request.name, "test_pnr");
    }

    #[tokio::test]
    async fn test_pnr_request_serialization() {
        let json = r#"{
            "name": "test_pnr",
            "address": "0x123",
            "ttl": 60,
            "store_type": "disk"
        }"#;
        let request: PnrRequest = serde_json::from_str(json).unwrap();
        assert_eq!(request.name, "test_pnr");
        assert_eq!(request.address, "0x123");
        assert_eq!(request.ttl, 60);
        assert_eq!(request.store_type, "disk");
    }

    #[tokio::test]
    async fn test_update_pnr_record_request_serialization() {
        let json = r#"{
            "name": "test_pnr",
            "record": "www",
            "address": "0x123",
            "ttl": 60,
            "record_type": "A",
            "store_type": "disk"
        }"#;
        let request: UpdatePnrRecordRequest = serde_json::from_str(json).unwrap();
        assert_eq!(request.name, "test_pnr");
        assert_eq!(request.record, "www");
        assert_eq!(request.address.as_deref(), Some("0x123"));
        assert_eq!(request.ttl, 60);
        assert_eq!(request.record_type, Some(PnrRecordType::A));
        assert_eq!(request.store_type, "disk");
    }

    #[tokio::test]
    async fn test_immutable_pnr_request_serialization() {
        let json = r#"{
            "name": "alice",
            "records": { "": { "address": "ab", "record_type": "ID" }, "note": { "text": "hi", "record_type": "TXT", "ttl": 30 } },
            "store_type": "disk"
        }"#;
        let request: ImmutablePnrRequest = serde_json::from_str(json).unwrap();
        assert_eq!(request.records[""].record_type, Some(PnrRecordType::ID));
        assert_eq!(request.records["note"].text.as_deref(), Some("hi"));
        assert_eq!(request.records["note"].ttl, Some(30));
    }

    #[tokio::test]
    async fn test_update_pnr_request_serialization() {
        let json = r#"{
            "name": "test_pnr",
            "address": "0x123",
            "ttl": 60,
            "store_type": "disk"
        }"#;
        let request: UpdatePnrRequest = serde_json::from_str(json).unwrap();
        assert_eq!(request.name, "test_pnr");
        assert_eq!(request.address, "0x123");
        assert_eq!(request.ttl, 60);
        assert_eq!(request.store_type, "disk");
    }
}

