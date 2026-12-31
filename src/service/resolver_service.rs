use actix_http::header::{HeaderMap, IF_NONE_MATCH};
use ant_core::data::XorName;
use hex::{FromHex, ToHex};
use log::{debug, error, info};
use mockall::mock;
use std::net::Ipv4Addr;
use std::sync::Arc;
#[double]
use crate::client::ArchiveCachingClient;
/*#[double]
use crate::client::PointerCachingClient;*/
use crate::error::archive_error::ArchiveError;
use crate::error::GetError;
use crate::model::archive::Archive;
use crate::model::resolve::Resolve;
/*#[double]
use crate::service::access_checker::AccessChecker;*/
#[double]
use crate::service::pointer_name_resolver::PointerNameResolver;
use actix_web::web::Data;
/*#[double]
use crate::service::bookmark_resolver::BookmarkResolver;*/
use mockall_double::double;
use crate::service::identity_filter_service::ZoneSigner;
use crate::service::pointer_name_resolver::{ResolvedContent, ResolvedRecord};

#[derive(Clone)]
pub struct ResolvedAddress {
    pub is_found: bool,
    pub archive: Option<Arc<Archive>>,
    pub xor_name: XorName,
    pub file_path: String,
    pub is_resolved_from_mutable: bool,
    pub is_modified: bool,
    pub is_allowed: bool,
    pub ttl: u64,
    /// Text of a PNR `TXT` record, which is served instead of data at an address. `xor_name` is then a
    /// hash of the text, for the ETag.
    pub text: Option<String>,
    /// First document of the identity of a PNR `ID` record, whose head is served instead of data at
    /// an address. `xor_name` is then its address, until the head is known.
    pub identity: Option<String>,
    /// Who signed the PNR zones that led here, as they say. It isn't checked.
    pub zone_signers: Vec<ZoneSigner>,
}

/// BLAKE3 derive-key context for the ETag of a text. It differs from the address of a chunk with the same
/// content, as that is served with another content type.
const TEXT_ETAG_CONTEXT: &str = "anttp.pnr.text.etag.v1";

impl ResolvedAddress {
    pub fn new(is_found: bool, archive: Option<Arc<Archive>>, xor_name: XorName, file_path: String, is_resolved_from_mutable: bool, is_modified: bool, is_allowed: bool, ttl: u64) -> Self {
        ResolvedAddress { is_found, archive, xor_name, file_path, is_resolved_from_mutable, is_modified, is_allowed, ttl, text: None, identity: None, zone_signers: vec![] }
    }

    fn from_text(text: String, is_allowed: bool, ttl: u64, is_modified: impl FnOnce(&String) -> bool) -> Self {
        let hash = blake3::derive_key(TEXT_ETAG_CONTEXT, text.as_bytes());
        let is_modified = is_modified(&hex::encode(hash));
        ResolvedAddress { text: Some(text), ..Self::new(true, None, hash, "".to_string(), true, is_modified, is_allowed, ttl) }
    }

    /// The head of the identity can change when it is rotated, so it is resolved as mutable. Whether it
    /// was modified is only known once the head is.
    fn from_identity(address: XorName, is_allowed: bool, ttl: u64) -> Self {
        ResolvedAddress { identity: Some(hex::encode(address)), ..Self::new(true, None, address, "".to_string(), true, true, is_allowed, ttl) }
    }
}

/// Told of each host that content is resolved for, and the address of that content, before it is served.
pub type ContentObserver = Arc<dyn Fn(&str, &str) + Send + Sync>;

#[derive(Clone)]
pub struct ResolverService {
    archive_caching_client: ArchiveCachingClient,
    /*pointer_caching_client: PointerCachingClient,*/
    /*access_checker: Data<tokio::sync::Mutex<AccessChecker>>,
    bookmark_resolver: Data<tokio::sync::Mutex<BookmarkResolver>>,*/
    pointer_name_resolver: Data<PointerNameResolver>,
    ttl_default: u64,
    content_observer: Option<ContentObserver>,
}

impl ResolverService {
    pub fn new(archive_caching_client: ArchiveCachingClient,
               /*pointer_caching_client: PointerCachingClient,*/
               /*access_checker: Data<tokio::sync::Mutex<AccessChecker>>,
               bookmark_resolver: Data<tokio::sync::Mutex<BookmarkResolver>>,*/
               pointer_name_resolver: Data<PointerNameResolver>,
               ttl_default: u64,
    ) -> ResolverService {
        ResolverService { archive_caching_client, /*pointer_caching_client,*/ /*access_checker, bookmark_resolver,*/ pointer_name_resolver, ttl_default, content_observer: None }
    }

