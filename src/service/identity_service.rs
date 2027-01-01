//! Identity documents (#349), which hold a signer's public key at a short address, and can be
//! rotated to a new key. See `docs/data_types/identity.md`.
//!
//! The first document (D0) is the identity. Each document commits to the next key by its pointer
//! address (`next_key_digest`). The next document is linked from a final pointer at that address,
//! which only the holder of the next key can create, and links back to the one before it with
//! `previous`:
//!
//! ```text
//! D0 --next_key_digest--> pointer owned by K1 (final) --> D1 --next_key_digest--> ...
//! D0 <--previous-- D1 <--previous-- D2 ...
//! ```

use std::collections::{BTreeMap, HashMap, HashSet};
use actix_web::web::Data;
use ant_core::data::{DataChunk, MlDsaPublicKey, MlDsaSecretKey, XorName};
use bytes::Bytes;
use log::{info, warn};
use mockall_double::double;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
#[double]
use crate::client::ChunkCachingClient;
use crate::config::anttp_config::AntTpConfig;
use crate::controller::StoreType;
use crate::error::GetError;
use crate::error::chunk_error::ChunkError;
use crate::error::identity_error::IdentityError;
use crate::error::pointer_error::PointerError;
use crate::model::identity::{check_claims, parse_address, parse_public_key, IdentityContent, IdentityDocument, MAX_COMPROMISED};
pub use crate::model::identity::Claims;
use crate::model::identity::unique_claims;
use crate::service::crypto_service::{Crypto, CryptoService, Verified};
use crate::service::pointer_service::PointerService;

/// Most documents followed in a chain, either way.
pub const MAX_CHAIN_LENGTH: usize = 256;

/// Given as the signer to verify with the signer that the signed content declares: the identity
/// document that the index of an archive has for a file, or that a PNR zone was signed by. It shows
/// who signed it, not that they are who the reader expects.
pub const DECLARED_SIGNER: &str = "declared";

/// The signer that a reader wants a signature to be verified with.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SignerCheck<'a> {
    /// Whoever the content declares
    Declared,
    /// This public key, or address of an identity document
    Expected(&'a str),
}

impl<'a> SignerCheck<'a> {
    /// Reads `x-signer-public-key`, or `signer_public_key` over gRPC and MCP. An empty one is
    /// treated as not sent, so nothing is verified.
    pub fn parse(signer: &'a str) -> Option<Self> {
        match signer.trim() {
            "" => None,
            signer if signer.eq_ignore_ascii_case(DECLARED_SIGNER) => Some(SignerCheck::Declared),
            signer => Some(SignerCheck::Expected(signer)),
        }
    }
}

/// Whether the key of a document is still trusted.
#[derive(Serialize, Deserialize, ToSchema, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum KeyStatus {
    /// The pointer at its `next_key_digest` was not found, as far as could be seen
    Current,
    /// A later document follows it, and no document marks it as compromised
    Superseded,
    /// A later document lists it in `compromised`
    Compromised,
    /// A pointer or document could not be looked up, so the status isn't known
    Unresolved,
}

impl std::fmt::Display for KeyStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            KeyStatus::Current => "current",
            KeyStatus::Superseded => "superseded",
            KeyStatus::Compromised => "compromised",
            KeyStatus::Unresolved => "unresolved",
        })
    }
}

/// A request to create an identity, or rotate one. The next key is given as its public key, or as
/// the seed it is derived from, as `--app-private-seed` derives the app key. A seed is only used to
/// find its public key: it is not stored or logged.
#[derive(Serialize, Deserialize, ToSchema, Clone, Debug, Default)]
pub struct IdentityRequest {
    /// ML-DSA-65 public key of the next key, as hex (3,904 characters)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_public_key: Option<String>,
    /// Seed of the next key, as given to `--app-private-seed` when it is used. Only its public key
    /// is used. Keep it offline until it is needed, as whoever has it can rotate the identity
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_seed: Option<String>,
    /// What to share, by key, e.g. `{"nickname": "alice", "website": "anttp://alice"}`. Keys are
    /// unique. They are public and can never be deleted (at most 256 claims, of 64 KiB in all)
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty", deserialize_with = "unique_claims")]
    #[schema(value_type = HashMap<String, String>, example = json!({ "nickname": "alice", "website": "anttp://alice" }))]
    pub claims: Claims,
    /// When rotating: addresses of earlier documents in the chain whose keys must no longer be trusted
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub compromised: Vec<String>,
}

/// An identity document, and where it is in its chain.
#[derive(Serialize, Deserialize, ToSchema, Clone, Debug, PartialEq)]
pub struct Identity {
    /// Address of the first document of the chain, which is the identity. Not set if the chain
    /// could not be followed back to it
    pub identity: Option<String>,
    /// Address of the requested document
    pub document: String,
    /// Address of the newest document of the chain, as far as it could be followed
    pub head: Option<String>,
    /// Status of the key of the requested document
    pub key_status: KeyStatus,
    /// Whether every link that was followed is valid. A broken link is not followed past
    pub valid: bool,
    /// Why the chain is not valid
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invalid_reason: Option<String>,
    /// Addresses of the documents of the chain, from the identity to the head, as far as they were followed
    pub chain: Vec<String>,
    /// ML-DSA-65 public key of the requested document, as hex
    pub public_key: String,
    /// Pointer address of the next key of the requested document
    pub next_key_digest: String,
    /// Address of the document before the requested one
    pub previous: Option<String>,
    /// Addresses of earlier documents that the requested one marks as compromised
    pub compromised: Vec<String>,
    /// What the signer shares in the requested document, by key
    #[schema(value_type = HashMap<String, String>)]
    pub claims: Claims,
    /// IDs of the commands queued to send this write to the network, to follow it with `GET /commands`.
    /// Not set when reading.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    #[schema(read_only)]
    pub command_ids: Option<Vec<String>>,
}

/// The identities configured on this AntTP instance.
#[derive(Serialize, Deserialize, ToSchema, Debug, Clone, PartialEq)]
pub struct IdentityList {
    pub items: Vec<Identity>,
}

/// How pointers are looked up: memory and disk writes are not published, so only the cache is
/// checked for them, as for PNR names.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Lookup {
    Network,
    Cache,
}

impl From<&StoreType> for Lookup {
    fn from(store_type: &StoreType) -> Self {
        if *store_type == StoreType::Network { Lookup::Network } else { Lookup::Cache }
    }
}

enum Fetched<T> {
    Found(T),
    NotFound,
    /// The lookup failed, e.g. a timeout
    Failed(String),
}

/// Why a chain was not followed further.
enum Stop {
    /// A link is broken, for this reason
    Invalid(String),
    /// A pointer or document could not be looked up
    Unresolved,
}

fn chain_too_long() -> Stop {
    Stop::Invalid(format!("the chain is longer than {} documents", MAX_CHAIN_LENGTH))
}

/// A chain, followed from a requested document.
struct Resolution {
    requested: IdentityDocument,
    /// From the identity to the head, as far as it was followed
    chain: Vec<IdentityDocument>,
    /// Where the requested document is in `chain`, if it was reached
    requested_index: Option<usize>,
    /// The first document, if the chain was followed back to it
    identity: Option<XorName>,
    invalid_reason: Option<String>,
    /// A pointer or document could not be looked up
    unresolved: bool,
}

impl Resolution {
    /// A chain that was just written, from the identity to the new head, which is requested.
    fn new_head(chain: Vec<IdentityDocument>) -> Self {
        let requested = chain.last().expect("a chain has a head").clone();
        Resolution {
            identity: Some(chain[0].address), requested_index: Some(chain.len() - 1), chain,
            requested, invalid_reason: None, unresolved: false,
        }
    }

    fn stop(&mut self, stop: Stop) {
        match stop {
            Stop::Invalid(reason) => self.invalid_reason = Some(reason),
            Stop::Unresolved => self.unresolved = true,
        }
    }

    fn key_status(&self) -> KeyStatus {
        let Some(index) = self.requested_index else { return KeyStatus::Unresolved };
        let address = self.requested.address;
        if self.chain[index + 1..].iter().any(|later| later.compromised.contains(&address)) {
            KeyStatus::Compromised
        } else if self.unresolved {
            KeyStatus::Unresolved
        } else if index + 1 < self.chain.len() || self.invalid_reason.is_some() {
            // a broken link after it still shows that the next key was used
            KeyStatus::Superseded
        } else {
            KeyStatus::Current
        }
    }

    fn head(&self) -> Option<&IdentityDocument> {
        self.chain.last()
    }

    fn to_identity(&self) -> Identity {
        let requested = &self.requested;
        Identity {
            identity: self.identity.map(hex::encode),
            document: hex::encode(requested.address),
            head: self.head().map(|head| hex::encode(head.address)),
            key_status: self.key_status(),
            valid: self.invalid_reason.is_none(),
            invalid_reason: self.invalid_reason.clone(),
            chain: self.chain.iter().map(|document| hex::encode(document.address)).collect(),
            public_key: requested.content.public_key.clone(),
            next_key_digest: requested.content.next_key_digest.clone(),
            previous: requested.content.previous.clone(),
            compromised: requested.content.compromised.clone(),
            claims: requested.content.claims.clone(),
            command_ids: None,
        }
    }
}

