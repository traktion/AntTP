use actix_http::header::{HeaderMap, IF_NONE_MATCH};
use ant_core::data::XorName;
use hex::{FromHex, ToHex};
use log::{debug, error, info};
use mockall::mock;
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
use crate::service::pointer_name_resolver::{ResolvedContent, ResolvedRecord};

#[derive(Clone)]
pub struct ResolvedAddress {
    pub is_found: bool,
    pub archive: Option<Archive>,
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
}

/// BLAKE3 derive-key context for the ETag of a text. It differs from the address of a chunk with the same
/// content, as that is served with another content type.
const TEXT_ETAG_CONTEXT: &str = "anttp.pnr.text.etag.v1";

impl ResolvedAddress {
    pub fn new(is_found: bool, archive: Option<Archive>, xor_name: XorName, file_path: String, is_resolved_from_mutable: bool, is_modified: bool, is_allowed: bool, ttl: u64) -> Self {
        ResolvedAddress { is_found, archive, xor_name, file_path, is_resolved_from_mutable, is_modified, is_allowed, ttl, text: None, identity: None }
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

#[derive(Clone)]
pub struct ResolverService {
    archive_caching_client: ArchiveCachingClient,
    /*pointer_caching_client: PointerCachingClient,*/
    /*access_checker: Data<tokio::sync::Mutex<AccessChecker>>,
    bookmark_resolver: Data<tokio::sync::Mutex<BookmarkResolver>>,*/
    pointer_name_resolver: Data<PointerNameResolver>,
    ttl_default: u64,
}

impl ResolverService {
    pub fn new(archive_caching_client: ArchiveCachingClient,
               /*pointer_caching_client: PointerCachingClient,*/
               /*access_checker: Data<tokio::sync::Mutex<AccessChecker>>,
               bookmark_resolver: Data<tokio::sync::Mutex<BookmarkResolver>>,*/
               pointer_name_resolver: Data<PointerNameResolver>,
               ttl_default: u64,
    ) -> ResolverService {
        ResolverService { archive_caching_client, /*pointer_caching_client,*/ /*access_checker, bookmark_resolver,*/ pointer_name_resolver, ttl_default }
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
        pub async fn resolve(&self,
                             hostname: &str,
                             path: &str,
                             headers: &HeaderMap
        ) -> Result<Option<ResolvedAddress>, GetError>;
        pub fn is_immutable_address(&self, chunk_address: &String) -> bool;
        pub fn is_mutable_address(&self, hex_address: &String) -> bool;
        pub async fn resolve_bookmark(&self, name: &String) -> Option<String>;
        pub async fn resolve_name(&self, name: &String) -> Option<String>;
    }
    impl Clone for ResolverService {
        fn clone(&self) -> Self;
    }
}

impl ResolverService {
    /// Resolves a host and path to what they lead to, or `None` if there is nothing there.
    ///
    /// Fails with `GetError::ArchiveIndexUnreadable` for a tar whose end can't be read, which must not be
    /// served as a plain file: it may be an archive, and its download would be cut short.
    pub async fn resolve(&self,
                         hostname: &str,
                         path: &str,
                         headers: &HeaderMap
    ) -> Result<Option<ResolvedAddress>, GetError> {
        let path_parts = self.get_path_parts(&hostname, &path).await;
        let (archive_addr, archive_file_name, file_path) = self.assign_path_parts(&path_parts);
        /*let is_allowed_default = self.access_checker.lock().await.is_allowed_default();*/
        let is_allowed_default = true;
        self.resolve_archive_or_file(
            &archive_addr, &archive_file_name, &file_path, false, is_allowed_default, headers, 0, self.ttl_default).await
    }

    async fn resolve_archive_or_file(
        &self,
        archive_directory: &String,
        archive_file_name: &String,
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
                resolved_address, archive_file_name, archive_file_path, true, is_allowed, headers, iteration + 1, ttl)).await
        } else if self.is_bookmark(archive_file_name).await {
            debug!("found bookmark for [{}]", archive_file_name);
            let resolved_address = &self.resolve_bookmark(archive_file_name).await.unwrap_or_default();
            let is_allowed = is_allowed || self.is_allowed(archive_file_name).await;
            Box::pin(self.resolve_archive_or_file(
                archive_directory, resolved_address, archive_file_path, true, is_allowed, headers, iteration + 1, ttl)).await
        } else if self.is_mutable_address(&archive_directory) {
            debug!("found mutable address for [{}]", archive_directory);
            /*let is_allowed = is_allowed || self.is_allowed(archive_directory).await;
            match self.analyze_simple(archive_directory).await {
                Some(data_address) => {
                    Box::pin(self.resolve_archive_or_file(
                        &data_address.to_hex(), archive_file_name, archive_file_path, true, is_allowed, headers, iteration + 1, ttl)).await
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
                    Err(ArchiveError::GetError(err @ GetError::ArchiveIndexUnreadable(_))) => Err(err),
                    Err(_) => {
                        info!("Found XOR address at [{}]", archive_directory_xor_name_hex);
                        Ok(Some(ResolvedAddress::new(true, None, archive_directory_xor_name, archive_file_path.clone(), is_resolved_from_mutable, is_modified, is_allowed, ttl)))
                    }
                }
            }
        } else if self.is_immutable_address(&archive_file_name) {
            let archive_address = match XorName::from_hex(archive_file_name) {
                Ok(archive_address) => archive_address,
                Err(_) => return Ok(None)
            };
            let archive_file_name_xor_name = archive_address.clone();
            let archive_file_name_xor_name_hex: String = archive_file_name_xor_name.encode_hex();
            let is_modified = self.is_modified(headers, &archive_file_name);
            let is_allowed = is_allowed || self.is_allowed(archive_file_name).await;
            info!("Found XOR address at [{}]", archive_file_name_xor_name_hex);
            Ok(Some(ResolvedAddress::new(true, None, archive_file_name_xor_name, archive_file_path.clone(), is_resolved_from_mutable, is_modified, is_allowed, ttl)))
        } else if let Some(resolved_address) = self.pointer_name_resolver.resolve(archive_directory).await {
            debug!("found PNR record for [{}]", archive_directory);

            let is_allowed = is_allowed || self.is_allowed(archive_file_name).await;
            match resolved_address.content {
                ResolvedContent::Address(address) => Box::pin(self.resolve_archive_or_file(
                    &address, archive_file_name, archive_file_path, true, is_allowed, headers, iteration + 1, resolved_address.ttl)).await,
                ResolvedContent::Text(text) if archive_file_path.is_empty() => Ok(Some(ResolvedAddress::from_text(
                    text, is_allowed, resolved_address.ttl, |e_tag| self.is_modified(headers, e_tag)))),
                // a text has no files in it
                ResolvedContent::Text(_) => Ok(None),
                ResolvedContent::Identity(address) if archive_file_path.is_empty() => Ok(XorName::from_hex(&address).ok()
                    .map(|address| ResolvedAddress::from_identity(address, is_allowed, resolved_address.ttl))),
                // an identity document has no files in it
                ResolvedContent::Identity(_) => Ok(None),
            }
        } else if let Some(resolved_address) = self.pointer_name_resolver.resolve(archive_file_name).await {
            debug!("found PNR record for [{}]", archive_file_name);

            let is_allowed = is_allowed || self.is_allowed(archive_file_name).await;
            match resolved_address.content {
                ResolvedContent::Address(address) => Box::pin(self.resolve_archive_or_file(
                    archive_directory, &address, archive_file_path, true, is_allowed, headers, iteration + 1, resolved_address.ttl)).await,
                // only served by its own name, not as a file of something that wasn't found
                ResolvedContent::Text(_) | ResolvedContent::Identity(_) => Ok(None),
            }
        } else {
            debug!("Failed to find archive or filename [{:?}]", archive_file_name);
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
        match self.resolve_bookmark(name).await {
            Some(resolved_address) => Some(resolved_address.to_string()),
            None => match self.pointer_name_resolver.resolve(name).await {
                Some(ResolvedRecord { content: ResolvedContent::Address(address), .. }) => Some(address),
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

    fn assign_path_parts(&self, path_parts: &Vec<String>) -> (String, String, String) {
        if path_parts.len() > 1 {
            (path_parts[0].to_string(), path_parts[1].to_string(), path_parts[1..].join("/").to_string())
        } else if path_parts.len() > 0 {
            (path_parts[0].to_string(), "".to_string(), "".to_string())
        } else {
            ("".to_string(), "".to_string(), "".to_string())
        }
    }

    async fn get_path_parts(&self, hostname: &str, path: &str) -> Vec<String> {
        // assert: <address>.any.domain.name as acceptable format
        let hostname_parts = hostname.split(".").map(|s| s.to_string()).collect::<Vec<String>>();
        let address = if hostname_parts.len() > 1 {
            hostname_parts[0].clone()
        } else {
            hostname.to_string()
        };
        if self.is_valid_address(&address).await {
            let mut subdomain_parts = Vec::new();
            subdomain_parts.push(address);
            let path_parts = path.split("/")
                .map(str::to_string)
                .collect::<Vec<String>>();
            subdomain_parts.append(&mut path_parts.clone());
            subdomain_parts
        } else if self.pointer_name_resolver.is_resolved(&hostname.to_string()).await {
            let mut subdomain_parts = Vec::new();
            subdomain_parts.push(hostname.to_string());
            let path_parts = path.split("/")
                .map(str::to_string)
                .collect::<Vec<String>>();
            subdomain_parts.append(&mut path_parts.clone());
            subdomain_parts
        } else {
            path.split("/")
                .map(str::to_string)
                .collect::<Vec<String>>()
        }
    }

    async fn is_valid_address(&self, address: &String) -> bool {
        // todo: convert to proxy enabled check?
        self.is_immutable_address(address)
            || self.is_mutable_address(address)
            || self.is_bookmark(address).await
            || self.pointer_name_resolver.is_resolved(address).await
    }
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
        mock_pnr.expect_is_resolved().returning(move |n| n == name);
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

    #[tokio::test]
    async fn test_resolve_text() {
        let mut mock_pnr = MockPointerNameResolver::default();
        mock_pnr.expect_is_resolved().returning(|name| name == "note");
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
        mock_pnr.expect_is_resolved().returning(|name| name == "alice");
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