    pub fn with_content_observer(mut self, content_observer: Option<ContentObserver>) -> Self {
        self.content_observer = content_observer;
        self
    }
}

mock! {
    pub ResolverService {
        pub fn new(archive_caching_client: ArchiveCachingClient,
               /*pointer_caching_client: PointerCachingClient,*/
               /*access_checker: Data<tokio::sync::Mutex<AccessChecker>>,
               bookmark_resolver: Data<tokio::sync::Mutex<BookmarkResolver>>,*/
               pointer_name_resolver: Data<PointerNameResolver>,
               ttl_default: u64,
        ) -> Self;
        pub fn with_content_observer(self, content_observer: Option<ContentObserver>) -> Self;
        pub async fn resolve(&self,
                             hostname: &str,
                             path: &str,
                             headers: &HeaderMap
        ) -> Result<Option<ResolvedAddress>, GetError>;
        pub fn is_immutable_address(&self, chunk_address: &String) -> bool;
        pub fn is_mutable_address(&self, hex_address: &String) -> bool;
        pub async fn resolve_bookmark(&self, name: &String) -> Option<String>;
        pub async fn resolve_name(&self, name: &String) -> Option<String>;
        pub async fn resolve_name_with_signer(&self, name: &String) -> Option<(String, Option<ZoneSigner>)>;
    }
    impl Clone for ResolverService {
        fn clone(&self) -> Self;
    }
}

impl ResolverService {
    /// Resolves a host and path to what they lead to, or `None` if there is nothing there.
    ///
    /// Fails with `GetError::ArchiveIndexUnreadable` for data that can't be read enough to know whether it is
    /// an archive, or `GetError::DataNotFound` if there is none. It must not be taken for a plain file: its
    /// download could be cut short, and the signer of what the client has cached would be missed.
    pub async fn resolve(&self,
                         hostname: &str,
                         path: &str,
                         headers: &HeaderMap
    ) -> Result<Option<ResolvedAddress>, GetError> {
        let (source, file_path) = split_source(site_name(hostname), path);
        /*let is_allowed_default = self.access_checker.lock().await.is_allowed_default();*/
        let is_allowed_default = true;
        let resolved = self.resolve_archive_or_file(
            &source, &file_path, false, is_allowed_default, headers, 0, self.ttl_default).await?;
        if let (Some(content_observer), Some(resolved)) = (&self.content_observer, &resolved) {
            content_observer(hostname, &hex::encode(resolved.xor_name));
        }
        Ok(resolved)
    }