/// Whether a signature by the key of `identity` is verified: it must be valid, and so must the
/// chain of the identity, and the key must not be compromised. It is pending if the status of the
/// key could not be found.
fn verified(identity: &Identity, is_signed: bool) -> Verified {
    if !is_signed || !identity.valid || identity.key_status == KeyStatus::Compromised {
        Verified::False
    } else if identity.key_status == KeyStatus::Unresolved {
        Verified::Pending
    } else {
        Verified::True
    }
}

/// The result of verifying a signature by the key of an identity document.
#[derive(Debug, Clone)]
pub struct SignerVerification {
    /// The identity document, if it could be read
    pub identity: Option<Identity>,
    pub verified: Verified,
    pub key_status: KeyStatus,
    /// Why the signature is not verified
    pub invalid_reason: Option<String>,
}

#[derive(Clone)]
pub struct IdentityService {
    chunk_caching_client: ChunkCachingClient,
    pointer_service: Data<PointerService>,
    crypto_service: CryptoService,
    ant_tp_config: AntTpConfig,
}

impl IdentityService {
    pub fn new(chunk_caching_client: ChunkCachingClient, pointer_service: Data<PointerService>, crypto_service: CryptoService, ant_tp_config: AntTpConfig) -> Self {
        IdentityService { chunk_caching_client, pointer_service, crypto_service, ant_tp_config }
    }

    /// A service that can only verify with public keys, as it can't look anything up.
    #[cfg(test)]
    pub fn without_lookups(ant_tp_config: AntTpConfig) -> Self {
        use crate::client::pointer_caching_client::MockPointerCachingClient;
        use crate::service::resolver_service::MockResolverService;
        let pointer_service = PointerService::new(MockPointerCachingClient::default(), ant_tp_config.clone(), MockResolverService::default());
        IdentityService::new(ChunkCachingClient::default(), Data::new(pointer_service), CryptoService::new(ant_tp_config.clone()), ant_tp_config)
    }

    /// Creates an identity: a first document holding the app key, which commits to the next key.
    pub async fn create_identity(&self, request: IdentityRequest, store_type: StoreType) -> Result<Identity, IdentityError> {
        let (app_public_key, app_secret_key) = self.app_keypair()?;
        if !request.compromised.is_empty() {
            return Err(IdentityError::InvalidRequest("a new identity has no earlier documents to mark as compromised".to_string()));
        }
        let next_public_key = next_public_key(&request)?;
        if next_public_key.to_bytes() == app_public_key.to_bytes() {
            return Err(IdentityError::InvalidRequest("the next key must not be the app key, or whoever has the app key could rotate the identity".to_string()));
        }
        let claims = checked_claims(request.claims)?;
        self.check_key_has_no_document(&app_public_key, Lookup::from(&store_type)).await?;

        let content = IdentityDocument::content(&app_public_key, &next_public_key, None, vec![], claims);
        let (document, command_ids) = self.publish_document(&app_public_key, &app_secret_key, &content, store_type).await?;
        info!("Created identity [{}]", hex::encode(document.address));
        Ok(written(vec![document], &command_ids))
    }

    /// Rotates the identity of the document at `address` (any document of its chain) to the app
    /// key, which must be the next key of the head. A new document is stored, and linked from a
    /// final pointer owned by the app key, at the `next_key_digest` of the head.
    pub async fn rotate_identity(&self, address: String, request: IdentityRequest, store_type: StoreType) -> Result<Identity, IdentityError> {
        let (app_public_key, app_secret_key) = self.app_keypair()?;
        let next_public_key = next_public_key(&request)?;
        let claims = checked_claims(request.claims)?;
        let address = parse_address(&address).map_err(IdentityError::InvalidRequest)?;
        let compromised = request.compromised.iter()
            .map(|address| parse_address(address).map_err(IdentityError::InvalidRequest))
            .collect::<Result<Vec<_>, _>>()?;

        // everything is checked before anything is paid for
        let mut chain = self.resolve_whole_chain(address, Lookup::from(&store_type)).await?;
        check_rotation(&chain, &app_public_key, &next_public_key)?;
        let compromised = compromised_documents(&chain, compromised)?;

        let head_address = chain.last().expect("a resolved chain has a head").address;
        let content = IdentityDocument::content(&app_public_key, &next_public_key, Some(head_address), compromised, claims);
        let (document, command_ids) = self.publish_document(&app_public_key, &app_secret_key, &content, store_type).await?;
        info!("Rotated identity [{}] to document [{}]", hex::encode(chain[0].address), hex::encode(document.address));
        chain.push(document);
        Ok(written(chain, &command_ids))
    }

    /// Follows the chain of the document at `address` back to the identity, and forward to the head.
    pub async fn resolve_identity(&self, address: String, store_type: StoreType) -> Result<Identity, IdentityError> {
        let address = parse_address(&address).map_err(IdentityError::InvalidRequest)?;
        Ok(self.resolve_document(address, Lookup::from(&store_type)).await?.to_identity())
    }

    /// Follows the chain of the identity at `address`, which must be its first document, to the
    /// head. Unlike [`Self::resolve_identity`], the head is the requested document, so `document`,
    /// `public_key` and `key_status` are those of the latest key. If the chain could not be followed
    /// to the end, the head is the last document reached, and its key is `unresolved`.
    pub async fn resolve_head(&self, address: String, store_type: StoreType) -> Result<Identity, IdentityError> {
        let address = parse_address(&address).map_err(IdentityError::InvalidRequest)?;
        Ok(self.resolve_head_of(address, Lookup::from(&store_type)).await?.to_identity())
    }

    /// The head of the identity at `address`, as [`Self::resolve_head`] gives it, and the head
    /// document exactly as it is stored, so that a reader can check its address and signature.
    pub async fn get_head_document(&self, address: String, store_type: StoreType) -> Result<(Identity, Bytes), IdentityError> {
        let address = parse_address(&address).map_err(IdentityError::InvalidRequest)?;
        let resolution = self.resolve_head_of(address, Lookup::from(&store_type)).await?;
        if let Some(reason) = &resolution.invalid_reason {
            return Err(IdentityError::InvalidChain(reason.clone()));
        }
        let head = resolution.requested.address;
        let chunk = self.chunk_caching_client.chunk_get_internal(&head).await?;
        Ok((resolution.to_identity(), chunk.content))
    }

    /// The address of the first document of the identity that the document at `address` says it is of,
    /// or `None` if that can't be found. Only the documents before it are looked up, which never change.
    /// Each is linked by its key, but whether the document is still the one linked isn't checked.
    pub async fn find_first_document(&self, address: &str) -> Option<String> {
        let Fetched::Found(Ok(document)) = self.fetch_document(parse_address(address).ok()?).await else { return None };
        self.follow_back(document).await.ok().map(|back| hex::encode(back[0].address))
    }

    /// Checks that the document at `address` is the first document of an identity, so that a name
    /// leading to it leads to the whole chain.
    pub async fn check_first_document(&self, address: &str) -> Result<(), IdentityError> {
        let address = parse_address(address).map_err(IdentityError::InvalidRequest)?;
        let document = match self.fetch_document(address).await {
            Fetched::Found(document) => document?,
            Fetched::NotFound => return Err(IdentityError::NotFound(format!("identity document [{}] was not found", hex::encode(address)))),
            Fetched::Failed(e) => return Err(IdentityError::NetworkOffline(format!("cannot get identity document [{}]: {}", hex::encode(address), e))),
        };
        if !document.is_signed_by_own_key() {
            return Err(IdentityError::InvalidDocument(format!("[{}] is not signed by its own key", hex::encode(address))));
        }
        if let Some(previous) = document.previous {
            return Err(IdentityError::InvalidRequest(format!(
                "[{}] is not the first document of its identity, as it follows [{}]", hex::encode(address), hex::encode(previous))));
        }
        Ok(())
    }

    /// Resolves the identity at `address`, with its head as the requested document. A document
    /// that is not the first of its chain is refused as an invalid link, as a name must lead to
    /// the whole chain.
    async fn resolve_head_of(&self, address: XorName, lookup: Lookup) -> Result<Resolution, IdentityError> {
        let mut resolution = self.resolve_document(address, lookup).await?;
        if let Some(previous) = resolution.requested.previous && resolution.invalid_reason.is_none() {
            resolution.invalid_reason = Some(format!(
                "[{}] is not the first document of its identity, as it follows [{}]", hex::encode(address), hex::encode(previous)));
        }
        if let Some(head) = resolution.chain.last() {
            resolution.requested = head.clone();
            resolution.requested_index = Some(resolution.chain.len() - 1);
        }
        Ok(resolution)
    }

