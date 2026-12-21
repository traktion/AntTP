//! Identity documents (#349): immutable chunks that hold a signer's public key, and commit to the
//! next key before it is used, so that the key can be rotated.
//!
//! A document is stored as JSON, holding the exact text that was signed and its signature:
//!
//! ```json
//! {"content":"{\"type\":\"anttp.identity.document.v1\",\"public_key\":\"…\",…}","signature":"…"}
//! ```
//!
//! The content is kept as the text that was signed, so that no canonical form of JSON is needed to
//! check the signature. It is signed by its own `public_key`, with an ML-DSA context of its own.

use ant_core::data::{ml_dsa_65, pointer_address, MlDsaPublicKey, MlDsaSecretKey, XorName};
use bytes::Bytes;
use saorsa_pqc::api::sig::MlDsaVariant;
use saorsa_pqc::api::MlDsaSignature;
use std::collections::BTreeMap;
use serde::{Deserialize, Deserializer, Serialize};
use serde::de::{Error as _, MapAccess, Visitor};

/// Type of the content, and the ML-DSA context it is signed with. Signatures made for anything
/// else, e.g. by `/crypto/sign`, can't be used for a document.
pub const IDENTITY_DOCUMENT_TYPE: &str = "anttp.identity.document.v1";
/// Most bytes of claims (keys and values together) a document can hold.
pub const MAX_CLAIMS_LENGTH: usize = 64 * 1024;
/// Most claims a document can hold.
pub const MAX_CLAIMS: usize = 256;
/// Most bytes of the key of a claim.
pub const MAX_CLAIM_KEY_LENGTH: usize = 256;
/// Most addresses a document can mark as compromised.
pub const MAX_COMPROMISED: usize = 256;

/// The signed content of a document. Addresses and keys are hex.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct IdentityContent {
    #[serde(rename = "type")]
    pub document_type: String,
    /// ML-DSA-65 public key of this document
    pub public_key: String,
    /// Pointer address of the next public key, where the next document will be linked from
    pub next_key_digest: String,
    /// Address of the previous document, or none for the first one
    pub previous: Option<String>,
    /// Addresses of earlier documents in the chain whose keys must no longer be trusted
    pub compromised: Vec<String>,
    /// What the signer wants to share, by key, e.g. a nickname. It is public for good
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty", deserialize_with = "unique_claims")]
    pub claims: Claims,
}

/// What the signer shares about themselves, by key, e.g. `nickname` = `alice`. Keys are unique, so
/// that a claim can be looked up by its key, and free text, so that new kinds of claim need no
/// change to the document format. A convention can grow for them, e.g. `website2` for a second
/// website. They are only what the signer says: nothing checks that they are true.
pub type Claims = BTreeMap<String, String>;

/// Reads claims, refusing a key that is repeated. JSON allows it, and most readers keep the last
/// value, but a signed document must mean one thing to every reader.
pub fn unique_claims<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Claims, D::Error> {
    struct UniqueClaims;
    impl<'de> Visitor<'de> for UniqueClaims {
        type Value = Claims;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("an object of claims, with unique keys and text values")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Claims, A::Error> {
            let mut claims = Claims::new();
            while let Some((key, value)) = map.next_entry::<String, String>()? {
                if claims.contains_key(&key) {
                    return Err(A::Error::custom(format!("the claim [{}] is repeated", key)));
                }
                claims.insert(key, value);
            }
            Ok(claims)
        }
    }
    deserializer.deserialize_map(UniqueClaims)
}