    async fn resolve_archive_or_file(
        &self,
        archive_directory: &String,
        archive_file_path: &String,
        is_resolved_from_mutable: bool,
        is_allowed: bool,
        headers: &HeaderMap,
        iteration: usize,
        ttl: u64,
    ) -> Result<Option<ResolvedAddress>, GetError> {
        if iteration > 10 {
            error!("cyclic reference loop - resolve aborting");
            Ok(None)
        } else if self.is_bookmark(archive_directory).await {
            debug!("found bookmark for [{}]", archive_directory);
            let resolved_address = &self.resolve_bookmark(archive_directory).await.unwrap_or_default();
            let is_allowed = is_allowed || self.is_allowed(archive_directory).await;
            Box::pin(self.resolve_archive_or_file(
                resolved_address, archive_file_path, true, is_allowed, headers, iteration + 1, ttl)).await
        } else if self.is_mutable_address(&archive_directory) {
            debug!("found mutable address for [{}]", archive_directory);
            /*let is_allowed = is_allowed || self.is_allowed(archive_directory).await;
            match self.analyze_simple(archive_directory).await {
                Some(data_address) => {
                    Box::pin(self.resolve_archive_or_file(
                        &data_address.to_hex(), archive_file_path, true, is_allowed, headers, iteration + 1, ttl)).await
                }
                None => None
            }*/
            Ok(None)
        } else if self.is_immutable_address(&archive_directory) {
            debug!("found immutable address for [{}]", archive_directory);
            let xor_name = match XorName::from_hex(archive_directory) {
                Ok(archive_address) => archive_address,
                Err(_) => return Ok(None)
            };
            let archive_directory_xor_name = xor_name.clone();
            let archive_directory_xor_name_hex: String = archive_directory_xor_name.encode_hex();
            let is_modified = self.is_modified(headers, &archive_directory);
            let is_allowed = is_allowed || self.is_allowed(archive_directory).await;

            if !is_modified || !is_allowed {
                Ok(Some(ResolvedAddress::new(true, None, archive_directory_xor_name, archive_file_path.clone(), is_resolved_from_mutable, is_modified, is_allowed, ttl)))
            } else {
                match self.archive_caching_client.archive_get(xor_name).await {
                    Ok(archive) => {
                        debug!("Found archive at [{}]", archive_directory_xor_name_hex);
                        Ok(Some(ResolvedAddress::new(true, Some(archive), archive_directory_xor_name, archive_file_path.clone(), is_resolved_from_mutable, is_modified, is_allowed, ttl)))
                    }
                    Err(ArchiveError::GetError(err @ (GetError::ArchiveIndexUnreadable(_) | GetError::DataNotFound(_)))) => Err(err),
                    Err(_) => {
                        info!("Found XOR address at [{}]", archive_directory_xor_name_hex);
                        Ok(Some(ResolvedAddress::new(true, None, archive_directory_xor_name, archive_file_path.clone(), is_resolved_from_mutable, is_modified, is_allowed, ttl)))
                    }
                }
            }
        } else if let Some(resolved_address) = self.pointer_name_resolver.resolve(archive_directory).await {
            debug!("found PNR record for [{}]", archive_directory);

            let is_allowed = is_allowed || self.is_allowed(archive_directory).await;
            let signer = resolved_address.signer;
            let resolved = match resolved_address.content {
                ResolvedContent::Address(address) => Box::pin(self.resolve_archive_or_file(
                    &address, archive_file_path, true, is_allowed, headers, iteration + 1, resolved_address.ttl)).await?,
                ResolvedContent::Text(text) if archive_file_path.is_empty() => Some(ResolvedAddress::from_text(
                    text, is_allowed, resolved_address.ttl, |e_tag| self.is_modified(headers, e_tag))),
                // a text has no files in it
                ResolvedContent::Text(_) => None,
                ResolvedContent::Identity(address) if archive_file_path.is_empty() => XorName::from_hex(&address).ok()
                    .map(|address| ResolvedAddress::from_identity(address, is_allowed, resolved_address.ttl)),
                // an identity document has no files in it
                ResolvedContent::Identity(_) => None,
            };
            Ok(resolved.map(|mut resolved| {
                resolved.zone_signers.extend(signer);
                resolved
            }))
        } else {
            debug!("Nothing found for [{}]", archive_directory);
            Ok(None)
        }
    }

    async fn is_allowed(&self, _address: &String) -> bool {
        /*let access_checker = self.access_checker.lock().await;
        access_checker.is_allowed(address)*/
        true
    }

    /*async fn analyze_simple(&self, address: &String) -> Option<DataAddress> {
        match PointerAddress::from_hex(address) {
            Ok(pointer_address) => match self.pointer_caching_client.pointer_get(&pointer_address).await.ok() {
                Some(pointer) => {
                    info!("Analyze found pointer at address [{}] with target [{}]", address, pointer.clone().target().to_hex());
                    Some(DataAddress::from_hex(pointer.clone().target().to_hex().as_str()).unwrap())
                }
                None => None
            }
            Err(_) => None
        }
    }*/

    fn is_modified(&self, headers: &HeaderMap, target_e_tag: &String) -> bool {
        // todo: should this check content-type too? seeing some json returned on web browser indexes for IMIM data
        if headers.contains_key(IF_NONE_MATCH) && let Some(header_value) = headers.get(IF_NONE_MATCH) {
            let source_e_tag = header_value.to_str().unwrap_or("").trim_matches('"');
            source_e_tag != target_e_tag.as_str()
        } else {
            true
        }
    }
    
    pub fn is_immutable_address(&self, chunk_address: &String) -> bool {
        chunk_address.len() == 64 && XorName::from_hex(chunk_address).ok().is_some()
    }