    /// The identities configured on this AntTP instance. Currently returns at most the one
    /// identity of the app key, or an empty list if no app private seed is configured or the app
    /// key has no identity document yet.
    pub async fn get_identities(&self, store_type: StoreType) -> Result<IdentityList, IdentityError> {
        match self.get_app_identity(store_type).await {
            Ok(identity) => Ok(IdentityList { items: vec![identity] }),
            Err(IdentityError::AppKeyMissing(_) | IdentityError::NoAppIdentity(_)) => Ok(IdentityList { items: vec![] }),
            Err(e) => Err(e),
        }
    }

    /// The identity document of the app key, for signing: the one the final pointer at the app
    /// key's own address leads to. Creating an identity, or rotating one to the app key, makes it.
    pub async fn get_app_identity(&self, store_type: StoreType) -> Result<Identity, IdentityError> {
        let (app_public_key, _) = self.app_keypair()?;
        let lookup = Lookup::from(&store_type);
        let address = self.app_document_address(&app_public_key, lookup).await?;
        let resolution = match self.resolve_document(address, lookup).await {
            // the pointer and its document are written separately, so the document's upload may
            // have failed, or not have finished
            Err(IdentityError::NotFound(_)) => return Err(IdentityError::InvalidChain(format!(
                "the pointer at the app key's address leads to [{}], which was not found. Its upload may not have finished, or may have failed: \
                 uploading the same document again would repair it", hex::encode(address)))),
            resolution => resolution?,
        };
        if resolution.requested.public_key.to_bytes() != app_public_key.to_bytes() {
            return Err(IdentityError::InvalidChain(format!(
                "the pointer at the app key's address leads to [{}], which does not hold the app key", hex::encode(address))));
        }
        Ok(resolution.to_identity())
    }

    /// Verifies signatures with `signer`: an ML-DSA-65 public key, or the address of an identity
    /// document (64 hex characters), whose key and chain are checked as well.
    pub async fn verify_map(&self, signer: String, data_map: HashMap<String, Crypto>, store_type: StoreType) -> HashMap<String, Crypto> {
        if !is_address(&signer) {
            return self.crypto_service.verify_map(signer, data_map);
        }
        let identity = match self.resolve_identity(signer.clone(), store_type).await {
            Ok(identity) => Some(identity),
            Err(e) => {
                warn!("Cannot resolve identity document [{}] to verify signatures: {}", signer, e);
                None
            }
        };
        data_map.into_iter().map(|(data_hex, crypto)| {
            let crypto = self.verify_with_identity(identity.as_ref(), &data_hex, crypto);
            (data_hex, crypto)
        }).collect()
    }

    /// Verifies one signature with `signer`, as [`Self::verify_map`] does.
    pub async fn verify(&self, signer: &str, signature_hex: &str, data_hex: &str, store_type: StoreType) -> Crypto {
        let data_map = HashMap::from([(data_hex.to_string(), Crypto::new(Some(signature_hex.to_string())))]);
        self.verify_map(signer.to_string(), data_map, store_type).await.remove(data_hex).unwrap_or_default()
    }

    /// Verifies the signature of a file whose signer is declared to be the identity document at
    /// `document`, with the key of that document. If a document is `expected`, it must be of the
    /// same identity, so that files signed before a rotation match it too. It is pending if the
    /// chain could not be followed far enough to tell.
    pub async fn verify_declared(&self, document: &str, expected: Option<&str>, signature_hex: &str, data_hex: &str, store_type: StoreType) -> Crypto {
        let identity = match self.resolve_identity(document.to_string(), store_type).await {
            Ok(identity) => Some(identity),
            Err(e) => {
                warn!("Cannot resolve identity document [{}] to verify a signature: {}", document, e);
                None
            }
        };
        let crypto = self.verify_with_identity(identity.as_ref(), data_hex, Crypto::new(Some(signature_hex.to_string())));
        match expected {
            Some(expected) if is_other_signer(expected, document, identity.as_ref(), crypto.verified) => Crypto { verified: Some(Verified::False), ..crypto },
            _ => crypto,
        }
    }

    /// Verifies a signature made by the key of the identity document at `document`, as
    /// [`Self::verify`] does, for data signed with an ML-DSA context of its own: `is_signed_by`
    /// checks the signature with the key of the document.
    pub async fn verify_signed_by_document(&self, document: &str, store_type: StoreType, is_signed_by: impl FnOnce(&MlDsaPublicKey) -> bool) -> SignerVerification {
        let identity = match self.resolve_identity(document.to_string(), store_type).await {
            Ok(identity) => identity,
            Err(e) => {
                warn!("Cannot resolve identity document [{}] to verify a signature: {}", document, e);
                return SignerVerification {
                    identity: None, verified: Verified::False, key_status: KeyStatus::Unresolved,
                    invalid_reason: Some(format!("the identity document of the signer could not be read: {}", e)),
                };
            }
        };
        let is_signed = parse_public_key(&identity.public_key).map(|public_key| is_signed_by(&public_key)).unwrap_or(false);
        let verified = verified(&identity, is_signed);
        let invalid_reason = if !is_signed {
            Some("the signature is not valid for the key of the identity document".to_string())
        } else if !identity.valid {
            Some(format!("the chain of the identity is not valid: {}", identity.invalid_reason.clone().unwrap_or_default()))
        } else if identity.key_status == KeyStatus::Compromised {
            Some("the key of the identity document is marked as compromised".to_string())
        } else {
            None
        };
        SignerVerification { key_status: identity.key_status, identity: Some(identity), verified, invalid_reason }
    }

    /// The app key, and its identity document, for signing. The chain of the document is followed
    /// to its head, and signing is refused unless the app key is its current key.
    pub async fn get_app_signer(&self, store_type: StoreType) -> Result<(MlDsaSecretKey, Identity), IdentityError> {
        let identity = self.get_app_identity(store_type).await?;
        if !identity.valid {
            return Err(IdentityError::InvalidChain(format!(
                "the identity of the app key is not valid, so it can't sign: {}", identity.invalid_reason.clone().unwrap_or_default())));
        }
        match identity.key_status {
            KeyStatus::Current => {}
            KeyStatus::Superseded => return Err(IdentityError::KeyMismatch(format!(
                "the app key's identity document [{}] was rotated to a newer key, at [{}], so the app key can no longer sign for it. Run AntTP with the current key of the identity",
                identity.document, identity.head.clone().unwrap_or_default()))),
            KeyStatus::Compromised => return Err(IdentityError::KeyMismatch(format!(
                "the app key's identity document [{}] is marked as compromised, so the app key can no longer sign for it", identity.document))),
            KeyStatus::Unresolved => return Err(IdentityError::Unresolved(format!(
                "cannot check that the app key's identity document [{}] is current, as a pointer or document could not be looked up. Try again later", identity.document))),
        }
        let (_, secret_key) = self.app_keypair()?;
        Ok((secret_key, identity))
    }

    fn verify_with_identity(&self, identity: Option<&Identity>, data_hex: &str, crypto: Crypto) -> Crypto {
        let Some(identity) = identity else {
            // the document could not be read, so the signature can't be checked
            return Crypto { verified: Some(Verified::False), key_status: Some(KeyStatus::Unresolved), ..crypto };
        };
        let is_signed = self.crypto_service.verify(&identity.public_key, crypto.signature.as_deref().unwrap_or_default(), data_hex);
        Crypto {
            verified: Some(verified(identity, is_signed)),
            key_status: Some(identity.key_status),
            identity: identity.identity.clone(),
            head: identity.head.clone(),
            ..crypto
        }
    }

    fn app_keypair(&self) -> Result<(MlDsaPublicKey, MlDsaSecretKey), IdentityError> {
        let missing = |_| IdentityError::AppKeyMissing("no app private seed is configured".to_string());
        Ok((self.ant_tp_config.get_app_public_key().map_err(missing)?, self.ant_tp_config.get_app_private_key().map_err(missing)?))
    }

    /// Each key has one document, at the pointer of its own address, so that the key's identity can
    /// be found from the key alone.
    async fn check_key_has_no_document(&self, public_key: &MlDsaPublicKey, lookup: Lookup) -> Result<(), IdentityError> {
        match self.fetch_pointer(&ant_core::data::pointer_address(public_key), lookup).await {
            Fetched::NotFound => Ok(()),
            Fetched::Found(pointer) => Err(IdentityError::KeyInUse(format!(
                "the app key already has an identity document [{}]. Rotate its identity to a new key instead", pointer.content))),
            Fetched::Failed(e) => Err(IdentityError::Unresolved(format!(
                "cannot check whether the app key already has an identity document: {}. Try again later", e))),
        }
    }

