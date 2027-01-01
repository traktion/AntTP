//! PNR zones, stored as JSON in a chunk. Every zone, signed or not, has the same format: the
//! content as text, and its signature, which is `null` when the zone isn't signed. A signature is
//! checked against the exact text, as for identity documents, so no canonical form of JSON is needed:
//!
//! ```json
//! {"content":"{\"type\":\"anttp.pnr.zone.v1\",\"name\":\"…\",\"resolver_address\":\"…\",\"signer\":\"…\",\"records\":{…}}","signature":"…"}
//! {"content":"{\"type\":\"anttp.pnr.zone.v1\",\"name\":\"…\",\"resolver_address\":\"…\",\"signer\":null,\"records\":{…}}","signature":null}
//! ```
//!
//! A signed zone is signed by the key of the identity document at `signer`, with an ML-DSA context
//! of its own.

use std::collections::{BTreeMap, HashMap};
use ant_core::data::{ml_dsa_65, MlDsaPublicKey, MlDsaSecretKey};
use bytes::Bytes;
use rmcp::schemars;
use rmcp::schemars::JsonSchema;
use saorsa_pqc::api::sig::MlDsaVariant;
use saorsa_pqc::api::MlDsaSignature;
use serde::de::{Error as _, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use utoipa::ToSchema;
use crate::service::crypto_service::Verified;
use crate::service::identity_service::{Identity, KeyStatus};

/// Type of the signed content of a zone, and the ML-DSA context it is signed with. Signatures made
/// for anything else, e.g. by `/crypto/sign`, can't be used for a zone.
pub const PNR_ZONE_TYPE: &str = "anttp.pnr.zone.v1";

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct PnrZone {
    pub name: String,
    pub records: HashMap<String, PnrRecord>,
    #[schema(read_only)]
    pub resolver_address: Option<String>,
    #[schema(read_only)]
    pub personal_address: Option<String>,
    /// Whether the zone is signed with the app key, referring to its identity document. Set it to
    /// `true` to sign a zone, which needs an identity for the app key, and publicly links the
    /// names it signs. A zone isn't signed when created without it, and an update keeps whether
    /// the zone is signed unless it is set. Always set in responses
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_signed: Option<bool>,
    /// Version of the zone: the counter of the pointer that leads to it. Only set in responses
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    #[schema(read_only)]
    pub version: Option<u64>,
    /// Who signed the zone, and whether the signature is verified. Only set in responses, for a
    /// signed zone
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    #[schema(read_only)]
    pub signature: Option<PnrSignature>,
    /// IDs of the commands queued to send this write to the network, to follow it with `GET /commands`.
    /// Empty when nothing is sent to the network, and not set when reading.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    #[schema(read_only)]
    pub command_ids: Option<Vec<String>>,
}

impl PnrZone {
    pub fn new(name: String, records: HashMap<String, PnrRecord>, resolver_address: Option<String>, personal_address: Option<String>) -> Self {
        Self { name, records, resolver_address, personal_address, is_signed: None, version: None, signature: None, command_ids: None }
    }

    /// Sets whether the zone is to be signed, or is signed.
    pub fn with_signed(mut self, is_signed: bool) -> Self {
        self.is_signed = Some(is_signed);
        self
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
        Self { address: Some(address), text: None, record_type: PnrRecordType::A, ttl }
    }

    pub fn txt(text: String, ttl: u64) -> Self {
        Self { address: None, text: Some(text), record_type: PnrRecordType::TXT, ttl }
    }

    pub fn id(address: String, ttl: u64) -> Self {
        Self { address: Some(address), text: None, record_type: PnrRecordType::ID, ttl }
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

/// Who signed a zone, and whether the signature is verified.
///
/// A valid signature shows that the holder of the key signed the zone, not who they are: check
/// that the identity is published somewhere you already trust, e.g. the author's website.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct PnrSignature {
    /// Address of the identity document whose key signed the zone
    pub document: String,
    /// Address of the first document of the signer's identity, if its chain could be followed back to it
    pub identity: Option<String>,
    /// Address of the newest document of the signer's identity, as far as it could be followed
    pub head: Option<String>,
    /// `true` or `false`, or `pending` when the signature and the chain of the identity are valid,
    /// but the status of its key could not be found. Not set when writing, or when reading without
    /// a signer to verify with
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified: Option<Verified>,
    /// Status of the key of the signer's document: current, superseded, compromised or unresolved.
    /// Not set when reading without a signer to verify with
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_status: Option<KeyStatus>,
    /// Why the zone is not verified
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invalid_reason: Option<String>,
}

impl PnrSignature {
    /// The signer that a zone declares, when its signature is not to be verified.
    pub fn unverified(document: String) -> Self {
        PnrSignature { document, identity: None, head: None, verified: None, key_status: None, invalid_reason: None }
    }
}

/// A record of a zone, with the version and signature of the zone.
#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct PnrZoneRecord {
    #[serde(flatten)]
    pub record: PnrRecord,
    /// Whether the zone is signed
    pub is_signed: bool,
    /// Version of the zone: the counter of the pointer that leads to it
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u64>,
    /// Who signed the zone, and whether the signature is verified, for a signed zone
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<PnrSignature>,
    /// For an `ID` record: its identity, resolved to the head of its chain, so `document`,
    /// `public_key` and `key_status` are those of the head. Not set when it could not be resolved
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<Identity>,
}

/// The content of a zone, which is signed for a signed zone.
#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct ZoneContent {
    #[serde(rename = "type")]
    zone_type: String,
    name: String,
    /// Pointer that the name is derived to in its namespace, so the zone can't be copied to another name
    resolver_address: String,
    /// Address of the identity document whose key signs the zone, or `None` if it isn't signed
    signer: Option<String>,
    #[serde(deserialize_with = "unique_records")]
    records: BTreeMap<String, PnrRecord>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredZone {
    /// The content, as the exact text that was signed
    content: String,
    /// ML-DSA-65 signature of the content, as hex, or `None` (or empty) if the zone isn't signed
    signature: Option<String>,
}

/// Reads records, refusing a key that is repeated: a signed zone must mean one thing to every reader.
fn unique_records<'de, D: Deserializer<'de>>(deserializer: D) -> Result<BTreeMap<String, PnrRecord>, D::Error> {
    struct UniqueRecords;
    impl<'de> Visitor<'de> for UniqueRecords {
        type Value = BTreeMap<String, PnrRecord>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("an object of records, with unique keys")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut records = BTreeMap::new();
            while let Some((key, record)) = map.next_entry::<String, PnrRecord>()? {
                if records.insert(key.clone(), record).is_some() {
                    return Err(A::Error::custom(format!("the record [{}] is repeated", key)));
                }
            }
            Ok(records)
        }
    }
    deserializer.deserialize_map(UniqueRecords)
}