    pub fn is_mutable_address(&self, _hex_address: &String) -> bool {
        /*hex_address.len() == 96 && PublicKey::from_hex(hex_address).ok().is_some()*/
        false
    }

    async fn is_bookmark(&self, _name: &String) -> bool {
        /*self.bookmark_resolver.lock().await.is_bookmark(name)*/
        false
    }

    pub async fn resolve_bookmark(&self, _name: &String) -> Option<String> {
        /*self.bookmark_resolver.lock().await.resolve(name)*/
        None
    }

    /// The address that the name leads to. A name with a text has none.
    pub async fn resolve_name(&self, name: &String) -> Option<String> {
        self.resolve_name_with_signer(name).await.map(|(address, _)| address)
    }

    /// As [`Self::resolve_name`], with who signed the zone of the name, as it says. It isn't checked.
    pub async fn resolve_name_with_signer(&self, name: &String) -> Option<(String, Option<ZoneSigner>)> {
        match self.resolve_bookmark(name).await {
            Some(resolved_address) => Some((resolved_address.to_string(), None)),
            None => match self.pointer_name_resolver.resolve(name).await {
                Some(ResolvedRecord { content: ResolvedContent::Address(address), signer, .. }) => Some((address, signer)),
                Some(ResolvedRecord { content: ResolvedContent::Text(_) | ResolvedContent::Identity(_), .. }) | None => None
            }
        }
    }

    pub async fn resolve_name_item(&self, name: &String) -> Option<Resolve> {
        self.resolve_name(name).await.map(|resolved_address| Resolve {
            name: name.clone(),
            content: resolved_address,
        })
    }
}

/// The name or address of the site that a host is for, without its port. Empty if the host is AntTP
/// itself: an IP address or `localhost`. `.localhost` is removed, as `<name>.localhost:<port>` reaches
/// AntTP without a proxy.
fn site_name(hostname: &str) -> &str {
    const LOCALHOST: &str = "localhost";
    // an IPv6 address
    if hostname.starts_with('[') {
        return "";
    }
    let name = hostname.split_once(':').map_or(hostname, |(name, _)| name);
    if name.parse::<Ipv4Addr>().is_ok() || name.eq_ignore_ascii_case(LOCALHOST) {
        return "";
    }
    match name.rsplit_once('.') {
        Some((site, last)) if last.eq_ignore_ascii_case(LOCALHOST) => site,
        _ => name,
    }
}

