use std::collections::HashMap;
use rmcp::schemars;
use rmcp::schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use crate::service::identity_service::Identity;

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct PnrZone {
    pub name: String,
    pub records: HashMap<String, PnrRecord>,
    #[schema(read_only)]
    pub resolver_address: Option<String>,
    #[schema(read_only)]
    pub personal_address: Option<String>,
    /// IDs of the commands queued to send this write to the network, to follow it with `GET /command`.
    /// Empty when nothing is sent to the network, and not set when reading.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    #[schema(read_only)]
    pub command_ids: Option<Vec<String>>,
}

impl PnrZone {
    pub fn new(name: String, records: HashMap<String, PnrRecord>, resolver_address: Option<String>, personal_address: Option<String>) -> Self {
        Self { name, records, resolver_address, personal_address, command_ids: None }
    }

    /// Adds the IDs of the commands queued to write it.
    pub fn with_command_ids(mut self, command_ids: Vec<String>) -> Self {
        self.command_ids = Some(command_ids);
        self
    }
}

/// An `A` or `ID` record has an `address`, and a `TXT` record has a `text` instead.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct PnrRecord {
    /// What an `A` record leads to: the address of an archive, file or chunk, or another name.
    /// For an `ID` record, the address of the first document of an identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// Text of a `TXT` record, which is stored in the zone itself. It can be empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    pub record_type: PnrRecordType,
    pub ttl: u64,
    /// For an `ID` record that is requested by itself: its identity, resolved to the head of its
    /// chain, so `document`, `public_key` and `key_status` are those of the head. Not stored, and not
    /// set when it could not be resolved, or when the whole zone is requested.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    #[schema(read_only)]
    pub identity: Option<Identity>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema, JsonSchema)]
pub enum PnrRecordType {
    /// An address, or another name
    A,
    /// A text, stored in the zone
    TXT,
    /// The first document of an identity, which resolves to the latest key. Only in immutable zones
    ID,
}

/// What a valid record holds.
#[derive(Debug, PartialEq, Eq)]
pub enum PnrRecordContent<'a> {
    Address(&'a str),
    Text(&'a str),
    /// The address of the first document of an identity.
    Identity(&'a str),
}

impl PnrRecord {
    pub fn a(address: String, ttl: u64) -> Self {
        Self { address: Some(address), text: None, record_type: PnrRecordType::A, ttl, identity: None }
    }

    pub fn txt(text: String, ttl: u64) -> Self {
        Self { address: None, text: Some(text), record_type: PnrRecordType::TXT, ttl, identity: None }
    }

    pub fn id(address: String, ttl: u64) -> Self {
        Self { address: Some(address), text: None, record_type: PnrRecordType::ID, ttl, identity: None }
    }

    /// The content for the type of the record, or why the record is invalid.
    pub fn content(&self) -> Result<PnrRecordContent<'_>, &'static str> {
        match (self.record_type, &self.address, &self.text) {
            (PnrRecordType::A, Some(address), None) if !address.trim().is_empty() => Ok(PnrRecordContent::Address(address)),
            (PnrRecordType::A, _, Some(_)) => Err("an A record can't have text"),
            (PnrRecordType::A, _, None) => Err("an A record needs an address"),
            (PnrRecordType::TXT, None, Some(text)) => Ok(PnrRecordContent::Text(text)),
            (PnrRecordType::TXT, Some(_), _) => Err("a TXT record can't have an address"),
            (PnrRecordType::TXT, None, None) => Err("a TXT record needs text"),
            (PnrRecordType::ID, Some(address), None) if !address.trim().is_empty() => Ok(PnrRecordContent::Identity(address)),
            (PnrRecordType::ID, _, Some(_)) => Err("an ID record can't have text"),
            (PnrRecordType::ID, _, None) => Err("an ID record needs an address"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_command_ids_are_not_written_to_the_zone() {
        // e.g. a zone sent back as it was returned from a write
        let request: PnrZone = serde_json::from_str(r#"{"name": "example", "records": {}, "command_ids": ["1"]}"#).unwrap();
        assert_eq!(request.command_ids, None);
        let zone_json = serde_json::to_value(&request).unwrap();
        assert!(zone_json.get("command_ids").is_none());

        let returned = serde_json::to_value(request.with_command_ids(vec!["2".to_string()])).unwrap();
        assert_eq!(returned["command_ids"], serde_json::json!(["2"]));
    }

    fn record(json: &str) -> PnrRecord {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn test_content_matches_the_record_type() {
        assert_eq!(record(r#"{"record_type": "A", "ttl": 1, "address": "ab"}"#).content(), Ok(PnrRecordContent::Address("ab")));
        assert_eq!(record(r#"{"record_type": "TXT", "ttl": 1, "text": "hi"}"#).content(), Ok(PnrRecordContent::Text("hi")));
        assert_eq!(record(r#"{"record_type": "TXT", "ttl": 1, "text": ""}"#).content(), Ok(PnrRecordContent::Text("")));
        assert_eq!(record(r#"{"record_type": "ID", "ttl": 1, "address": "ab"}"#).content(), Ok(PnrRecordContent::Identity("ab")));
        for invalid in [
            r#"{"record_type": "A", "ttl": 1}"#,
            r#"{"record_type": "A", "ttl": 1, "address": " "}"#,
            r#"{"record_type": "A", "ttl": 1, "text": "hi"}"#,
            r#"{"record_type": "A", "ttl": 1, "address": "ab", "text": "hi"}"#,
            r#"{"record_type": "TXT", "ttl": 1}"#,
            r#"{"record_type": "TXT", "ttl": 1, "text": null}"#,
            r#"{"record_type": "TXT", "ttl": 1, "address": "ab"}"#,
            r#"{"record_type": "TXT", "ttl": 1, "address": "ab", "text": "hi"}"#,
            r#"{"record_type": "ID", "ttl": 1}"#,
            r#"{"record_type": "ID", "ttl": 1, "address": " "}"#,
            r#"{"record_type": "ID", "ttl": 1, "text": "hi"}"#,
            r#"{"record_type": "ID", "ttl": 1, "address": "ab", "text": "hi"}"#,
        ] {
            assert!(record(invalid).content().is_err(), "{}", invalid);
        }
    }

    #[test]
    fn test_unknown_record_types_are_refused() {
        for record_type in ["X", "a", "txt", "id", "Id", "MX", ""] {
            let json = format!(r#"{{"record_type": "{}", "ttl": 1, "address": "ab"}}"#, record_type);
            assert!(serde_json::from_str::<PnrRecord>(&json).is_err(), "{}", record_type);
        }
    }

    #[test]
    fn test_unused_field_is_not_stored() {
        let json = serde_json::to_string(&[PnrRecord::a("ab".to_string(), 1), PnrRecord::txt("a \"b\"\n\u{e9}".to_string(), 2), PnrRecord::id("cd".to_string(), 3)]).unwrap();
        assert_eq!(json, r#"[{"address":"ab","record_type":"A","ttl":1},{"text":"a \"b\"\né","record_type":"TXT","ttl":2},{"address":"cd","record_type":"ID","ttl":3}]"#);
    }
}