/// The signature of a signed zone chunk. It is checked separately, with [`ZoneSignature::is_signed_by`].
#[derive(Clone)]
pub struct ZoneSignature {
    /// Pointer that the name of the zone is derived to, as signed
    pub resolver_address: String,
    /// Address of the identity document whose key signed the zone
    pub signer: String,
    signed_content: String,
    signature: MlDsaSignature,
}

impl std::fmt::Debug for ZoneSignature {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ZoneSignature").field("resolver_address", &self.resolver_address).field("signer", &self.signer).finish()
    }
}

impl ZoneSignature {
    /// Whether the zone was signed by `public_key`, for a zone.
    pub fn is_signed_by(&self, public_key: &MlDsaPublicKey) -> bool {
        ml_dsa_65().verify_with_context(public_key, self.signed_content.as_bytes(), &self.signature, PNR_ZONE_TYPE.as_bytes())
            .unwrap_or(false)
    }
}

/// A zone, read from its chunk.
#[derive(Debug)]
pub struct ZoneChunk {
    pub name: String,
    pub records: HashMap<String, PnrRecord>,
    /// Set if the zone is signed
    pub signature: Option<ZoneSignature>,
}

impl ZoneChunk {
    /// Reads a zone chunk, signed or not. A signature is not checked.
    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        let chunk: StoredZone = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        let content: ZoneContent = serde_json::from_str(&chunk.content)
            .map_err(|e| format!("the content of the zone is invalid: {}", e))?;
        if content.zone_type != PNR_ZONE_TYPE {
            return Err(format!("the type of the zone is [{}], not [{}]", content.zone_type, PNR_ZONE_TYPE));
        }
        let signature = match (content.signer, chunk.signature.filter(|signature| !signature.is_empty())) {
            (None, None) => None,
            (Some(signer), Some(signature)) => {
                let signature = hex::decode(&signature).ok()
                    .and_then(|bytes| MlDsaSignature::from_bytes(MlDsaVariant::MlDsa65, &bytes).ok())
                    .ok_or_else(|| "the signature of the zone is not an ML-DSA-65 signature".to_string())?;
                Some(ZoneSignature { resolver_address: content.resolver_address, signer, signed_content: chunk.content, signature })
            }
            (Some(_), None) => return Err("the zone names a signer, but has no signature".to_string()),
            (None, Some(_)) => return Err("the zone has a signature, but names no signer".to_string()),
        };
        Ok(ZoneChunk { name: content.name, records: content.records.into_iter().collect(), signature })
    }

    /// The bytes of the chunk of a zone, signed if `signer` is given: the secret key of the identity
    /// document, and its address. `resolver_address` is the pointer that the name is derived to in
    /// its namespace.
    pub fn write(name: &str, records: &HashMap<String, PnrRecord>, resolver_address: &str, signer: Option<(&MlDsaSecretKey, &str)>) -> Result<Bytes, String> {
        let content = ZoneContent {
            zone_type: PNR_ZONE_TYPE.to_string(),
            name: name.to_string(),
            resolver_address: resolver_address.to_string(),
            signer: signer.map(|(_, signer)| signer.to_string()),
            records: records.iter().map(|(key, record)| (key.clone(), record.clone())).collect(),
        };
        let content = serde_json::to_string(&content).map_err(|e| format!("cannot serialise the zone: {}", e))?;
        let signature = match signer {
            Some((secret_key, _)) => Some(hex::encode(ml_dsa_65().sign_with_context(secret_key, content.as_bytes(), PNR_ZONE_TYPE.as_bytes())
                .map_err(|e| format!("cannot sign the zone: {}", e))?.to_bytes())),
            None => None,
        };
        serde_json::to_vec(&StoredZone { content, signature }).map(Bytes::from).map_err(|e| format!("cannot serialise the zone: {}", e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keypair(seed: u8) -> (MlDsaPublicKey, MlDsaSecretKey) {
        ml_dsa_65().generate_keypair_from_seed(&[seed; 32])
    }

    fn records() -> HashMap<String, PnrRecord> {
        HashMap::from([("".to_string(), PnrRecord::a("ab".repeat(32), 60)), ("about".to_string(), PnrRecord::txt("hello".to_string(), 30))])
    }

    const RESOLVER: &str = "0000000000000000000000000000000000000000000000000000000000000001";
    const SIGNER: &str = "0000000000000000000000000000000000000000000000000000000000000002";

    #[test]
    fn test_signed_zone_round_trip() {
        let (public_key, secret_key) = keypair(1);
        let bytes = ZoneChunk::write("mycat", &records(), RESOLVER, Some((&secret_key, SIGNER))).unwrap();
        // the records are only in the signed content
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json.as_object().unwrap().keys().collect::<Vec<_>>(), ["content", "signature"]);

        let zone = ZoneChunk::parse(&bytes).unwrap();
        assert_eq!((zone.name.as_str(), zone.records.len()), ("mycat", 2));
        assert_eq!(zone.records["about"].text.as_deref(), Some("hello"));
        let signature = zone.signature.unwrap();
        assert_eq!((signature.resolver_address.as_str(), signature.signer.as_str()), (RESOLVER, SIGNER));
        assert!(signature.is_signed_by(&public_key));
        assert!(!signature.is_signed_by(&keypair(2).0));
    }

    #[test]
    fn test_unsigned_zone_round_trip() {
        let bytes = ZoneChunk::write("mycat", &records(), RESOLVER, None).unwrap();
        // the same format as a signed zone, with no signer or signature
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json.as_object().unwrap().keys().collect::<Vec<_>>(), ["content", "signature"]);
        assert!(json["signature"].is_null());
        let content: serde_json::Value = serde_json::from_str(json["content"].as_str().unwrap()).unwrap();
        assert_eq!((content["type"].as_str(), content["resolver_address"].as_str()), (Some(PNR_ZONE_TYPE), Some(RESOLVER)));
        assert!(content["signer"].is_null());

        let zone = ZoneChunk::parse(&bytes).unwrap();
        assert_eq!((zone.name.as_str(), zone.records.len(), zone.signature.is_none()), ("mycat", 2, true));
        assert_eq!(zone.records["about"].text.as_deref(), Some("hello"));
        // an empty signature is no signature
        let empty = serde_json::to_vec(&StoredZone { content: json["content"].as_str().unwrap().to_string(), signature: Some(String::new()) }).unwrap();
        assert!(ZoneChunk::parse(&empty).unwrap().signature.is_none());
    }

    #[test]
    fn test_signer_and_signature_go_together() {
        let (_, secret_key) = keypair(1);
        let signed: StoredZone = serde_json::from_slice(&ZoneChunk::write("mycat", &records(), RESOLVER, Some((&secret_key, SIGNER))).unwrap()).unwrap();
        let unsigned: StoredZone = serde_json::from_slice(&ZoneChunk::write("mycat", &records(), RESOLVER, None).unwrap()).unwrap();
        let no_signature = serde_json::to_vec(&StoredZone { content: signed.content, signature: None }).unwrap();
        assert!(ZoneChunk::parse(&no_signature).unwrap_err().contains("no signature"));
        let no_signer = serde_json::to_vec(&StoredZone { content: unsigned.content, signature: signed.signature }).unwrap();
        assert!(ZoneChunk::parse(&no_signer).unwrap_err().contains("no signer"));
    }

    #[test]
    fn test_old_unsigned_format_is_refused() {
        // as stored before zones could be signed
        assert!(ZoneChunk::parse(br#"{"name":"mycat","records":{"":{"address":"ab","record_type":"A","ttl":1}},"resolver_address":null,"personal_address":null}"#).is_err());
    }

    fn resigned(bytes: &[u8], change: impl FnOnce(&mut serde_json::Value), sign: impl FnOnce(&str) -> String) -> Vec<u8> {
        let chunk: StoredZone = serde_json::from_slice(bytes).unwrap();
        let mut content: serde_json::Value = serde_json::from_str(&chunk.content).unwrap();
        change(&mut content);
        let content = content.to_string();
        let signature = sign(&content);
        serde_json::to_vec(&StoredZone { content, signature: Some(signature) }).unwrap()
    }

    #[test]
    fn test_changed_records_are_not_signed() {
        let (public_key, secret_key) = keypair(1);
        let bytes = ZoneChunk::write("mycat", &records(), RESOLVER, Some((&secret_key, SIGNER))).unwrap();
        let original: StoredZone = serde_json::from_slice(&bytes).unwrap();
        let changed = resigned(&bytes, |content| content["records"]["about"]["text"] = "bye".into(), |_| original.signature.clone().unwrap());
        let zone = ZoneChunk::parse(&changed).unwrap();
        assert_eq!(zone.records["about"].text.as_deref(), Some("bye"));
        assert!(!zone.signature.unwrap().is_signed_by(&public_key));
    }

    #[test]
    fn test_signature_from_another_context_is_not_valid() {
        let (public_key, secret_key) = keypair(1);
        let bytes = ZoneChunk::write("mycat", &records(), RESOLVER, Some((&secret_key, SIGNER))).unwrap();
        // as `/crypto/sign` signs, without a context, and as identity documents are signed
        let without_context = resigned(&bytes, |_| {}, |content| hex::encode(ml_dsa_65().sign(&secret_key, content.as_bytes()).unwrap().to_bytes()));
        assert!(!ZoneChunk::parse(&without_context).unwrap().signature.unwrap().is_signed_by(&public_key));
        let identity_context = resigned(&bytes, |_| {}, |content| hex::encode(ml_dsa_65()
            .sign_with_context(&secret_key, content.as_bytes(), crate::model::identity::IDENTITY_DOCUMENT_TYPE.as_bytes()).unwrap().to_bytes()));
        assert!(!ZoneChunk::parse(&identity_context).unwrap().signature.unwrap().is_signed_by(&public_key));
    }

    #[test]
    fn test_invalid_signed_zones_are_refused() {
        let (_, secret_key) = keypair(1);
        let bytes = ZoneChunk::write("mycat", &records(), RESOLVER, Some((&secret_key, SIGNER))).unwrap();
        let sign = |content: &str| hex::encode(ml_dsa_65().sign_with_context(&secret_key, content.as_bytes(), PNR_ZONE_TYPE.as_bytes()).unwrap().to_bytes());
        let other_type = resigned(&bytes, |content| content["type"] = "anttp.identity.document.v1".into(), sign);
        assert!(ZoneChunk::parse(&other_type).is_err());
        let unknown_field = resigned(&bytes, |content| content["extra"] = "x".into(), sign);
        assert!(ZoneChunk::parse(&unknown_field).is_err());

        // a repeated record would mean different things to different readers
        let chunk: StoredZone = serde_json::from_slice(&bytes).unwrap();
        let repeated = chunk.content.replacen(r#""records":{"#, r#""records":{"about":{"text":"bye","record_type":"TXT","ttl":1},"#, 1);
        let repeated = serde_json::to_vec(&StoredZone { signature: Some(sign(&repeated)), content: repeated }).unwrap();
        assert!(ZoneChunk::parse(&repeated).unwrap_err().contains("repeated"));

        let bad_signature = serde_json::to_vec(&StoredZone { content: chunk.content.clone(), signature: Some("ab".to_string()) }).unwrap();
        assert!(ZoneChunk::parse(&bad_signature).is_err());
    }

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