/// The name or address to resolve, and the path of the file in it. The path only has the name or address
/// if the host has none: a host that leads nowhere is not found, whatever its path is, or anyone's
/// content could be served with its origin.
fn split_source(site: &str, path: &str) -> (String, String) {
    let (source, file_path) = if site.is_empty() { path.split_once('/').unwrap_or((path, "")) } else { (site, path) };
    (source.to_string(), file_path.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::MockArchiveCachingClient;
    use crate::service::pointer_name_resolver::MockPointerNameResolver;
    use actix_http::header::HeaderMap;

    const TARGET_ADDRESS: &str = "a40e045a6fbed33b27039aa8383c9dbf286e19a7265141c2da3085e0c8571527";

    fn create_test_service(
        archive_caching_client: MockArchiveCachingClient,
        pointer_name_resolver: MockPointerNameResolver,
    ) -> ResolverService {
        ResolverService::new(archive_caching_client, Data::new(pointer_name_resolver), 3600)
    }

    /// PNR mock resolving only `name` to `TARGET_ADDRESS` with the given TTL.
    fn pnr_resolving(name: &'static str, ttl: u64) -> MockPointerNameResolver {
        let mut mock_pnr = MockPointerNameResolver::default();
        mock_pnr.expect_resolve().returning(move |n| {
            if n == name { Some(ResolvedRecord::address(TARGET_ADDRESS.to_string(), ttl)) } else { None }
        });
        mock_pnr
    }

    #[tokio::test]
    async fn test_is_immutable_address() {
        let service = create_test_service(MockArchiveCachingClient::default(), MockPointerNameResolver::default());
        assert!(service.is_immutable_address(&TARGET_ADDRESS.to_string()));
        assert!(!service.is_immutable_address(&"short".to_string()));
    }

    #[tokio::test]
    async fn test_resolve_pnr_flow() {
        let mut mock_archive = MockArchiveCachingClient::default();
        mock_archive.expect_archive_get()
            .returning(|_| Err(crate::error::archive_error::ArchiveError::GetError(crate::error::GetError::RecordNotFound("test".to_string()))));

        let service = create_test_service(mock_archive, pnr_resolving("test.pnr", 120));
        let resolved = service.resolve("test.pnr", "", &HeaderMap::new()).await.unwrap().unwrap();

        assert!(resolved.is_found);
        assert!(resolved.is_resolved_from_mutable);
        assert_eq!(resolved.ttl, 120);
        assert_eq!(hex::encode(resolved.xor_name), TARGET_ADDRESS);
    }

    #[tokio::test]
    async fn test_observer_is_told_what_each_host_leads_to() {
        let mut mock_archive = MockArchiveCachingClient::default();
        mock_archive.expect_archive_get().returning(|_| Err(ArchiveError::GetError(GetError::RecordNotFound("test".to_string()))));
        let seen = Arc::new(std::sync::Mutex::new(vec![]));
        let observed = seen.clone();
        let service = create_test_service(mock_archive, pnr_resolving("my-site", 60))
            .with_content_observer(Some(Arc::new(move |host, address| observed.lock().unwrap().push((host.to_string(), address.to_string())))));

        let mut not_modified = HeaderMap::new();
        not_modified.insert(IF_NONE_MATCH, TARGET_ADDRESS.parse().unwrap());
        service.resolve("my-site", "page", &HeaderMap::new()).await.unwrap().unwrap();
        service.resolve("my-site:8080", "", &not_modified).await.unwrap().unwrap();
        // nothing is served, e.g. as the name can't be looked up
        assert!(service.resolve("unknown", "", &HeaderMap::new()).await.unwrap().is_none());
        let expected = ["my-site", "my-site:8080"].map(|host| (host.to_string(), TARGET_ADDRESS.to_string()));
        assert_eq!(*seen.lock().unwrap(), expected);
    }

    #[tokio::test]
    async fn test_resolve_unreadable_archive_index_errors() {
        let mut mock_archive = MockArchiveCachingClient::default();
        mock_archive.expect_archive_get()
            .returning(|_| Err(ArchiveError::GetError(GetError::ArchiveIndexUnreadable("chunk not found".to_string()))));
        let service = create_test_service(mock_archive, pnr_resolving("my-site", 60));

        // by name, and by address
        for (host, path) in [("my-site", ""), ("my-site", "file.txt"), (TARGET_ADDRESS, ""), ("", TARGET_ADDRESS)] {
            let error = service.resolve(host, path, &HeaderMap::new()).await.err().unwrap();
            assert!(matches!(error, GetError::ArchiveIndexUnreadable(_)), "{} {}", host, path);
            assert_eq!(actix_web::ResponseError::status_code(&error), actix_http::StatusCode::BAD_GATEWAY);
        }
    }

    #[tokio::test]
    async fn test_resolve_name_uses_pnr() {
        let service = create_test_service(MockArchiveCachingClient::default(), pnr_resolving("my-site", 60));

        assert_eq!(service.resolve_name(&"my-site".to_string()).await, Some(TARGET_ADDRESS.to_string()));
        assert_eq!(service.resolve_name(&"unknown".to_string()).await, None);
    }

    #[tokio::test]
    async fn test_resolve_unknown_name_not_found() {
        let service = create_test_service(MockArchiveCachingClient::default(), pnr_resolving("my-site", 60));
        assert!(service.resolve("unknown", "", &HeaderMap::new()).await.unwrap().is_none());
    }

    #[test]
    fn test_site_name() {
        for (host, site) in [
            ("mysite", "mysite"), ("docs.mysite", "docs.mysite"), ("mysite:8080", "mysite"),
            ("mysite.localhost:18888", "mysite"), ("docs.mysite.LocalHost", "docs.mysite"),
            ("", ""), ("localhost", ""), ("localhost:18888", ""), ("127.0.0.1:18888", ""), ("192.168.1.10", ""), ("[::1]:18888", ""),
            ("mylocalhost", "mylocalhost"), ("localhost.mysite", "localhost.mysite"),
        ] {
            assert_eq!(site_name(host), site, "{}", host);
        }
    }

    #[tokio::test]
    async fn test_host_that_is_not_found_does_not_use_the_path() {
        // the archive mock panics if an address is used
        let service = create_test_service(MockArchiveCachingClient::default(), pnr_resolving("docs", 60));
        for host in ["docs.mysite", "docs.mysite.localhost:18888", "unknown", "docs.example.com", &format!("{}.mysite", TARGET_ADDRESS), &format!("{}.com", TARGET_ADDRESS)] {
            for path in ["", "docs", "docs/page.html", TARGET_ADDRESS, &format!("docs/{}", TARGET_ADDRESS)] {
                assert!(service.resolve(host, path, &HeaderMap::new()).await.unwrap().is_none(), "{} {}", host, path);
            }
        }
    }

    #[tokio::test]
    async fn test_only_the_first_part_of_a_path_is_resolved() {
        let service = create_test_service(MockArchiveCachingClient::default(), pnr_resolving("docs", 60));
        for path in ["squatter.mysite/docs".to_string(), format!("unknown/{}", TARGET_ADDRESS), "/docs".to_string()] {
            assert!(service.resolve("127.0.0.1:18888", &path, &HeaderMap::new()).await.unwrap().is_none(), "{}", path);
        }
    }

    #[tokio::test]
    async fn test_localhost_and_ports_are_removed_from_hosts() {
        for (host, path) in [("docs.mysite", "a/b.txt"), ("docs.mysite:80", "a/b.txt"), ("docs.mysite.localhost:18888", "a/b.txt"),
                             ("localhost:18888", "docs.mysite/a/b.txt"), ("10.0.0.1:80", "docs.mysite/a/b.txt")] {
            let mut mock_archive = MockArchiveCachingClient::default();
            mock_archive.expect_archive_get().returning(|_| Err(ArchiveError::GetError(GetError::RecordNotFound("test".to_string()))));
            let service = create_test_service(mock_archive, pnr_resolving("docs.mysite", 60));
            let resolved = service.resolve(host, path, &HeaderMap::new()).await.unwrap().unwrap();
            assert_eq!((hex::encode(resolved.xor_name).as_str(), resolved.file_path.as_str()), (TARGET_ADDRESS, "a/b.txt"), "{}", host);
        }
    }

    #[tokio::test]
    async fn test_resolve_text() {
        let mut mock_pnr = MockPointerNameResolver::default();
        mock_pnr.expect_resolve().returning(|name| (name == "note").then(|| ResolvedRecord::text("hello".to_string(), 60)));
        let service = create_test_service(MockArchiveCachingClient::default(), mock_pnr);

        // by host, and by path on AntTP's own address
        for (host, path) in [("note", ""), ("", "note"), ("", "note/")] {
            let resolved = service.resolve(host, path, &HeaderMap::new()).await.unwrap().unwrap();
            assert_eq!((resolved.text.as_deref(), resolved.ttl, resolved.is_modified), (Some("hello"), 60, true));

            let mut headers = HeaderMap::new();
            headers.insert(IF_NONE_MATCH, format!("\"{}\"", hex::encode(resolved.xor_name)).parse().unwrap());
            assert!(!service.resolve(host, path, &headers).await.unwrap().unwrap().is_modified);
        }
        assert!(service.resolve("note", "some/path", &HeaderMap::new()).await.unwrap().is_none());
        assert!(service.resolve("", "unknown/note", &HeaderMap::new()).await.unwrap().is_none());
        assert_eq!(service.resolve_name(&"note".to_string()).await, None);
    }

    #[tokio::test]
    async fn test_resolve_identity() {
        let mut mock_pnr = MockPointerNameResolver::default();
        mock_pnr.expect_resolve().returning(|name| (name == "alice").then(|| ResolvedRecord::identity(TARGET_ADDRESS.to_string(), 60)));
        let service = create_test_service(MockArchiveCachingClient::default(), mock_pnr);

        for (host, path) in [("alice", ""), ("", "alice"), ("", "alice/")] {
            let resolved = service.resolve(host, path, &HeaderMap::new()).await.unwrap().unwrap();
            assert_eq!((resolved.identity.as_deref(), resolved.ttl), (Some(TARGET_ADDRESS), 60));
            // the head can change, so it is never cached as immutable
            assert!(resolved.is_resolved_from_mutable && resolved.is_modified && resolved.archive.is_none());
        }
        assert!(service.resolve("alice", "some/path", &HeaderMap::new()).await.unwrap().is_none());
        assert_eq!(service.resolve_name(&"alice".to_string()).await, None);
    }
}
