use ant_core::data::{MlDsaSecretKey, PointerTargetKind, XorName};
use log::{debug, error, warn};
use std::collections::HashSet;
use once_cell::sync::Lazy;
#[double]
use crate::client::ChunkCachingClient;
#[double]
use crate::client::PointerCachingClient;
use crate::model::pnr::{PnrRecordContent, ZoneChunk};
use crate::service::{pointer_key_from_name, validate_immutable_address};
use mockall::mock;
use mockall_double::double;

/// Maximum pointer hops followed when resolving a name (guards against cycles).
const MAX_POINTER_HOPS: usize = 10;

static PUBLIC_SUFFIX_LIST: Lazy<HashSet<&'static str>> = Lazy::new(|| {
    let mut s = HashSet::new();
    // TLDs (representative sample)
    s.insert("com");
    s.insert("org");
    s.insert("net");
    s.insert("edu");
    s.insert("gov");
    s.insert("io");
    s.insert("uk");
    s.insert("de");
    s.insert("jp");
    s.insert("fr");
    s.insert("au");
    s.insert("ca");
    s.insert("it");
    s.insert("ch");
    s.insert("nl");
    s.insert("no");
    s.insert("se");
    s.insert("es");
    s.insert("pt");
    s.insert("gr");
    s.insert("ru");
    s.insert("cn");
    s.insert("in");
    s.insert("br");
    s.insert("za");
    s.insert("mx");
    s.insert("ar");
    s.insert("cl");
    s.insert("co");
    s.insert("pe");
    s.insert("ve");
    s.insert("ec");
    s.insert("uy");
    s.insert("py");
    s.insert("bo");
    s.insert("gy");
    s.insert("sr");
    s.insert("gf");

    // SLDs (representative sample)
    s.insert("co.uk");
    s.insert("org.uk");
    s.insert("me.uk");
    s.insert("com.au");
    s.insert("org.au");
    s.insert("com.br");
    s.insert("org.br");
    s.insert("com.cn");
    s.insert("org.cn");
    s.insert("net.cn");
    s.insert("ac.uk");
    s.insert("gov.uk");
    s.insert("ltd.uk");
    s.insert("plc.uk");
    s.insert("sch.uk");
    s.insert("co.jp");
    s.insert("or.jp");
    s.insert("ne.jp");
    s.insert("ac.jp");
    s.insert("ad.jp");
    s.insert("ed.jp");
    s.insert("go.jp");
    s.insert("gr.jp");
    s.insert("lg.jp");

    s
});

/// What a name leads to.
#[derive(Debug, PartialEq, Eq)]
pub enum ResolvedContent {
    /// From an `A` record, or the pointer target of a name that has no zone record.
    Address(String),
    /// From a `TXT` record.
    Text(String),
    /// From an `ID` record of an immutable zone: the address of the first document of an identity.
    Identity(String),
}

#[derive(Debug)]
pub struct ResolvedRecord {
    pub content: ResolvedContent,
    pub ttl: u64,
}

impl ResolvedRecord {
    pub fn address(address: String, ttl: u64) -> Self {
        Self { content: ResolvedContent::Address(address), ttl }
    }

    pub fn text(text: String, ttl: u64) -> Self {
        Self { content: ResolvedContent::Text(text), ttl }
    }

    pub fn identity(address: String, ttl: u64) -> Self {
        Self { content: ResolvedContent::Identity(address), ttl }
    }
}

#[derive(Clone)]
pub struct PointerNameResolver {
    pointer_caching_client: PointerCachingClient,
    chunk_caching_client: ChunkCachingClient,
    resolver_secret_key: MlDsaSecretKey,
    ttl_default: u64,
}

mock! {
    pub PointerNameResolver {
        pub fn new(pointer_caching_client: PointerCachingClient, chunk_caching_client: ChunkCachingClient, resolver_secret_key: MlDsaSecretKey, ttl_default: u64) -> Self;
        pub async fn is_resolved(&self, name: &String) -> bool;
        pub async fn resolve(&self, name: &String) -> Option<ResolvedRecord>;
    }
    impl Clone for PointerNameResolver {
        fn clone(&self) -> Self;
    }
}