    /// The address of the document that the final pointer at the app key's own address leads to.
    async fn app_document_address(&self, app_public_key: &MlDsaPublicKey, lookup: Lookup) -> Result<XorName, IdentityError> {
        let key_address = ant_core::data::pointer_address(app_public_key);
        match self.fetch_pointer(&key_address, lookup).await {
            Fetched::Found(pointer) => linked_address(&pointer)
                .map_err(|reason| IdentityError::InvalidChain(format!("the pointer at the app key's address [{}] {}", hex::encode(key_address), reason))),
            Fetched::NotFound => Err(IdentityError::NoAppIdentity(
                "the app key has no identity document. Create an identity, or rotate one to the app key".to_string())),
            Fetched::Failed(e) => Err(IdentityError::NetworkOffline(format!("cannot get the pointer at the app key's address [{}]: {}", hex::encode(key_address), e))),
        }
    }

    /// Stores a document signed with the app key, and links it from the final pointer at the app
    /// key's own address. That is the pointer at the `next_key_digest` of the document before it,
    /// if there is one. Gives the IDs of the commands queued for both writes.
    async fn publish_document(&self, public_key: &MlDsaPublicKey, secret_key: &MlDsaSecretKey, content: &IdentityContent, store_type: StoreType) -> Result<(IdentityDocument, Vec<u128>), IdentityError> {
        let bytes = IdentityDocument::sign(secret_key, content).map_err(|e| IdentityError::InvalidRequest(e.to_string()))?;
        let chunk = DataChunk::from_content(bytes);
        let document = IdentityDocument::from_chunk(chunk.address, &chunk.content)
            .map_err(|e| IdentityError::InvalidRequest(e.to_string()))?;
        let mut command_ids = self.chunk_caching_client.chunk_put(&chunk, store_type.clone()).await?.command_ids;
        let pointer = self.pointer_service.finalize_pointer_with_key(secret_key, public_key, document.address, store_type).await?;
        command_ids.extend(pointer.command_ids.unwrap_or_default().iter().filter_map(|id| id.parse::<u128>().ok()));
        Ok((document, command_ids))
    }

    /// The chain of the document at `address`, from the identity to the head, if all of it could
    /// be followed and every link is valid.
    async fn resolve_whole_chain(&self, address: XorName, lookup: Lookup) -> Result<Vec<IdentityDocument>, IdentityError> {
        let resolution = self.resolve_document(address, lookup).await?;
        if let Some(reason) = resolution.invalid_reason {
            return Err(IdentityError::InvalidChain(reason));
        }
        if resolution.unresolved || resolution.requested_index.is_none() {
            return Err(IdentityError::Unresolved(format!(
                "the head of the chain of [{}] could not be found, as a pointer or document could not be looked up. Try again later", hex::encode(address))));
        }
        Ok(resolution.chain)
    }

    /// Follows the chain back to the identity through `previous`, then forward from the identity
    /// through the pointers at `next_key_digest`, so that only the chain linked from the identity is
    /// trusted. A document that claims an earlier one as `previous`, without being linked from it,
    /// is not part of the chain.
    async fn resolve_document(&self, address: XorName, lookup: Lookup) -> Result<Resolution, IdentityError> {
        let requested = match self.fetch_document(address).await {
            Fetched::Found(document) => document?,
            Fetched::NotFound => return Err(IdentityError::NotFound(format!("identity document [{}] was not found", hex::encode(address)))),
            Fetched::Failed(e) => return Err(IdentityError::NetworkOffline(format!("cannot get identity document [{}]: {}", hex::encode(address), e))),
        };
        let mut resolution = Resolution { requested: requested.clone(), chain: vec![], requested_index: None, identity: None, invalid_reason: None, unresolved: false };
        let back = match self.follow_back(requested).await {
            Ok(back) => back,
            Err(stop) => {
                resolution.stop(stop);
                return Ok(resolution);
            }
        };
        resolution.identity = Some(back[0].address);

        let mut chain = vec![back[0].clone()];
        if let Err(stop) = self.follow_forward(&back, lookup, &mut chain).await {
            resolution.stop(stop);
        }
        resolution.requested_index = chain.iter().position(|document| document.address == address);
        if resolution.requested_index.is_none() && resolution.invalid_reason.is_none() && !resolution.unresolved {
            // only possible if the chain was cut short
            resolution.unresolved = true;
        }
        resolution.chain = chain;
        Ok(resolution)
    }

    /// Follows `previous` from `requested` back to the identity. Gives the documents from the
    /// identity to `requested`.
    async fn follow_back(&self, requested: IdentityDocument) -> Result<Vec<IdentityDocument>, Stop> {
        if !requested.is_signed_by_own_key() {
            return Err(Stop::Invalid(format!("[{}] is not signed by its own key", hex::encode(requested.address))));
        }
        let mut back = vec![requested];
        while let Some(previous_address) = back.last().and_then(|document| document.previous) {
            if back.len() >= MAX_CHAIN_LENGTH {
                return Err(chain_too_long());
            }
            let later = back.last().expect("not empty");
            let what = format!("previous document [{}] of [{}]", hex::encode(previous_address), hex::encode(later.address));
            let previous = self.fetch_chain_document(previous_address, &what).await?;
            check_link(&previous, later).map_err(Stop::Invalid)?;
            back.push(previous);
        }
        back.reverse();
        Ok(back)
    }

    /// Follows the pointers at `next_key_digest` forward from the last document of `chain`, adding
    /// each document they lead to. Where `back` (the documents followed back from the requested
    /// one) has a document at the same place, it must be the one the pointer leads to.
    async fn follow_forward(&self, back: &[IdentityDocument], lookup: Lookup, chain: &mut Vec<IdentityDocument>) -> Result<(), Stop> {
        let mut key_digests: HashSet<XorName> = chain.iter().map(IdentityDocument::key_digest).collect();
        loop {
            let current = chain.last().expect("not empty");
            let Some(next_address) = self.next_address(current, lookup).await? else {
                return if chain.len() < back.len() {
                    // a document claims to follow it, but is not linked from it, maybe not yet
                    Err(Stop::Unresolved)
                } else {
                    Ok(())
                };
            };
            if chain.len() >= MAX_CHAIN_LENGTH {
                return Err(chain_too_long());
            }
            let next = match back.get(chain.len()) {
                Some(claimed) if claimed.address != next_address => return Err(Stop::Invalid(format!(
                    "[{}] is not the document linked from [{}], which is [{}]",
                    hex::encode(claimed.address), hex::encode(current.address), hex::encode(next_address)))),
                Some(claimed) => claimed.clone(),
                None => {
                    let what = format!("document [{}] linked from [{}]", hex::encode(next_address), hex::encode(current.address));
                    self.fetch_chain_document(next_address, &what).await?
                }
            };
            check_link(current, &next).map_err(Stop::Invalid)?;
            if !key_digests.insert(next.key_digest()) {
                return Err(Stop::Invalid(format!("the key of [{}] was already used in the chain", hex::encode(next.address))));
            }
            chain.push(next);
        }
    }

    /// The address of the document linked from the pointer at the `next_key_digest` of `current`,
    /// if there is one yet.
    async fn next_address(&self, current: &IdentityDocument, lookup: Lookup) -> Result<Option<XorName>, Stop> {
        match self.fetch_pointer(&current.next_key_digest, lookup).await {
            Fetched::Found(pointer) => linked_address(&pointer).map(Some).map_err(|reason| Stop::Invalid(format!(
                "the pointer at [{}] of [{}] {}", hex::encode(current.next_key_digest), hex::encode(current.address), reason))),
            Fetched::NotFound => Ok(None),
            Fetched::Failed(e) => {
                warn!("Cannot get the pointer at [{}] of identity document [{}]: {}", hex::encode(current.next_key_digest), hex::encode(current.address), e);
                Err(Stop::Unresolved)
            }
        }
    }

    /// Gets a document of a chain, described by `what` when a link to it is broken.
    async fn fetch_chain_document(&self, address: XorName, what: &str) -> Result<IdentityDocument, Stop> {
        match self.fetch_document(address).await {
            Fetched::Found(Ok(document)) => Ok(document),
            Fetched::Found(Err(e)) => Err(Stop::Invalid(format!("the {} is not valid: {}", what, e))),
            Fetched::NotFound => Err(Stop::Invalid(format!("the {} was not found", what))),
            Fetched::Failed(e) => {
                warn!("Cannot get identity document [{}]: {}", hex::encode(address), e);
                Err(Stop::Unresolved)
            }
        }
    }

    async fn fetch_document(&self, address: XorName) -> Fetched<Result<IdentityDocument, IdentityError>> {
        match self.chunk_caching_client.chunk_get_internal(&address).await {
            Ok(chunk) => Fetched::Found(IdentityDocument::from_chunk(address, &chunk.content).map_err(|e| IdentityError::InvalidDocument(e.to_string()))),
            Err(ChunkError::GetError(GetError::RecordNotFound(_))) => Fetched::NotFound,
            Err(e) => Fetched::Failed(e.to_string()),
        }
    }

