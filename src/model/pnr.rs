use std::collections::HashMap;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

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

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct PnrRecord {
    pub address: String,
    pub record_type: PnrRecordType,
    pub ttl: u64,
}

impl PnrRecord {
    pub fn new(address: String, record_type: PnrRecordType, ttl: u64) -> Self {
        Self { address, record_type, ttl }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub enum PnrRecordType {
    A, X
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
}