/// The end of a resolved pointer chain: the zone chunk and the pointers that led to it.
struct ResolvedChain {
    zone_address: XorName,
    pointer_addresses: Vec<XorName>,
    is_immutable: bool,
    /// Whether the pointer to the zone chunk can never change again
    is_final: bool,
}

impl PointerNameResolver {
    pub fn new(pointer_caching_client: PointerCachingClient, chunk_caching_client: ChunkCachingClient, resolver_secret_key: MlDsaSecretKey, ttl_default: u64) -> PointerNameResolver {
        PointerNameResolver { pointer_caching_client, chunk_caching_client, resolver_secret_key, ttl_default }
    }

    pub async fn is_resolved(&self, name: &String) -> bool {
        self.resolve(name).await.is_some()
    }

    pub fn validate_pnr_name(name: &str) -> bool {
        if name.is_empty() || name.len() > 63 {
            return false;
        }
        if name.starts_with('-') || name.ends_with('-') {
            return false;
        }
        name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
    }

    fn split_name(name: &str) -> (String, String) {
        let parts: Vec<&str> = name.split('.').collect();
        if parts.len() <= 1 {
            return (name.to_string(), "".to_string());
        }

        // Check for known SLDs (2 parts)
        if parts.len() >= 3 {
            let last_two = format!("{}.{}", parts[parts.len() - 2], parts[parts.len() - 1]);
            if PUBLIC_SUFFIX_LIST.contains(last_two.as_str()) {
                let zone_name = format!("{}.{}", parts[parts.len() - 3], last_two);
                let sub_name = parts[..parts.len() - 3].join(".");
                return (zone_name, sub_name);
            }
        }

        // Check for known TLDs (1 part)
        if parts.len() >= 2 {
            let last_one = parts[parts.len() - 1];
            if PUBLIC_SUFFIX_LIST.contains(last_one) {
                let zone_name = format!("{}.{}", parts[parts.len() - 2], last_one);
                let sub_name = parts[..parts.len() - 2].join(".");
                return (zone_name, sub_name);
            }
        }

        // Special case: "test.name" in tests is often used as a single part zone name
        // or the second part is not in our restricted sample TLD list.
        // If we have "test.name", we might want "test.name" to be the zone name if it's treated as a single PNR name.
        // But traditional PNR names might not have dots unless they are sub-names.
        
        // If the last part is not a known TLD/SLD, we assume the last part IS the zone name.
        let zone_name = parts[parts.len() - 1].to_string();
        let sub_name = parts[..parts.len() - 1].join(".");
        (zone_name, sub_name)
    }

    pub async fn resolve(&self, name: &String) -> Option<ResolvedRecord> {
        if !Self::validate_pnr_name(name) {
            return None;
        }

        let (zone_name, sub_name) = Self::split_name(name);
        let (resolver_owner, _) = pointer_key_from_name(&self.resolver_secret_key, zone_name.as_str());
        let resolver_address = ant_core::data::pointer_address(&resolver_owner);
        debug!("resolve: name={}, zone_name={}, sub_name={}, resolver_address={}", name, zone_name, sub_name, hex::encode(resolver_address));

        let chain = self.resolve_chain(resolver_address).await?;
        let resolved_record = match self.resolve_map(&chain.zone_address, &sub_name).await {
            Some(Ok(resolved_record)) => {
                // use resolved record TTL to update TTLs for cache
                for pointer_address in &chain.pointer_addresses {
                    let _ = self.pointer_caching_client.pointer_update_ttl(pointer_address, resolved_record.ttl).await;
                }
                resolved_record
            }
            Some(Err(e)) => {
                warn!("Ignoring invalid record for [{}]: {}", name, e);
                return None;
            }
            // no zone record: a bare name resolves to the pointer target itself
            None if sub_name.is_empty() => ResolvedRecord::address(hex::encode(chain.zone_address), self.ttl_default),
            None => return None,
        };
        if chain.is_immutable && let ResolvedContent::Address(address) | ResolvedContent::Identity(address) = &resolved_record.content
            && let Err(e) = validate_immutable_address(address) {
            warn!("Ignoring invalid immutable address for record in immutable PNR zone '{}': {}", name, e);
            return None;
        }
        // whoever holds the seed of a zone that can change could redirect the name to another identity
        if matches!(resolved_record.content, ResolvedContent::Identity(_)) && !(chain.is_immutable && chain.is_final) {
            warn!("Ignoring ID record of [{}]: ID records are only allowed in immutable PNR zones", name);
            return None;
        }
        Some(resolved_record)
    }