    async fn fetch_pointer(&self, address: &XorName, lookup: Lookup) -> Fetched<crate::service::pointer_service::Pointer> {
        let result = match lookup {
            // a stale "not found" would say a rotated key is current
            Lookup::Network => self.pointer_service.get_fresh_pointer_at(address).await.map(Some),
            Lookup::Cache => self.pointer_service.get_cached_pointer_at(address).await,
        };
        match result {
            Ok(Some(pointer)) => Fetched::Found(pointer),
            Ok(None) | Err(PointerError::GetError(GetError::RecordNotFound(_))) => Fetched::NotFound,
            Err(e) => Fetched::Failed(e.to_string()),
        }
    }
}

/// The identity just written, whose new head is the last document of `chain`.
fn written(chain: Vec<IdentityDocument>, command_ids: &[u128]) -> Identity {
    Identity { command_ids: Some(crate::service::command_ids(command_ids)), ..Resolution::new_head(chain).to_identity() }
}

/// Checks that the app key can rotate `chain` to `next_public_key`: the app key must be the next
/// key of the head, and the next key must not have been used in the chain.
fn check_rotation(chain: &[IdentityDocument], app_public_key: &MlDsaPublicKey, next_public_key: &MlDsaPublicKey) -> Result<(), IdentityError> {
    let head = chain.last().expect("a resolved chain has a head");
    let app_key_digest = ant_core::data::pointer_address(app_public_key);
    if head.next_key_digest != app_key_digest {
        return Err(if chain.iter().any(|document| document.next_key_digest == app_key_digest) {
            IdentityError::AlreadyRotated(format!("the identity was already rotated to the app key. Its head is [{}]", hex::encode(head.address)))
        } else {
            IdentityError::KeyMismatch(format!(
                "the app key is not the next key of the head [{}], so it can't rotate the identity. Run AntTP with the next seed as its app seed", hex::encode(head.address)))
        });
    }
    let next_key_digest = ant_core::data::pointer_address(next_public_key);
    if next_key_digest == app_key_digest || chain.iter().any(|document| document.key_digest() == next_key_digest || document.next_key_digest == next_key_digest) {
        return Err(IdentityError::InvalidRequest("the next key was already used in this identity. Use a new one".to_string()));
    }
    Ok(())
}

/// The documents of `chain` to mark as compromised, once each.
fn compromised_documents(chain: &[IdentityDocument], compromised: Vec<XorName>) -> Result<Vec<XorName>, IdentityError> {
    let addresses: HashSet<XorName> = chain.iter().map(|document| document.address).collect();
    let mut marked = vec![];
    for address in compromised {
        if !addresses.contains(&address) {
            return Err(IdentityError::InvalidRequest(format!("[{}] is not a document of this identity", hex::encode(address))));
        }
        if !marked.contains(&address) {
            marked.push(address);
        }
    }
    if marked.len() > MAX_COMPROMISED {
        return Err(IdentityError::InvalidRequest(format!("at most {} documents can be marked as compromised", MAX_COMPROMISED)));
    }
    Ok(marked)
}

/// Checks that `next` follows `previous`: it is signed by its own key, the pointer address of its
/// key is the `next_key_digest` of `previous`, and it links back to it.
fn check_link(previous: &IdentityDocument, next: &IdentityDocument) -> Result<(), String> {
    if !previous.is_signed_by_own_key() {
        return Err(format!("[{}] is not signed by its own key", hex::encode(previous.address)));
    }
    if !next.is_signed_by_own_key() {
        return Err(format!("[{}] is not signed by its own key", hex::encode(next.address)));
    }
    if next.key_digest() != previous.next_key_digest {
        return Err(format!("the key of [{}] is not the next key of [{}]", hex::encode(next.address), hex::encode(previous.address)));
    }
    if next.previous != Some(previous.address) {
        return Err(format!("[{}] does not link back to [{}]", hex::encode(next.address), hex::encode(previous.address)));
    }
    Ok(())
}

/// The document a link pointer leads to. It must be final, or it could be redirected.
fn linked_address(pointer: &crate::service::pointer_service::Pointer) -> Result<XorName, String> {
    if pointer.is_final != Some(true) {
        return Err("is not final".to_string());
    }
    if pointer.target_kind.as_deref() != Some("chunk") {
        return Err(format!("leads to a {}, not a document", pointer.target_kind.as_deref().unwrap_or("unknown target")));
    }
    parse_address(&pointer.content)
}

/// Whether what the identity document at `document` signed is signed by `expected_signer`: a
/// public key, which must be that of the document, or the address of any document of its identity.
fn is_expected_signer(expected_signer: &str, document: &str, identity: Option<&Identity>) -> bool {
    let expected_signer = expected_signer.trim().to_ascii_lowercase();
    if is_address(&expected_signer) {
        return expected_signer.eq_ignore_ascii_case(document)
            || identity.is_some_and(|identity| identity.chain.iter().any(|address| address.eq_ignore_ascii_case(&expected_signer)));
    }
    match (parse_public_key(&expected_signer), identity.and_then(|identity| parse_public_key(&identity.public_key).ok())) {
        (Ok(expected), Some(signer)) => expected.to_bytes() == signer.to_bytes(),
        _ => false,
    }
}

/// Whether what the identity document at `document` signed is known not to be signed by
/// `expected_signer`. It isn't known while `verified` is pending, as the chain was cut short by a
/// failed lookup, so the expected document may be in the rest of it. A public key is only compared
/// with that of the document, so it is always known.
pub fn is_other_signer(expected_signer: &str, document: &str, identity: Option<&Identity>, verified: Option<Verified>) -> bool {
    let is_unknown = verified == Some(Verified::Pending) && is_address(expected_signer.trim());
    !is_unknown && !is_expected_signer(expected_signer, document, identity)
}

/// An address is 64 hex characters, and a public key 3,904.
pub fn is_address(signer: &str) -> bool {
    signer.len() == 64 && parse_address(signer).is_ok()
}

fn next_public_key(request: &IdentityRequest) -> Result<MlDsaPublicKey, IdentityError> {
    match (&request.next_public_key, &request.next_seed) {
        (Some(_), Some(_)) => Err(IdentityError::InvalidRequest("send either next_public_key or next_seed, not both".to_string())),
        (Some(public_key), None) => parse_public_key(public_key).map_err(|e| IdentityError::InvalidRequest(format!("next_public_key: {}", e))),
        (None, Some(seed)) if !seed.is_empty() => Ok(ant_core::data::ml_dsa_65().generate_keypair_from_seed(&AntTpConfig::derive_app_seed(seed)).0),
        _ => Err(IdentityError::InvalidRequest("the next key is needed: send next_public_key or next_seed".to_string())),
    }
}