/// Checks the limits of claims.
pub fn check_claims(claims: &Claims) -> Result<(), String> {
    if claims.len() > MAX_CLAIMS {
        return Err(format!("there are more than {} claims", MAX_CLAIMS));
    }
    if let Some(key) = claims.keys().find(|key| key.is_empty() || key.len() > MAX_CLAIM_KEY_LENGTH) {
        return Err(format!("the key of a claim must be 1 to {} bytes, not {}", MAX_CLAIM_KEY_LENGTH, key.len()));
    }
    let length: usize = claims.iter().map(|(key, value)| key.len() + value.len()).sum();
    if length > MAX_CLAIMS_LENGTH {
        return Err(format!("the claims are longer than {} bytes", MAX_CLAIMS_LENGTH));
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SignedDocument {
    /// The content, as the exact text that was signed
    content: String,
    /// ML-DSA-65 signature of the content, as hex
    signature: String,
}

/// Why some data is not an identity document.
#[derive(Debug, thiserror::Error, PartialEq)]
#[error("{0}")]
pub struct InvalidDocument(pub String);

/// An identity document, read from its chunk. Its signature is checked separately, with
/// [`IdentityDocument::is_signed_by_own_key`].
#[derive(Clone)]
pub struct IdentityDocument {
    pub address: XorName,
    pub content: IdentityContent,
    pub public_key: MlDsaPublicKey,
    pub next_key_digest: XorName,
    pub previous: Option<XorName>,
    pub compromised: Vec<XorName>,
    signed_content: String,
    signature: MlDsaSignature,
}

impl std::fmt::Debug for IdentityDocument {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IdentityDocument").field("address", &hex::encode(self.address)).field("content", &self.content).finish()
    }
}

impl IdentityDocument {
    /// The content of a document holding `public_key`, for the next key `next_public_key`.
    pub fn content(public_key: &MlDsaPublicKey, next_public_key: &MlDsaPublicKey, previous: Option<XorName>,
                   compromised: Vec<XorName>, claims: Claims) -> IdentityContent {
        IdentityContent {
            document_type: IDENTITY_DOCUMENT_TYPE.to_string(),
            public_key: hex::encode(public_key.to_bytes()),
            next_key_digest: hex::encode(pointer_address(next_public_key)),
            previous: previous.map(hex::encode),
            compromised: compromised.into_iter().map(hex::encode).collect(),
            claims,
        }
    }

    /// Signs the content with the key it holds, returning the bytes of its chunk.
    pub fn sign(secret_key: &MlDsaSecretKey, content: &IdentityContent) -> Result<Bytes, InvalidDocument> {
        let signed_content = serde_json::to_string(content)
            .map_err(|e| InvalidDocument(format!("cannot serialise the document: {}", e)))?;
        let signature = ml_dsa_65().sign_with_context(secret_key, signed_content.as_bytes(), IDENTITY_DOCUMENT_TYPE.as_bytes())
            .map_err(|e| InvalidDocument(format!("cannot sign the document: {}", e)))?;
        let document = SignedDocument { content: signed_content, signature: hex::encode(signature.to_bytes()) };
        let bytes = serde_json::to_vec(&document)
            .map_err(|e| InvalidDocument(format!("cannot serialise the document: {}", e)))?;
        Ok(Bytes::from(bytes))
    }

    /// Reads the document stored in the chunk at `address`.
    pub fn from_chunk(address: XorName, bytes: &[u8]) -> Result<Self, InvalidDocument> {
        let document: SignedDocument = serde_json::from_slice(bytes)
            .map_err(|e| InvalidDocument(format!("[{}] is not an identity document: {}", hex::encode(address), e)))?;
        let content: IdentityContent = serde_json::from_str(&document.content)
            .map_err(|e| InvalidDocument(format!("[{}] has invalid identity document content: {}", hex::encode(address), e)))?;
        let invalid = |reason: String| InvalidDocument(format!("[{}] is not a valid identity document: {}", hex::encode(address), reason));
        if content.document_type != IDENTITY_DOCUMENT_TYPE {
            return Err(invalid(format!("its type is [{}], not [{}]", content.document_type, IDENTITY_DOCUMENT_TYPE)));
        }
        let public_key = parse_public_key(&content.public_key).map_err(invalid)?;
        let next_key_digest = parse_address(&content.next_key_digest).map_err(invalid)?;
        let previous = content.previous.as_deref().map(parse_address).transpose().map_err(invalid)?;
        let compromised = content.compromised.iter().map(|address| parse_address(address)).collect::<Result<Vec<_>, _>>().map_err(invalid)?;
        if compromised.len() > MAX_COMPROMISED {
            return Err(invalid(format!("it marks more than {} documents as compromised", MAX_COMPROMISED)));
        }
        check_claims(&content.claims).map_err(invalid)?;
        let signature = hex::decode(&document.signature).ok()
            .and_then(|bytes| MlDsaSignature::from_bytes(MlDsaVariant::MlDsa65, &bytes).ok())
            .ok_or_else(|| invalid("its signature is not an ML-DSA-65 signature".to_string()))?;
        Ok(IdentityDocument { address, content, public_key, next_key_digest, previous, compromised, signed_content: document.content, signature })
    }

    /// Whether the document is signed by the key it holds. Without this, anyone could publish a
    /// document holding someone else's key, with their own claims.
    pub fn is_signed_by_own_key(&self) -> bool {
        ml_dsa_65().verify_with_context(&self.public_key, self.signed_content.as_bytes(), &self.signature, IDENTITY_DOCUMENT_TYPE.as_bytes())
            .unwrap_or(false)
    }

    /// Pointer address of the key of this document, which the document before it must have as its
    /// `next_key_digest`.
    pub fn key_digest(&self) -> XorName {
        pointer_address(&self.public_key)
    }

    pub fn public_key_hex(&self) -> String {
        hex::encode(self.public_key.to_bytes())
    }
}

/// A 32-byte address as 64 hex characters.
pub fn parse_address(address: &str) -> Result<XorName, String> {
    let bytes = hex::decode(address).map_err(|_| format!("[{}] is not a hex address", address))?;
    bytes.try_into().map_err(|_| format!("[{}] is not a 32-byte address", address))
}

/// An ML-DSA-65 public key as hex.
pub fn parse_public_key(public_key: &str) -> Result<MlDsaPublicKey, String> {
    hex::decode(public_key).ok()
        .and_then(|bytes| MlDsaPublicKey::from_bytes(MlDsaVariant::MlDsa65, &bytes).ok())
        .ok_or_else(|| "the public key is not an ML-DSA-65 public key as hex".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ant_core::data::DataChunk;

    fn keypair(byte: u8) -> (MlDsaPublicKey, MlDsaSecretKey) {
        ml_dsa_65().generate_keypair_from_seed(&[byte; 32])
    }

    fn signed(byte: u8, previous: Option<XorName>, compromised: Vec<XorName>) -> (XorName, Bytes) {
        let (public_key, secret_key) = keypair(byte);
        let (next_public_key, _) = keypair(byte + 1);
        let content = IdentityDocument::content(&public_key, &next_public_key, previous, compromised, claims(&[("nickname", "nick"), ("website", "anttp://nick")]));
        let bytes = IdentityDocument::sign(&secret_key, &content).unwrap();
        (DataChunk::from_content(bytes.clone()).address, bytes)
    }

    #[test]
    fn test_signed_document_is_read_back() {
        let previous = [3; 32];
        let (address, bytes) = signed(1, Some(previous), vec![previous]);

        let document = IdentityDocument::from_chunk(address, &bytes).unwrap();

        assert!(document.is_signed_by_own_key());
        assert_eq!(document.address, address);
        assert_eq!(document.public_key.to_bytes(), keypair(1).0.to_bytes());
        assert_eq!(document.next_key_digest, pointer_address(&keypair(2).0));
        assert_eq!(document.key_digest(), pointer_address(&keypair(1).0));
        assert_eq!((document.previous, document.compromised.clone()), (Some(previous), vec![previous]));
        assert_eq!(document.content.claims, claims(&[("nickname", "nick"), ("website", "anttp://nick")]));
        // the public key and signature take most of it
        assert!(bytes.len() > 1952 * 2 + 3309 * 2 && bytes.len() < 12_000, "{}", bytes.len());
    }

    #[test]
    fn test_document_signed_by_another_key_is_not_signed_by_its_own() {
        let (public_key, _) = keypair(1);
        let (_, other_secret_key) = keypair(5);
        let content = IdentityDocument::content(&public_key, &keypair(2).0, None, vec![], Claims::new());
        let bytes = IdentityDocument::sign(&other_secret_key, &content).unwrap();

        assert!(!IdentityDocument::from_chunk([0; 32], &bytes).unwrap().is_signed_by_own_key());
    }

    #[test]
    fn test_changed_content_is_not_signed() {
        let (address, bytes) = signed(1, None, vec![]);
        let changed = String::from_utf8(bytes.to_vec()).unwrap().replace("nick", "kcin");

        assert!(!IdentityDocument::from_chunk(address, changed.as_bytes()).unwrap().is_signed_by_own_key());
    }

    #[test]
    fn test_signature_from_another_context_is_not_valid() {
        let (public_key, secret_key) = keypair(1);
        let content = IdentityDocument::content(&public_key, &keypair(2).0, None, vec![], Claims::new());
        let signed_content = serde_json::to_string(&content).unwrap();
        // as `/crypto/sign` signs, without a context
        let signature = ml_dsa_65().sign(&secret_key, signed_content.as_bytes()).unwrap();
        let bytes = serde_json::to_vec(&SignedDocument { content: signed_content, signature: hex::encode(signature.to_bytes()) }).unwrap();

        assert!(!IdentityDocument::from_chunk([0; 32], &bytes).unwrap().is_signed_by_own_key());
    }

    #[test]
    fn test_invalid_documents_are_refused() {
        let (_, bytes) = signed(1, None, vec![]);
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        for invalid in [
            "not json".to_string(),
            "{}".to_string(),
            text.replace(IDENTITY_DOCUMENT_TYPE, "other.type"),
            text.replace("\\\"previous\\\":null", "\\\"previous\\\":\\\"00\\\""),
            text.replace("\\\"compromised\\\":[]", "\\\"compromised\\\":[\\\"zz\\\"]"),
            text.replace("\\\"claims\\\"", "\\\"unknown\\\""),
            // an empty key, a repeated key, and a value that is not text
            text.replace("\\\"nickname\\\":", "\\\"\\\":"),
            text.replace("\\\"website\\\":", "\\\"nickname\\\":"),
            text.replace("\\\"nick\\\"", "1"),
            text.replace("\"signature\":\"", "\"signature\":\"00"),
        ] {
            assert_ne!(invalid, text);
            assert!(IdentityDocument::from_chunk([0; 32], invalid.as_bytes()).is_err(), "{}", &invalid[..invalid.len().min(200)]);
        }
    }

    #[test]
    fn test_claims_without_any_are_left_out() {
        let content = IdentityDocument::content(&keypair(1).0, &keypair(2).0, None, vec![], Claims::new());

        assert!(!serde_json::to_string(&content).unwrap().contains("claims"));
    }

    fn claims(pairs: &[(&str, &str)]) -> Claims {
        pairs.iter().map(|(key, value)| (key.to_string(), value.to_string())).collect()
    }

    #[test]
    fn test_claim_limits() {
        assert!(check_claims(&claims(&[("email", "alice@example.com"), ("email2", "a@example.org")])).is_ok());
        assert!(check_claims(&claims(&[("", "x")])).is_err());
        assert!(check_claims(&claims(&[(&"k".repeat(MAX_CLAIM_KEY_LENGTH + 1), "x")])).is_err());
        let many: Claims = (0..=MAX_CLAIMS).map(|i| (format!("k{}", i), "v".to_string())).collect();
        assert!(check_claims(&many).is_err());
        assert!(check_claims(&claims(&[("k", &"v".repeat(MAX_CLAIMS_LENGTH))])).is_err());
        assert!(check_claims(&claims(&[("k", &"v".repeat(MAX_CLAIMS_LENGTH - 1))])).is_ok());
    }

    #[test]
    fn test_repeated_claim_is_refused() {
        #[derive(Deserialize, Debug)]
        struct Holder {
            #[serde(deserialize_with = "unique_claims")]
            #[allow(dead_code)]
            claims: Claims,
        }
        let error = serde_json::from_str::<Holder>(r#"{"claims":{"email":"a@example.com","email":"b@example.com"}}"#).unwrap_err();
        assert!(error.to_string().contains("the claim [email] is repeated"), "{}", error);
        let read = serde_json::from_str::<Holder>(r#"{"claims":{"website":"anttp://a","website2":"anttp://b"}}"#).unwrap();
        assert_eq!(read.claims, claims(&[("website", "anttp://a"), ("website2", "anttp://b")]));
    }

    #[test]
    fn test_parse_address() {
        assert_eq!(parse_address(&"ab".repeat(32)), Ok([0xab; 32]));
        assert!(parse_address(&"ab".repeat(31)).is_err());
        assert!(parse_address("not hex").is_err());
    }
}