    /// Follows the pointer chain from the public resolver pointer to the zone chunk.
    /// A resolver pointer targeting a chunk directly is an immutable zone.
    async fn resolve_chain(&self, resolver_address: XorName) -> Option<ResolvedChain> {
        let mut seen = HashSet::new();
        let mut pointer_addresses = Vec::new();
        let mut at = resolver_address;
        for hop in 0..MAX_POINTER_HOPS {
            if !seen.insert(at) {
                error!("cyclic pointer chain at [{}] - resolve aborting", hex::encode(at));
                return None;
            }
            let pointer = match self.pointer_caching_client.pointer_get(&at).await {
                Ok(pointer) => pointer,
                Err(_) => {
                    debug!("no pointer found at [{}]", hex::encode(at));
                    return None;
                }
            };
            pointer_addresses.push(at);
            let target = pointer.target();
            match target.kind() {
                Some(PointerTargetKind::Chunk) => return Some(ResolvedChain {
                    zone_address: target.address,
                    pointer_addresses,
                    is_immutable: hop == 0,
                    is_final: pointer.is_terminal(),
                }),
                Some(PointerTargetKind::Pointer) => at = target.address,
                None => {
                    warn!("unknown pointer target kind [{}] at [{}]", target.kind_tag(), hex::encode(at));
                    return None;
                }
            }
        }
        error!("pointer chain from [{}] exceeds {} hops - resolve aborting", hex::encode(resolver_address), MAX_POINTER_HOPS);
        None
    }