fn checked_claims(claims: Claims) -> Result<Claims, IdentityError> {
    check_claims(&claims).map_err(|e| IdentityError::InvalidRequest(format!("claims: {}", e)))?;
    Ok(claims)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use ant_core::data::{ml_dsa_65, pointer_address, Pointer as PointerRecord, PointerTarget, PointerTargetKind, FINAL_COUNTER};
    use crate::model::identity::MAX_CLAIMS_LENGTH;
    use clap::Parser;
    use crate::client::MockChunkCachingClient;
    use crate::client::Written;
    use crate::client::pointer_caching_client::MockPointerCachingClient;
    use crate::service::resolver_service::MockResolverService;

    const APP_SEED: &str = "the app seed of the identity tests";
    const NEXT_SEED: &str = "the next seed of the identity tests";
    const AFTER_SEED: &str = "the seed after the next of the identity tests";

    #[test]
    fn test_signer_check() {
        assert_eq!(SignerCheck::parse(" "), None);
        assert_eq!(SignerCheck::parse(" Declared "), Some(SignerCheck::Declared));
        assert_eq!(SignerCheck::parse(" abcd "), Some(SignerCheck::Expected("abcd")));
    }

    type Chunks = Arc<Mutex<HashMap<XorName, bytes::Bytes>>>;
    type Pointers = Arc<Mutex<HashMap<XorName, PointerRecord>>>;

    /// A store of chunks and pointers, as the network would hold them.
    #[derive(Clone, Default)]
    pub(crate) struct Store {
        chunks: Chunks,
        pub(crate) pointers: Pointers,
        /// Pointer lookups fail, as on a timeout
        pub(crate) failing: Arc<Mutex<bool>>,
    }

    impl Store {
        fn chunk_client(&self) -> MockChunkCachingClient {
            let mut client = MockChunkCachingClient::default();
            let chunks = self.chunks.clone();
            client.expect_chunk_put().returning(move |chunk, _| {
                chunks.lock().unwrap().insert(chunk.address, chunk.content.clone());
                Ok(Written::new(chunk.address, Some(1)))
            });
            let chunks = self.chunks.clone();
            client.expect_chunk_get_internal().returning(move |address| {
                chunks.lock().unwrap().get(address).map(|content| DataChunk::new(*address, content.clone()))
                    .ok_or_else(|| GetError::RecordNotFound("not found".to_string()).into())
            });
            let store = self.clone();
            client.expect_clone().returning(move || store.chunk_client());
            client
        }

        fn pointer_client(&self) -> MockPointerCachingClient {
            let mut client = MockPointerCachingClient::default();
            let (pointers, failing) = (self.pointers.clone(), self.failing.clone());
            client.expect_pointer_get_fresh().returning(move |address| {
                if *failing.lock().unwrap() {
                    return Err(GetError::NetworkOffline("timeout".to_string()).into());
                }
                pointers.lock().unwrap().get(address).cloned().ok_or_else(|| GetError::RecordNotFound("not found".to_string()).into())
            });
            let pointers = self.pointers.clone();
            client.expect_pointer_get_cached().returning(move |address| Ok(pointers.lock().unwrap().get(address).cloned()));
            let pointers = self.pointers.clone();
            client.expect_pointer_finalize().returning(move |secret_key, owner, target, _| {
                let record = PointerRecord::sign(secret_key, owner, FINAL_COUNTER, target).unwrap();
                pointers.lock().unwrap().insert(record.address(), record.clone());
                Ok(Written::new(record, Some(2)))
            });
            client
        }

        pub(crate) fn service(&self, app_seed: &str) -> IdentityService {
            let config = AntTpConfig::parse_from(["anttp", "--app-private-seed", app_seed]);
            let pointer_service = PointerService::new(self.pointer_client(), config.clone(), MockResolverService::default());
            IdentityService::new(self.chunk_client(), Data::new(pointer_service), CryptoService::new(config.clone()), config)
        }

        /// Stores a document signed by `secret_key` as given, without the checks of the service.
        fn put_document(&self, secret_key: &MlDsaSecretKey, content: &crate::model::identity::IdentityContent) -> XorName {
            let chunk = DataChunk::from_content(IdentityDocument::sign(secret_key, content).unwrap());
            self.chunks.lock().unwrap().insert(chunk.address, chunk.content.clone());
            chunk.address
        }

        fn link(&self, secret_key: &MlDsaSecretKey, owner: &MlDsaPublicKey, target: XorName, counter: u64) {
            let record = PointerRecord::sign(secret_key, owner, counter, PointerTarget::new(PointerTargetKind::Chunk, target)).unwrap();
            self.pointers.lock().unwrap().insert(record.address(), record);
        }
    }

    fn keypair(seed: &str) -> (MlDsaPublicKey, MlDsaSecretKey) {
        ml_dsa_65().generate_keypair_from_seed(&AntTpConfig::derive_app_seed(seed))
    }

    pub(crate) fn with_seed(seed: &str) -> IdentityRequest {
        IdentityRequest { next_seed: Some(seed.to_string()), ..Default::default() }
    }

    fn sign(seed: &str, data: &[u8]) -> String {
        hex::encode(ml_dsa_65().sign(&keypair(seed).1, data).unwrap().to_bytes())
    }

    async fn verify(service: &IdentityService, signer: &str, signature: &str, data: &[u8]) -> Crypto {
        service.verify(signer, signature, &hex::encode(data), StoreType::Network).await
    }

    #[tokio::test]
    async fn test_create_then_resolve() {
        let store = Store::default();
        let service = store.service(APP_SEED);
        let request = IdentityRequest { claims: Claims::from([("nickname".to_string(), "nick".to_string())]), ..with_seed(NEXT_SEED) };

        let created = service.create_identity(request, StoreType::Network).await.unwrap();

        assert_eq!(created.identity.as_ref(), Some(&created.document));
        assert_eq!(created.head.as_ref(), Some(&created.document));
        assert_eq!(created.public_key, hex::encode(keypair(APP_SEED).0.to_bytes()));
        assert_eq!(created.next_key_digest, hex::encode(pointer_address(&keypair(NEXT_SEED).0)));
        assert_eq!((created.previous.clone(), created.claims.clone()), (None, Claims::from([("nickname".to_string(), "nick".to_string())])));
        // the document, and the pointer at the app key's address that leads to it
        assert_eq!(created.command_ids, Some(vec!["1".to_string(), "2".to_string()]));

        let resolved = service.resolve_identity(created.document.clone(), StoreType::Network).await.unwrap();
        assert_eq!(resolved, Identity { command_ids: None, ..created });
        assert_eq!((resolved.key_status, resolved.valid), (KeyStatus::Current, true));
    }

    #[tokio::test]
    async fn test_create_needs_the_app_key_and_one_new_next_key() {
        let store = Store::default();
        let service = store.service(APP_SEED);
        for request in [
            IdentityRequest::default(),
            with_seed(""),
            IdentityRequest { next_public_key: Some("00".to_string()), ..Default::default() },
            IdentityRequest { next_public_key: Some(hex::encode(keypair(NEXT_SEED).0.to_bytes())), ..with_seed(NEXT_SEED) },
            with_seed(APP_SEED),
            IdentityRequest { claims: Claims::from([("k".to_string(), "x".repeat(MAX_CLAIMS_LENGTH))]), ..with_seed(NEXT_SEED) },
            IdentityRequest { compromised: vec!["00".repeat(32)], ..with_seed(NEXT_SEED) },
        ] {
            assert!(matches!(service.create_identity(request.clone(), StoreType::Network).await, Err(IdentityError::InvalidRequest(_))), "{:?}", request.next_public_key);
        }
        let without_app_seed = IdentityService { ant_tp_config: AntTpConfig::parse_from(["anttp"]), ..service.clone() };
        assert!(matches!(without_app_seed.create_identity(with_seed(NEXT_SEED), StoreType::Network).await, Err(IdentityError::AppKeyMissing(_))));
        assert!(store.chunks.lock().unwrap().is_empty());

        // as a public key, the same key as from its seed
        let request = IdentityRequest { next_public_key: Some(hex::encode(keypair(NEXT_SEED).0.to_bytes())), ..Default::default() };
        let created = service.create_identity(request, StoreType::Network).await.unwrap();
        assert_eq!(created.next_key_digest, hex::encode(pointer_address(&keypair(NEXT_SEED).0)));
    }

    #[tokio::test]
    async fn test_rotate_then_resolve_and_verify() {
        let store = Store::default();
        let d0 = store.service(APP_SEED).create_identity(with_seed(NEXT_SEED), StoreType::Network).await.unwrap().document;
        let next_service = store.service(NEXT_SEED);

        let d1 = next_service.rotate_identity(d0.clone(), with_seed(AFTER_SEED), StoreType::Network).await.unwrap();

        assert_eq!((d1.identity.as_ref(), d1.previous.as_ref(), d1.key_status), (Some(&d0), Some(&d0), KeyStatus::Current));
        assert_eq!(d1.chain, vec![d0.clone(), d1.document.clone()]);
        assert_eq!(d1.command_ids, Some(vec!["1".to_string(), "2".to_string()]));
        let link = store.pointers.lock().unwrap().get(&pointer_address(&keypair(NEXT_SEED).0)).cloned().unwrap();
        assert!(link.is_terminal());
        assert_eq!(hex::encode(link.target().address), d1.document);

        for address in [&d0, &d1.document] {
            let resolved = next_service.resolve_identity(address.clone(), StoreType::Network).await.unwrap();
            assert_eq!((resolved.identity.as_ref(), resolved.head.as_ref(), resolved.valid), (Some(&d0), Some(&d1.document), true));
            assert_eq!(resolved.key_status, if *address == d0 { KeyStatus::Superseded } else { KeyStatus::Current });
        }

        // old signatures still verify with a superseded key
        let data = b"signed data";
        let old = verify(&next_service, &d0, &sign(APP_SEED, data), data).await;
        assert_eq!((old.verified, old.key_status, old.identity.as_ref(), old.head.as_ref()),
                   (Some(Verified::True), Some(KeyStatus::Superseded), Some(&d0), Some(&d1.document)));
        let new = verify(&next_service, &d1.document, &sign(NEXT_SEED, data), data).await;
        assert_eq!((new.verified, new.key_status), (Some(Verified::True), Some(KeyStatus::Current)));
        let wrong_key = verify(&next_service, &d1.document, &sign(APP_SEED, data), data).await;
        assert_eq!(wrong_key.verified, Some(Verified::False));
        // a public key is verified as before
        let by_key = verify(&next_service, &hex::encode(keypair(NEXT_SEED).0.to_bytes()), &sign(NEXT_SEED, data), data).await;
        assert_eq!((by_key.verified, by_key.key_status), (Some(Verified::True), None));
    }

    #[tokio::test]
    async fn test_rotate_marks_earlier_documents_as_compromised() {
        let store = Store::default();
        let d0 = store.service(APP_SEED).create_identity(with_seed(NEXT_SEED), StoreType::Network).await.unwrap().document;
        let d1 = store.service(NEXT_SEED).rotate_identity(d0.clone(), with_seed(AFTER_SEED), StoreType::Network).await.unwrap().document;
        let after_service = store.service(AFTER_SEED);

        let not_in_chain = IdentityRequest { compromised: vec!["ab".repeat(32)], ..with_seed("yet another seed for the tests") };
        assert!(matches!(after_service.rotate_identity(d1.clone(), not_in_chain, StoreType::Network).await, Err(IdentityError::InvalidRequest(_))));

        let request = IdentityRequest { compromised: vec![d0.clone(), d0.clone()], ..with_seed("yet another seed for the tests") };
        let d2 = after_service.rotate_identity(d1.clone(), request, StoreType::Network).await.unwrap();
        assert_eq!(d2.compromised, vec![d0.clone()]);

        let statuses: Vec<KeyStatus> = futures_util::future::join_all([&d0, &d1, &d2.document].map(|address|
            after_service.resolve_identity(address.clone(), StoreType::Network))).await.into_iter().map(|r| r.unwrap().key_status).collect();
        assert_eq!(statuses, vec![KeyStatus::Compromised, KeyStatus::Superseded, KeyStatus::Current]);
        let data = b"signed data";
        let verified = verify(&after_service, &d0, &sign(APP_SEED, data), data).await;
        assert_eq!((verified.verified, verified.key_status), (Some(Verified::False), Some(KeyStatus::Compromised)));
    }

    #[tokio::test]
    async fn test_rotate_is_refused_before_anything_is_stored() {
        let store = Store::default();
        let d0 = store.service(APP_SEED).create_identity(with_seed(NEXT_SEED), StoreType::Network).await.unwrap().document;
        let (chunks, pointers) = (store.chunks.lock().unwrap().len(), store.pointers.lock().unwrap().len());

        // a stolen current key can't rotate it
        let result = store.service(APP_SEED).rotate_identity(d0.clone(), with_seed(AFTER_SEED), StoreType::Network).await;
        assert!(matches!(result, Err(IdentityError::KeyMismatch(_))), "{:?}", result.err());
        // nor reuse a key of the chain
        for seed in [NEXT_SEED, APP_SEED] {
            assert!(matches!(store.service(NEXT_SEED).rotate_identity(d0.clone(), with_seed(seed), StoreType::Network).await, Err(IdentityError::InvalidRequest(_))));
        }
        // nor mark a document that isn't in the chain
        let request = IdentityRequest { compromised: vec!["ab".repeat(32)], ..with_seed(AFTER_SEED) };
        assert!(matches!(store.service(NEXT_SEED).rotate_identity(d0.clone(), request, StoreType::Network).await, Err(IdentityError::InvalidRequest(_))));
        // while a pointer can't be looked up, the head isn't known
        *store.failing.lock().unwrap() = true;
        assert!(matches!(store.service(NEXT_SEED).rotate_identity(d0.clone(), with_seed(AFTER_SEED), StoreType::Network).await, Err(IdentityError::Unresolved(_))));
        assert_eq!((store.chunks.lock().unwrap().len(), store.pointers.lock().unwrap().len()), (chunks, pointers));
        *store.failing.lock().unwrap() = false;

        store.service(NEXT_SEED).rotate_identity(d0.clone(), with_seed(AFTER_SEED), StoreType::Network).await.unwrap();
        let again = store.service(NEXT_SEED).rotate_identity(d0, with_seed("yet another seed for the tests"), StoreType::Network).await;
        assert!(matches!(again, Err(IdentityError::AlreadyRotated(_))), "{:?}", again.err());
    }

    #[tokio::test]
    async fn test_failed_pointer_lookup_is_unresolved_not_current() {
        let store = Store::default();
        let service = store.service(APP_SEED);
        let d0 = service.create_identity(with_seed(NEXT_SEED), StoreType::Network).await.unwrap().document;
        *store.failing.lock().unwrap() = true;

        let resolved = service.resolve_identity(d0.clone(), StoreType::Network).await.unwrap();
        assert_eq!((resolved.key_status, resolved.valid), (KeyStatus::Unresolved, true));
        let data = b"signed data";
        assert_eq!(verify(&service, &d0, &sign(APP_SEED, data), data).await.verified, Some(Verified::Pending));
        assert_eq!(verify(&service, &d0, &sign(NEXT_SEED, data), data).await.verified, Some(Verified::False));
        // the cache is only looked at for local writes
        let cached = service.resolve_identity(d0, StoreType::Disk).await.unwrap();
        assert_eq!(cached.key_status, KeyStatus::Current);
    }

    #[tokio::test]
    async fn test_expected_signer_is_pending_while_the_chain_is_unresolved() {
        let store = Store::default();
        let service = store.service(APP_SEED);
        let d0 = service.create_identity(with_seed(NEXT_SEED), StoreType::Network).await.unwrap().document;
        let d1 = store.service(NEXT_SEED).rotate_identity(d0.clone(), with_seed("third"), StoreType::Network).await.unwrap().document;
        let other = "ab".repeat(32);
        let data = b"signed data";
        let data_hex = hex::encode(data);
        let (by_d0, by_d1) = (sign(APP_SEED, data), sign(NEXT_SEED, data));
        let service = &service;
        let data_hex = &data_hex;
        let check = |document: String, expected: String, signature: String| async move {
            service.verify_declared(&document, Some(&expected), &signature, data_hex, StoreType::Network).await.verified
        };
        assert_eq!(check(d0.clone(), d1.clone(), by_d0.clone()).await, Some(Verified::True));
        assert_eq!(check(d1.clone(), d0.clone(), by_d1.clone()).await, Some(Verified::True));
        assert_eq!(check(d0.clone(), other.clone(), by_d0.clone()).await, Some(Verified::False));

        // the pointer of D0 can't be looked up, so its chain may lead to D1, or to any other
        *store.failing.lock().unwrap() = true;
        assert_eq!(check(d0.clone(), d1.clone(), by_d0.clone()).await, Some(Verified::Pending));
        assert_eq!(check(d1.clone(), d0.clone(), by_d1.clone()).await, Some(Verified::Pending));
        // but an invalid signature, or another key, can't become valid
        assert_eq!(check(d0.clone(), d1, by_d1).await, Some(Verified::False));
        let other_key = hex::encode(keypair(NEXT_SEED).0.to_bytes());
        assert_eq!(check(d0, other_key, by_d0).await, Some(Verified::False));
    }

    #[tokio::test]
    async fn test_resolve_head_gives_the_latest_key() {
        let store = Store::default();
        let d0 = store.service(APP_SEED).create_identity(with_seed(NEXT_SEED), StoreType::Network).await.unwrap().document;
        let service = store.service(NEXT_SEED);
        let head = service.resolve_head(d0.clone(), StoreType::Network).await.unwrap();
        assert_eq!((head.document.as_str(), head.key_status), (d0.as_str(), KeyStatus::Current));

        let d1 = service.rotate_identity(d0.clone(), with_seed(AFTER_SEED), StoreType::Network).await.unwrap().document;
        let head = service.resolve_head(d0.clone(), StoreType::Network).await.unwrap();
        assert_eq!((head.identity.as_ref(), head.document.as_str(), head.head.as_ref()), (Some(&d0), d1.as_str(), Some(&d1)));
        assert_eq!((head.key_status, head.valid, head.previous.as_ref()), (KeyStatus::Current, true, Some(&d0)));
        assert_eq!(head.public_key, hex::encode(keypair(NEXT_SEED).0.to_bytes()));

        // served exactly as it is stored
        let (served, bytes) = service.get_head_document(d0.clone(), StoreType::Network).await.unwrap();
        assert_eq!(served, head);
        assert_eq!(bytes, store.chunks.lock().unwrap().get(&parse_address(&d1).unwrap()).cloned().unwrap());

        // a pointer that can't be looked up leaves the last document reached, with an unknown status
        *store.failing.lock().unwrap() = true;
        let (unresolved, bytes) = service.get_head_document(d0.clone(), StoreType::Network).await.unwrap();
        assert_eq!((unresolved.document.as_str(), unresolved.key_status), (d0.as_str(), KeyStatus::Unresolved));
        assert_eq!(bytes, store.chunks.lock().unwrap().get(&parse_address(&d0).unwrap()).cloned().unwrap());
    }

    #[tokio::test]
    async fn test_resolve_head_needs_the_first_document() {
        let store = Store::default();
        let d0 = store.service(APP_SEED).create_identity(with_seed(NEXT_SEED), StoreType::Network).await.unwrap().document;
        let service = store.service(NEXT_SEED);
        let d1 = service.rotate_identity(d0.clone(), with_seed(AFTER_SEED), StoreType::Network).await.unwrap().document;

        service.check_first_document(&d0).await.unwrap();
        assert!(matches!(service.check_first_document(&d1).await, Err(IdentityError::InvalidRequest(_))));
        assert!(matches!(service.check_first_document(&"ab".repeat(32)).await, Err(IdentityError::NotFound(_))));
        assert!(matches!(service.check_first_document("ab").await, Err(IdentityError::InvalidRequest(_))));
        let not_a_document = DataChunk::from_content(bytes::Bytes::from_static(b"not a document"));
        store.chunks.lock().unwrap().insert(not_a_document.address, not_a_document.content.clone());
        assert!(matches!(service.check_first_document(&hex::encode(not_a_document.address)).await, Err(IdentityError::InvalidDocument(_))));

        // a later document doesn't lead to the whole chain
        let head = service.resolve_head(d1.clone(), StoreType::Network).await.unwrap();
        assert!(!head.valid && head.invalid_reason.as_deref().unwrap().contains("not the first document"), "{:?}", head.invalid_reason);
        assert!(matches!(service.get_head_document(d1, StoreType::Network).await, Err(IdentityError::InvalidChain(_))));
    }

    #[tokio::test]
    async fn test_invalid_links_are_not_followed() {
        let store = Store::default();
        let (k0, s0) = keypair(APP_SEED);
        let (k1, s1) = keypair(NEXT_SEED);
        let (k2, _) = keypair(AFTER_SEED);
        let d0 = store.put_document(&s0, &IdentityDocument::content(&k0, &k1, None, vec![], Claims::new()));
        let service = store.service(APP_SEED);
        let resolve = |address: XorName| { let service = service.clone(); async move { service.resolve_identity(hex::encode(address), StoreType::Network).await.unwrap() } };

        // a document holding a key it isn't signed by
        let forged = store.put_document(&s0, &IdentityDocument::content(&k1, &k2, Some(d0), vec![], Claims::new()));
        let resolved = resolve(forged).await;
        assert!(!resolved.valid && resolved.invalid_reason.as_deref().unwrap().contains("not signed by its own key"), "{:?}", resolved.invalid_reason);

        // a document of the next key that is not linked from the chain is not trusted
        let unlinked = store.put_document(&s1, &IdentityDocument::content(&k1, &k2, Some(d0), vec![d0], Claims::new()));
        assert_eq!(resolve(unlinked).await.key_status, KeyStatus::Unresolved);
        assert_eq!(resolve(d0).await.key_status, KeyStatus::Current);

        // linked by a pointer that is not final
        store.link(&s1, &k1, unlinked, 0);
        let resolved = resolve(d0).await;
        assert!(!resolved.valid && resolved.invalid_reason.as_deref().unwrap().contains("is not final"), "{:?}", resolved.invalid_reason);
        assert_eq!((resolved.head, resolved.key_status), (Some(hex::encode(d0)), KeyStatus::Superseded));
        let data = b"signed data";
        assert_eq!(verify(&service, &hex::encode(d0), &sign(APP_SEED, data), data).await.verified, Some(Verified::False));

        // a fork, made with the next key, is not the document linked from the chain
        store.link(&s1, &k1, unlinked, FINAL_COUNTER);
        let fork = store.put_document(&s1, &IdentityDocument::content(&k1, &k0, Some(d0), vec![], Claims::from([("fork".to_string(), "yes".to_string())])));
        let resolved = resolve(fork).await;
        assert!(!resolved.valid && resolved.invalid_reason.as_deref().unwrap().contains("is not the document linked"), "{:?}", resolved.invalid_reason);
        assert_eq!(resolve(unlinked).await.key_status, KeyStatus::Current);
        assert_eq!(resolve(d0).await.key_status, KeyStatus::Compromised);

        // a document whose previous one is not a document
        let not_a_document = DataChunk::from_content(bytes::Bytes::from_static(b"not a document"));
        store.chunks.lock().unwrap().insert(not_a_document.address, not_a_document.content.clone());
        let orphan = store.put_document(&s1, &IdentityDocument::content(&k1, &k2, Some(not_a_document.address), vec![], Claims::new()));
        assert!(!resolve(orphan).await.valid);
        assert!(matches!(service.resolve_identity(hex::encode(not_a_document.address), StoreType::Network).await, Err(IdentityError::InvalidDocument(_))));
        assert!(matches!(service.resolve_identity("ab".repeat(32), StoreType::Network).await, Err(IdentityError::NotFound(_))));
        assert!(matches!(service.resolve_identity("ab".to_string(), StoreType::Network).await, Err(IdentityError::InvalidRequest(_))));
    }

    #[tokio::test]
    async fn test_a_key_used_twice_is_not_followed_round_the_loop() {
        let store = Store::default();
        let (k0, s0) = keypair(APP_SEED);
        let (k1, s1) = keypair(NEXT_SEED);
        let d0 = store.put_document(&s0, &IdentityDocument::content(&k0, &k1, None, vec![], Claims::new()));
        // back to the first key, whose pointer then leads to d1 again
        let d1 = store.put_document(&s1, &IdentityDocument::content(&k1, &k0, Some(d0), vec![], Claims::new()));
        store.link(&s1, &k1, d1, FINAL_COUNTER);
        store.link(&s0, &k0, d1, FINAL_COUNTER);

        let resolved = store.service(APP_SEED).resolve_identity(hex::encode(d0), StoreType::Network).await.unwrap();
        assert!(!resolved.valid);
        assert_eq!(resolved.chain, vec![hex::encode(d0), hex::encode(d1)]);
    }

    #[tokio::test]
    async fn test_app_identity_is_found_from_the_app_key() {
        let store = Store::default();
        assert!(matches!(store.service(APP_SEED).get_app_identity(StoreType::Network).await, Err(IdentityError::NoAppIdentity(_))));
        let created = store.service(APP_SEED).create_identity(with_seed(NEXT_SEED), StoreType::Network).await.unwrap();
        // the document and the pointer at the app key's address
        assert_eq!(created.command_ids.as_ref().map(Vec::len), Some(2));
        let d0 = created.document;

        assert_eq!(store.service(APP_SEED).get_app_identity(StoreType::Network).await.unwrap().document, d0);
        assert!(matches!(store.service(NEXT_SEED).get_app_identity(StoreType::Network).await, Err(IdentityError::NoAppIdentity(_))));

        let d1 = store.service(NEXT_SEED).rotate_identity(d0.clone(), with_seed(AFTER_SEED), StoreType::Network).await.unwrap().document;
        let app_identity = store.service(NEXT_SEED).get_app_identity(StoreType::Network).await.unwrap();
        assert_eq!((app_identity.document, app_identity.identity), (d1, Some(d0.clone())));
        assert_eq!(store.service(APP_SEED).get_app_identity(StoreType::Network).await.unwrap().key_status, KeyStatus::Superseded);
    }

    #[tokio::test]
    async fn test_app_identity_whose_document_is_missing_is_a_broken_link() {
        let store = Store::default();
        let (k0, s0) = keypair(APP_SEED);
        store.link(&s0, &k0, [9; 32], FINAL_COUNTER);

        let result = store.service(APP_SEED).get_app_identity(StoreType::Network).await;
        assert!(matches!(result, Err(IdentityError::InvalidChain(_))), "{:?}", result.err());
        let list_result = store.service(APP_SEED).get_identities(StoreType::Network).await;
        assert!(matches!(list_result, Err(IdentityError::InvalidChain(_))), "{:?}", list_result.err());
    }

    #[tokio::test]
    async fn test_get_identities_returns_list_or_empty() {
        let store = Store::default();
        // no app private seed configured
        let config = AntTpConfig::parse_from(["anttp"]);
        let pointer_service = PointerService::new(store.pointer_client(), config.clone(), MockResolverService::default());
        let without_seed = IdentityService::new(store.chunk_client(), Data::new(pointer_service), CryptoService::new(config.clone()), config);
        assert_eq!(without_seed.get_identities(StoreType::Network).await.unwrap(), IdentityList { items: vec![] });

        // app private seed configured, but no identity document yet
        assert_eq!(store.service(APP_SEED).get_identities(StoreType::Network).await.unwrap(), IdentityList { items: vec![] });

        // once created, returns a single-item list
        let created = store.service(APP_SEED).create_identity(with_seed(NEXT_SEED), StoreType::Network).await.unwrap();
        let listed = store.service(APP_SEED).get_identities(StoreType::Network).await.unwrap();
        assert_eq!(listed.items.len(), 1);
        assert_eq!(listed.items[0].document, created.document);
    }

    #[tokio::test]
    async fn test_a_key_has_one_identity() {
        let store = Store::default();
        store.service(APP_SEED).create_identity(with_seed(NEXT_SEED), StoreType::Network).await.unwrap();

        let again = store.service(APP_SEED).create_identity(with_seed(AFTER_SEED), StoreType::Network).await;
        assert!(matches!(again, Err(IdentityError::KeyInUse(_))), "{:?}", again.err());
        *store.failing.lock().unwrap() = true;
        let offline = store.service(NEXT_SEED).create_identity(with_seed(AFTER_SEED), StoreType::Network).await;
        assert!(matches!(offline, Err(IdentityError::Unresolved(_))), "{:?}", offline.err());
    }

    #[test]
    fn test_is_address() {
        assert!(is_address(&"ab".repeat(32)));
        assert!(!is_address(&"ab".repeat(1952)));
        assert!(!is_address(&"zz".repeat(32)));
    }
}