    /// The record of the sub-name, or why it is invalid. `None` if there is no such record or zone.
    async fn resolve_map(&self, zone_address: &XorName, sub_name: &String) -> Option<Result<ResolvedRecord, &'static str>> {
        match self.chunk_caching_client.chunk_get_internal(zone_address).await {
            // a signed zone is read the same way, without checking its signature
            Ok(chunk) => match ZoneChunk::parse(&chunk.content) {
                Ok(pnr_zone) => {
                    debug!("deserialized {} PNR records", pnr_zone.records.len());
                    match pnr_zone.records.get(sub_name) {
                        Some(pnr_record) => {
                            debug!("found PNR record for sub_name: '{}'", sub_name);
                            Some(pnr_record.content().map(|content| match content {
                                PnrRecordContent::Address(address) => ResolvedRecord::address(address.to_string(), pnr_record.ttl),
                                PnrRecordContent::Text(text) => ResolvedRecord::text(text.to_string(), pnr_record.ttl),
                                PnrRecordContent::Identity(address) => ResolvedRecord::identity(address.to_string(), pnr_record.ttl),
                            }))
                        }
                        None => {
                            debug!("no PNR record found for sub_name: '{}'", sub_name);
                            None
                        }
                    }
                }
                Err(e) => {
                    warn!("failed to deserialize chunk as PNR records: {}", e);
                    None
                }
            },
            Err(e) => {
                warn!("failed to get chunk content: {:?}", e);
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{MockChunkCachingClient, MockPointerCachingClient};
    use crate::error::chunk_error::ChunkError;
    use crate::error::pointer_error::PointerError;
    use crate::error::GetError;
    use crate::model::pnr::PnrRecord;
    use ant_core::data::{ml_dsa_65, pointer_address, DataChunk, MlDsaPublicKey, Pointer, PointerTarget, FINAL_COUNTER};
    use bytes::Bytes;
    use std::collections::HashMap;

    const RECORD_ADDRESS: &str = "a40e045a6fbed33b27039aa8383c9dbf286e19a7265141c2da3085e0c8571527";

    fn address(address: &str) -> ResolvedContent {
        ResolvedContent::Address(address.to_string())
    }

    fn resolver_key() -> MlDsaSecretKey {
        ml_dsa_65().generate_keypair_from_seed(&[3u8; 32]).1
    }

    fn resolver_owner(zone_name: &str) -> (MlDsaPublicKey, MlDsaSecretKey) {
        pointer_key_from_name(&resolver_key(), zone_name)
    }

    fn zone_chunk(records: HashMap<String, PnrRecord>) -> DataChunk {
        DataChunk::from_content(ZoneChunk::write("zone", &records, &"0".repeat(64), None).unwrap())
    }

    /// Mock pointer client serving the given records by address (anything else is not found).
    fn pointers(records: Vec<Pointer>) -> MockPointerCachingClient {
        let by_address: HashMap<XorName, Pointer> = records.into_iter().map(|p| (p.address(), p)).collect();
        let mut mock = MockPointerCachingClient::default();
        let lookup = by_address.clone();
        mock.expect_pointer_get().returning(move |address| lookup.get(address).cloned()
            .ok_or_else(|| PointerError::GetError(GetError::RecordNotFound("not found".to_string()))));
        mock.expect_pointer_update_ttl().returning(move |address, _| by_address.get(address).cloned()
            .ok_or_else(|| PointerError::GetError(GetError::RecordNotFound("not found".to_string()))));
        mock
    }

    fn chunks(chunk: DataChunk) -> MockChunkCachingClient {
        let mut mock = MockChunkCachingClient::default();
        mock.expect_chunk_get_internal().returning(move |address| {
            if *address == chunk.address { Ok(chunk.clone()) } else { Err(ChunkError::GetError(GetError::RecordNotFound("not found".to_string()))) }
        });
        mock
    }

    fn resolver(pointer_client: MockPointerCachingClient, chunk_client: MockChunkCachingClient) -> PointerNameResolver {
        PointerNameResolver::new(pointer_client, chunk_client, resolver_key(), 3600)
    }

    /// Mutable zone: resolver pointer (final transfer) -> personal pointer -> zone chunk.
    fn mutable_zone(zone_name: &str, chunk: &DataChunk) -> Vec<Pointer> {
        let (personal_owner, personal_sk) = ml_dsa_65().generate_keypair_from_seed(&[4u8; 32]);
        let personal = Pointer::create(&personal_sk, &personal_owner, PointerTarget::new(PointerTargetKind::Chunk, chunk.address)).unwrap();
        let (owner, sk) = resolver_owner(zone_name);
        let public = Pointer::sign(&sk, &owner, FINAL_COUNTER, PointerTarget::new(PointerTargetKind::Pointer, personal.address())).unwrap();
        vec![public, personal]
    }

    /// Immutable zone: resolver pointer (final freeze) -> zone chunk.
    fn immutable_zone(zone_name: &str, chunk: &DataChunk) -> Vec<Pointer> {
        let (owner, sk) = resolver_owner(zone_name);
        vec![Pointer::sign(&sk, &owner, FINAL_COUNTER, PointerTarget::new(PointerTargetKind::Chunk, chunk.address)).unwrap()]
    }

    #[test]
    fn test_validate_pnr_name() {
        assert!(PointerNameResolver::validate_pnr_name("test"));
        assert!(PointerNameResolver::validate_pnr_name("test-name"));
        assert!(PointerNameResolver::validate_pnr_name("sub.test-name"));
        assert!(PointerNameResolver::validate_pnr_name("a".repeat(63).as_str()));

        assert!(!PointerNameResolver::validate_pnr_name(""));
        assert!(!PointerNameResolver::validate_pnr_name("-test"));
        assert!(!PointerNameResolver::validate_pnr_name("test-"));
        assert!(!PointerNameResolver::validate_pnr_name("a".repeat(64).as_str()));
        assert!(!PointerNameResolver::validate_pnr_name("test_name"));
    }

    #[test]
    fn test_split_name() {
        assert_eq!(PointerNameResolver::split_name("zone"), ("zone".to_string(), "".to_string()));
        assert_eq!(PointerNameResolver::split_name("sub.zone"), ("zone".to_string(), "sub".to_string()));
        assert_eq!(PointerNameResolver::split_name("sub1.sub2.zone"), ("zone".to_string(), "sub1.sub2".to_string()));
        assert_eq!(PointerNameResolver::split_name("zone.com"), ("zone.com".to_string(), "".to_string()));
        assert_eq!(PointerNameResolver::split_name("sub.zone.com"), ("zone.com".to_string(), "sub".to_string()));
        assert_eq!(PointerNameResolver::split_name("zone.co.uk"), ("zone.co.uk".to_string(), "".to_string()));
        assert_eq!(PointerNameResolver::split_name("sub.zone.co.uk"), ("zone.co.uk".to_string(), "sub".to_string()));
    }

    #[tokio::test]
    async fn test_resolve_invalid_or_unknown_name() {
        let resolver = resolver(pointers(vec![]), MockChunkCachingClient::default());
        assert!(resolver.resolve(&"".to_string()).await.is_none());
        assert!(resolver.resolve(&"unknown".to_string()).await.is_none());
        assert!(!resolver.is_resolved(&"unknown".to_string()).await);
    }

    #[tokio::test]
    async fn test_resolve_mutable_zone_default_and_sub_name() {
        let chunk = zone_chunk(HashMap::from([
            ("".to_string(), PnrRecord::a(RECORD_ADDRESS.to_string(), 120)),
            ("www".to_string(), PnrRecord::a("not-immutable-is-ok-when-mutable".to_string(), 30)),
        ]));
        let resolver = resolver(pointers(mutable_zone("zone", &chunk)), chunks(chunk));

        let default = resolver.resolve(&"zone".to_string()).await.unwrap();
        assert_eq!(default.content, address(RECORD_ADDRESS));
        assert_eq!(default.ttl, 120);
        let sub = resolver.resolve(&"www.zone".to_string()).await.unwrap();
        assert_eq!(sub.content, address("not-immutable-is-ok-when-mutable"));
        assert_eq!(sub.ttl, 30);
        assert!(resolver.resolve(&"missing.zone".to_string()).await.is_none());
    }

    #[tokio::test]
    async fn test_resolve_immutable_zone() {
        let chunk = zone_chunk(HashMap::from([
            ("".to_string(), PnrRecord::a(RECORD_ADDRESS.to_string(), 60)),
            ("bad".to_string(), PnrRecord::a("short".to_string(), 60)),
        ]));
        let resolver = resolver(pointers(immutable_zone("zone", &chunk)), chunks(chunk));

        assert_eq!(resolver.resolve(&"zone".to_string()).await.unwrap().content, address(RECORD_ADDRESS));
        // immutable zones may only point at immutable addresses
        assert!(resolver.resolve(&"bad.zone".to_string()).await.is_none());
    }

    #[tokio::test]
    async fn test_resolve_text_in_mutable_and_immutable_zones() {
        let invalid = PnrRecord { address: None, ..PnrRecord::a("".to_string(), 60) };
        let records = |default: PnrRecord| HashMap::from([("".to_string(), default), ("empty".to_string(), PnrRecord::txt("".to_string(), 30))]);
        for zone in [mutable_zone, immutable_zone] {
            let chunk = zone_chunk(records(PnrRecord::txt("hello".to_string(), 120)));
            let text = resolver(pointers(zone("zone", &chunk)), chunks(chunk));
            let default = text.resolve(&"zone".to_string()).await.unwrap();
            assert_eq!((default.content, default.ttl), (ResolvedContent::Text("hello".to_string()), 120));
            assert_eq!(text.resolve(&"empty.zone".to_string()).await.unwrap().content, ResolvedContent::Text("".to_string()));

            // an invalid record is not served as the zone itself
            let chunk = zone_chunk(records(invalid.clone()));
            let resolver = resolver(pointers(zone("zone", &chunk)), chunks(chunk));
            assert!(resolver.resolve(&"zone".to_string()).await.is_none());
        }
    }

    #[tokio::test]
    async fn test_resolve_identity_only_in_immutable_zones() {
        let records = || HashMap::from([
            ("".to_string(), PnrRecord::id(RECORD_ADDRESS.to_string(), 60)),
            ("bad".to_string(), PnrRecord::id("short".to_string(), 60)),
        ]);
        let chunk = zone_chunk(records());
        let immutable = resolver(pointers(immutable_zone("zone", &chunk)), chunks(chunk));
        let resolved = immutable.resolve(&"zone".to_string()).await.unwrap();
        assert_eq!((resolved.content, resolved.ttl), (ResolvedContent::Identity(RECORD_ADDRESS.to_string()), 60));
        assert!(immutable.resolve(&"bad.zone".to_string()).await.is_none());

        // e.g. written by another client
        let chunk = zone_chunk(records());
        let mutable = resolver(pointers(mutable_zone("zone", &chunk)), chunks(chunk));
        assert!(mutable.resolve(&"zone".to_string()).await.is_none());

        // a resolver pointer that is not final could still be redirected
        let chunk = zone_chunk(records());
        let (owner, sk) = resolver_owner("zone");
        let not_final = Pointer::create(&sk, &owner, PointerTarget::new(PointerTargetKind::Chunk, chunk.address)).unwrap();
        let resolver = resolver(pointers(vec![not_final]), chunks(chunk));
        assert!(resolver.resolve(&"zone".to_string()).await.is_none());
    }

    #[tokio::test]
    async fn test_resolve_signed_zone() {
        // hosts are resolved without checking the signature, which the API reports
        let records = HashMap::from([("".to_string(), PnrRecord::a(RECORD_ADDRESS.to_string(), 60))]);
        let bytes = ZoneChunk::write("zone", &records, &"0".repeat(64), Some((&resolver_key(), &"1".repeat(64)))).unwrap();
        let chunk = DataChunk::from_content(bytes);
        let resolver = resolver(pointers(mutable_zone("zone", &chunk)), chunks(chunk));

        assert_eq!(resolver.resolve(&"zone".to_string()).await.unwrap().content, address(RECORD_ADDRESS));
    }

    #[tokio::test]
    async fn test_resolve_pointer_target_without_zone_records() {
        // a resolver pointer to a non-zone chunk resolves the bare name to the chunk itself
        let chunk = DataChunk::from_content(Bytes::from_static(b"not a pnr zone"));
        let resolver = resolver(pointers(immutable_zone("zone", &chunk)), chunks(chunk.clone()));

        assert_eq!(resolver.resolve(&"zone".to_string()).await.unwrap().content, address(&hex::encode(chunk.address)));
        assert!(resolver.resolve(&"www.zone".to_string()).await.is_none());
    }

    #[tokio::test]
    async fn test_resolve_pointer_cycle_aborts() {
        let (owner, sk) = resolver_owner("zone");
        let (other_owner, other_sk) = ml_dsa_65().generate_keypair_from_seed(&[5u8; 32]);
        let public = Pointer::create(&sk, &owner, PointerTarget::new(PointerTargetKind::Pointer, pointer_address(&other_owner))).unwrap();
        let back = Pointer::create(&other_sk, &other_owner, PointerTarget::new(PointerTargetKind::Pointer, pointer_address(&owner))).unwrap();
        let resolver = resolver(pointers(vec![public, back]), MockChunkCachingClient::default());

        assert!(resolver.resolve(&"zone".to_string()).await.is_none());
    }
}
