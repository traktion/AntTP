use std::{env, fs, io};
use std::fs::create_dir;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use actix_multipart::form::MultipartForm;
use actix_multipart::form::tempfile::TempFile;
use actix_web::HttpRequest;
use actix_web::web::{Bytes, Data};
use ant_core::data::XorName;
use log::{debug, info, warn};
use sanitize_filename::sanitize;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;
use tar::Builder;
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use bytes::BytesMut;
use hex::{FromHex, ToHex};
use mockall_double::double;
use tokio::sync::Mutex as TokioMutex;
#[double]
use crate::client::ArchiveCachingClient;
use crate::config::anttp_config::AntTpConfig;
use crate::config::app_config::AppConfig;
use crate::controller::StoreType;
use crate::error::archive_error::ArchiveError;
use crate::error::identity_error::IdentityError;
use crate::error::{GetError, UpdateError};
use crate::model::archive::{Archive, DataAddressOffset, FileSigner, KeptSignature};
use crate::model::path_detail::PathDetail;
use crate::service::archive_helper::{ArchiveHelper, ArchiveInfo};
#[double]
use crate::service::file_service::FileService;
#[double]
use crate::service::public_data_service::PublicDataService;
#[double]
use crate::service::resolver_service::ResolverService;
use crate::service::resolver_service::ResolvedAddress;
use crate::service::chunk_service::Chunk;
use crate::service::content_hash_service::content_hash;
use crate::service::identity_filter_service::{DataSigner, IdentityFilter, IdentityFilterService, Refusal};
use crate::service::identity_service::IdentityService;

#[derive(Serialize, Deserialize, Clone, ToSchema, Debug)]
pub struct Upload {
    #[schema(read_only)]
    pub address: Option<String>,
    /// IDs of the commands queued to send this write to the network, to follow it with `GET /commands`.
    /// Empty when nothing is sent to the network, and not set when reading.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    #[schema(read_only)]
    pub command_ids: Option<Vec<String>>,
}

impl Upload {
    pub fn new(address: Option<String>) -> Self {
        Upload { address, command_ids: None }
    }

    /// The upload of public data, with the IDs of the commands queued to write it.
    fn from_chunk(chunk: Chunk) -> Self {
        Upload { address: chunk.address, command_ids: chunk.command_ids }
    }
}

#[derive(Debug, MultipartForm, ToSchema)]
pub struct ArchiveForm {
    #[multipart(limit = "1GB")]
    #[schema(value_type = Vec<String>, format = Binary, content_media_type = "application/octet-stream")]
    pub files: Vec<TempFile>,
}

#[derive(Serialize, Deserialize, ToSchema, Debug, Clone, PartialEq)]
pub struct ArchiveResponse {
    pub items: Vec<PathDetail>,
    pub content: String,
    pub address: String,
}

impl ArchiveResponse {
    pub fn new(items: Vec<PathDetail>, content: String, address: String) -> Self {
        ArchiveResponse { items, content, address }
    }
}

#[derive(Serialize, Deserialize, ToSchema, Debug, Clone, PartialEq)]
pub struct ArchiveRaw {
    pub items: Vec<PathDetail>,
    #[schema(value_type = String, format = Binary)]
    pub content: Bytes,
    pub address: String,
}

impl ArchiveRaw {
    pub fn new(items: Vec<PathDetail>, content: Bytes, address: String) -> Self {
        ArchiveRaw { items, content, address }
    }
}

/// Archives are tar files uploaded as public data, with an archive.tar.idx index as the last entry.
#[derive(Clone)]
pub struct ArchiveService {
    public_data_service: PublicDataService,
    archive_caching_client: ArchiveCachingClient,
    file_service: FileService,
    resolver_service: ResolverService,
    identity_service: Data<IdentityService>,
    identity_filter_service: Data<IdentityFilterService>,
    ant_tp_config: AntTpConfig,
    // Per-address async mutexes to serialize updates to the same archive address
    address_locks: Arc<TokioMutex<HashMap<String, Arc<TokioMutex<()>>>>>,
}

impl ArchiveService {
    pub fn new(public_data_service: PublicDataService, archive_caching_client: ArchiveCachingClient, file_service: FileService, resolver_service: ResolverService, identity_service: Data<IdentityService>,
               identity_filter_service: Data<IdentityFilterService>, ant_tp_config: AntTpConfig) -> Self {
        ArchiveService { public_data_service, archive_caching_client, file_service, resolver_service, identity_service, identity_filter_service, ant_tp_config, address_locks: Arc::new(TokioMutex::new(HashMap::new())) }
    }

    /// Gets a file (content base64 encoded) or a directory listing (items) from an archive.
    pub async fn get_archive(&self, address: String, path: Option<String>, identity_filter: IdentityFilter, store_type: StoreType) -> Result<ArchiveResponse, ArchiveError> {
        let res = self.get_archive_binary(address, path, identity_filter, store_type).await?;
        Ok(ArchiveResponse::new(res.items, BASE64_STANDARD.encode(res.content), res.address))
    }

    /// Gets a file (raw content) or a directory listing (items) from an archive. It is refused unless
    /// the filter lets the signer of the file through, and that of the zone of a name. `store_type`
    /// is how the identities of signers are looked up.
    pub async fn get_archive_binary(&self, address: String, path: Option<String>, identity_filter: IdentityFilter, store_type: StoreType) -> Result<ArchiveRaw, ArchiveError> {
        let deadline = self.identity_filter_service.deadline();
        let (resolved_address, zone_signer) = self.resolver_service.resolve_name_with_signer(&address).await.unwrap_or((address, None));
        if let Some(zone_signer) = &zone_signer {
            self.identity_filter_service.check_zone(identity_filter, zone_signer, store_type.clone(), deadline).await?;
        }
        let data_address = XorName::from_hex(resolved_address)?;
        let archive = self.archive_caching_client.archive_get(data_address).await?;
        let path = path.unwrap_or_default();

        match archive.find_file(&path) {
            Some(data_address_offset) => {
                debug!("download file from archive at [{}]", path);
                if let Some(signature) = data_address_offset.signature_hex() {
                    let signer = DataSigner {
                        document: data_address_offset.signer_document.clone(), signature,
                        signed_address: data_address_offset.content_address.map(hex::encode),
                    };
                    self.identity_filter_service.check_data(identity_filter, &signer, store_type, deadline).await?;
                }
                // a size of 0 would be taken as the size of all the data, so an empty file is not downloaded
                let bytes = if data_address_offset.size > 0 {
                    self.file_service.download_data_bytes(data_address_offset.data_address, data_address_offset.offset, data_address_offset.size).await?
                } else {
                    BytesMut::new()
                };
                if identity_filter == IdentityFilter::Known && data_address_offset.signature.is_some()
                    && data_address_offset.content_address != Some(content_hash(&bytes)) {
                    return Err(GetError::IdentityRefused(Refusal::Unverified).into());
                }
                Ok(ArchiveRaw::new(vec![], bytes.into(), data_address.encode_hex()))
            }
            None => {
                debug!("download directory from archive at [{}]", path);
                let path_details = archive.list_dir(path);
                Ok(ArchiveRaw::new(path_details, Bytes::new(), data_address.encode_hex()))
            }
        }
    }

    pub async fn create_archive(&self, target_path: Option<String>, archive_form: MultipartForm<ArchiveForm>, store_type: StoreType) -> Result<Upload, ArchiveError> {
        info!("Creating new archive");
        let signer = self.file_signer(&store_type).await?;
        let tar_data = Self::build_tar_blocking(move |tmp_dir| {
            let tar_path = tmp_dir.join("archive.tar");
            {
                let mut builder = Builder::new(fs::File::create(&tar_path)?);
                Self::build_tar_from_form(&mut builder, target_path, archive_form)?;
                builder.finish()?;
            }
            Self::build_indexed_tar(&tar_path, tmp_dir, Some(&signer), &[])
        }).await?;

        self.upload_tar(tar_data, store_type).await
    }

    pub async fn push_archive(&self, address: String, store_type: StoreType) -> Result<Upload, ArchiveError> {
        let resolved_address = self.resolve_archive(address).await?;
        Ok(self.public_data_service.push_public_data(resolved_address, store_type).await
            .map(Upload::from_chunk)?)
    }

    pub async fn update_archive(&self, address: String, target_path: Option<String>, archive_form: MultipartForm<ArchiveForm>, store_type: StoreType) -> Result<Upload, ArchiveError> {
        // Acquire per-address lock to prevent concurrent updates to the same archive (based on input name/address)
        let addr_lock = {
            let mut locks = self.address_locks.lock().await;
            Arc::clone(locks.entry(address.clone()).or_insert_with(|| Arc::new(TokioMutex::new(()))))
        };
        let _guard = addr_lock.lock().await;

        let resolved_address = self.resolve_archive(address).await?;
        info!("Updating archive at address [{}]", resolved_address);
        let signer = self.file_signer(&store_type).await?;

        // Download existing tar, failing before anything is built or uploaded if it can't be read in full
        let existing_data = self.public_data_service.get_public_data_binary(resolved_address).await?;

        // Create a new tar from the existing entries AND the new files from the form. The existing
        // entries keep their signatures: only the new files are signed
        let tar_data = Self::build_tar_blocking(move |tmp_dir| {
            let updated_tar_path = tmp_dir.join("updated_archive.tar");
            let kept = {
                let mut builder = Builder::new(fs::File::create(&updated_tar_path)?);
                let kept = Self::copy_entries(&mut builder, &existing_data, |_| true)?;
                Self::build_tar_from_form(&mut builder, target_path, archive_form)?;
                builder.finish()?;
                kept
            };
            Self::build_indexed_tar(&updated_tar_path, tmp_dir, Some(&signer), &kept)
        }).await?;

        self.upload_tar(tar_data, store_type).await
    }

    pub async fn truncate_archive(&self, address: String, path: String, store_type: StoreType) -> Result<Upload, ArchiveError> {
        // Acquire per-address lock to prevent concurrent truncations to the same archive (based on input name/address)
        let addr_lock = {
            let mut locks = self.address_locks.lock().await;
            Arc::clone(locks.entry(address.clone()).or_insert_with(|| Arc::new(TokioMutex::new(()))))
        };
        let _guard = addr_lock.lock().await;

        let resolved_address = self.resolve_archive(address).await?;
        info!("Truncating archive at address [{}]", resolved_address);

        // Download existing tar, failing before anything is built or uploaded if it can't be read in full
        let existing_data = self.public_data_service.get_public_data_binary(resolved_address).await?;

        // Create a new tar from the existing entries, omitting files at path. They keep their
        // signatures, so nothing is signed
        let tar_data = Self::build_tar_blocking(move |tmp_dir| {
            let sanitised_delete_path = path.trim_start_matches('/').trim_end_matches('/').to_string();
            let delete_prefix = format!("{}/", sanitised_delete_path);
            let updated_tar_path = tmp_dir.join("updated_archive.tar");
            let kept = {
                let mut builder = Builder::new(fs::File::create(&updated_tar_path)?);
                let kept = Self::copy_entries(&mut builder, &existing_data, |entry_path| {
                    let deleted = entry_path == sanitised_delete_path || entry_path.starts_with(&delete_prefix);
                    if deleted {
                        info!("Skipping file [{}] from truncated archive", entry_path);
                    }
                    !deleted
                })?;
                builder.finish()?;
                kept
            };
            Self::build_indexed_tar(&updated_tar_path, tmp_dir, None, &kept)
        }).await?;

        self.upload_tar(tar_data, store_type).await
    }

    /// Builds a tar in a new temporary directory on a blocking thread, returning the tar that
    /// `build` makes. The temporary directory is always removed.
    ///
    /// Building reads and writes the whole archive more than once, which takes seconds for large
    /// ones. On an actix worker that would stall every connection on the worker, and its cached
    /// clock, so kept-alive connections would be closed just as clients reuse them (#319).
    async fn build_tar_blocking<F>(build: F) -> Result<Bytes, ArchiveError>
    where
        F: FnOnce(&Path) -> Result<PathBuf, ArchiveError> + Send + 'static,
    {
        tokio::task::spawn_blocking(move || {
            let tmp_dir = Self::create_tmp_dir()?;
            let result = build(&tmp_dir)
                .and_then(|tar_path| Ok(Bytes::from(fs::read(tar_path)?)));
            Self::purge_tmp_dir(&tmp_dir);
            result
        }).await
            .map_err(|e| UpdateError::TemporaryStorage(format!("archive build task failed: {}", e)))?
    }

    /// Copies the entries of an existing tar, except its index (which is rebuilt) and any entry
    /// whose path `keep` rejects. Returns the signatures that the index has for the files copied,
    /// in order, to keep them in the rebuilt index.
    fn copy_entries<W: Write>(builder: &mut Builder<W>, tar_data: &[u8], keep: impl Fn(&str) -> bool) -> Result<Vec<KeptSignature>, ArchiveError> {
        let existing_index = Self::read_index(tar_data)?;
        let files_by_offset: HashMap<u64, &DataAddressOffset> = existing_index.vec().iter().map(|file| (file.offset, file)).collect();
        let mut kept = vec![];
        let mut archive = tar::Archive::new(tar_data);
        for entry_result in archive.entries()? {
            let mut entry = entry_result?;
            let mut header = entry.header().clone();
            let path = entry.path()?.to_path_buf();
            let skip = {
                let path_str = path.to_str().unwrap_or_default();
                path_str == "archive.tar.idx" || !keep(path_str)
            };
            if !skip {
                if header.entry_type().is_file() {
                    kept.push(Archive::kept_signature(&files_by_offset, path.to_str().unwrap_or_default(), entry.raw_file_position(), entry.size()));
                }
                builder.append_data(&mut header, path, &mut entry)?;
            }
        }
        Ok(kept)
    }

    /// The index of an existing tar, which is its last `archive.tar.idx` entry. Empty if it has none.
    fn read_index(tar_data: &[u8]) -> Result<Archive, ArchiveError> {
        let mut index = Bytes::new();
        for entry_result in tar::Archive::new(tar_data).entries()? {
            let mut entry = entry_result?;
            if entry.path()?.to_str() == Some("archive.tar.idx") {
                let mut content = Vec::new();
                entry.read_to_end(&mut content)?;
                index = Bytes::from(content);
            }
        }
        Ok(Archive::build_from_tar(&XorName::default(), index))
    }

    fn build_tar_from_form<W: Write>(builder: &mut Builder<W>, target_path: Option<String>, archive_form: MultipartForm<ArchiveForm>) -> Result<(), ArchiveError> {
        for temp_file in archive_form.files.iter() {
            if let Some(raw_file_name) = &temp_file.file_name {
                let mut file_path = PathBuf::new();
                if let Some(target_path_str) = &target_path {
                    for part in target_path_str.split('/') {
                        let sanitised_part = sanitize(part);
                        if !sanitised_part.is_empty() && sanitised_part != ".." && sanitised_part != "." {
                            file_path.push(sanitised_part);
                        }
                    }
                }

                let file_name = sanitize(raw_file_name);
                file_path.push(file_name);
                builder.append_path_with_name(temp_file.file.path(), file_path)?;
            } else {
                return Err(UpdateError::TemporaryStorage("Failed to get filename from multipart field".to_string()).into());
            }
        }
        Ok(())
    }

    /// The app key, with the address of its identity document, if it has one (#349). Refused if
    /// the document is not current, or if that can't be checked, rather than signing without it.
    async fn file_signer(&self, store_type: &StoreType) -> Result<FileSigner, ArchiveError> {
        let secret_key = self.ant_tp_config.get_app_private_key()
            .map_err(|_| ArchiveError::UpdateError(UpdateError::AppKeyMissing("App private key missing or invalid".to_string())))?;
        match self.identity_service.get_app_signer(store_type.clone()).await {
            Ok((secret_key, identity)) => Ok(FileSigner { secret_key, document: Some(identity.document) }),
            Err(IdentityError::NoAppIdentity(_)) => Ok(FileSigner { secret_key, document: None }),
            Err(e) => Err(e.into()),
        }
    }

    /// Copies the tar entries to a new tar, then appends an archive.tar.idx as the last entry. The
    /// first files have the signatures in `kept`, and the rest are signed by `signer`.
    fn build_indexed_tar(tar_path: &Path, tmp_dir: &Path, signer: Option<&FileSigner>, kept: &[KeptSignature]) -> Result<PathBuf, ArchiveError> {
        let index_str = {
            let mut tar_file = fs::File::open(tar_path)?;
            Archive::index(&mut tar_file, signer, kept)?
        };

        let final_tar_path = tmp_dir.join("final_archive.tar");
        let final_tar_file = fs::File::create(&final_tar_path)?;
        let mut builder = Builder::new(final_tar_file);

        // Copy all entries from the source tar to the new tar
        let mut src_tar_file = fs::File::open(tar_path)?;
        let mut archive = tar::Archive::new(&mut src_tar_file);
        for entry_result in archive.entries()? {
            let mut entry = entry_result?;
            let header = entry.header().clone();
            let path = entry.path()?.to_path_buf();
            builder.append_data(&mut header.clone(), path, &mut entry)?;
        }

        // Add index
        let mut header = tar::Header::new_gnu();
        header.set_size(index_str.len() as u64);
        header.set_path("archive.tar.idx").unwrap();
        header.set_mode(0o644);
        header.set_mtime(SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0));
        header.set_cksum();
        builder.append(&header, index_str.as_bytes())?;
        builder.finish()?;

        Ok(final_tar_path)
    }

    async fn upload_tar(&self, tar_data: Bytes, store_type: StoreType) -> Result<Upload, ArchiveError> {
        let chunk = self.public_data_service.create_public_data(tar_data, store_type).await?;
        Ok(Upload::from_chunk(chunk))
    }

    fn create_tmp_dir() -> Result<PathBuf, io::Error> {
        let random_name = Uuid::new_v4();
        let tmp_dir = env::temp_dir().as_path().join(random_name.to_string());
        create_dir(&tmp_dir)?;
        info!("Created temporary directory for archive: {:?}", &tmp_dir);
        Ok(tmp_dir)
    }

    fn purge_tmp_dir(tmp_dir: &PathBuf) {
        fs::remove_dir_all(tmp_dir.clone()).unwrap_or_else(|e| warn!("failed to delete temporary directory at [{:?}]: {}", tmp_dir, e));
    }

    /// Resolves the address and checks that it is an archive.
    async fn resolve_archive(&self, address: String) -> Result<String, ArchiveError> {
        let resolved_address = self.resolver_service.resolve_name(&address).await.unwrap_or(address);
        self.archive_caching_client.archive_get(XorName::from_hex(&resolved_address)?).await?;
        Ok(resolved_address)
    }

    pub async fn get_archive_info(&self, resolved_address: &ResolvedAddress, request: &HttpRequest) -> ArchiveInfo {
        let archive = resolved_address.archive.as_ref().expect("Archive not found");
        // load app_config from archive and resolve route
        let app_config = self.get_app_config(archive, &resolved_address.xor_name).await;
        // resolve route
        let (resolved_route_path, has_route_map) = app_config.resolve_route(&resolved_address.file_path);

        debug!("Get data for archive_addr [{}], archive_file_name [{}]", hex::encode(resolved_address.xor_name), resolved_route_path);

        // resolve file name to chunk address
        let archive_helper = ArchiveHelper::new(Arc::clone(archive));
        archive_helper.resolve_archive_info(&resolved_address, &request, &resolved_route_path, has_route_map).await
    }

    pub async fn get_app_config(&self, archive: &Archive, archive_address_xorname: &XorName) -> AppConfig {
        let path_str = "app-conf.json";
        let mut path_parts = Vec::<String>::new();
        path_parts.push("ignore".to_string());
        path_parts.push(path_str.to_string());
        match archive.find_file(&path_str.to_string()) {
            Some(data_address_offset) => {
                info!("Downloading app-config [{}] with addr [{}] from archive [{}]", path_str, hex::encode(data_address_offset.data_address), hex::encode(archive_address_xorname));
                match self.file_service.download_data_bytes(data_address_offset.data_address, data_address_offset.offset, data_address_offset.size).await {
                    Ok(buf) => {
                        let json = String::from_utf8(buf.to_vec()).unwrap_or(String::new());
                        debug!("json [{}]", json);
                        serde_json::from_str(&json.as_str().trim()).unwrap_or(AppConfig::default())
                    }
                    Err(_) => AppConfig::default()
                }
            },
            None => AppConfig::default()
        }
    }
}

#[cfg(test)]
mod index_tests {
    use super::*;
    use saorsa_pqc::ml_dsa_65;
    use crate::model::tar_index_scanner::{ScanResult, TarIndexScanner};

    #[test]
    fn test_build_indexed_tar() {
        let tmp_dir = ArchiveService::create_tmp_dir().unwrap();
        let tar_path = tmp_dir.join("test.tar");
        {
            let mut builder = Builder::new(fs::File::create(&tar_path).unwrap());
            let mut header = tar::Header::new_gnu();
            let data = b"content";
            header.set_size(data.len() as u64);
            header.set_path("test.txt").unwrap();
            header.set_cksum();
            builder.append(&header, &data[..]).unwrap();
            builder.finish().unwrap();
        }
        let (_, secret_key) = ml_dsa_65().generate_keypair().unwrap();

        let final_tar_path = ArchiveService::build_indexed_tar(&tar_path, &tmp_dir, Some(&FileSigner { secret_key, document: None }), &[]).unwrap();

        // index header has sensible permissions and time, so it extracts normally
        let mut archive = tar::Archive::new(fs::File::open(&final_tar_path).unwrap());
        let entries = archive.entries().unwrap().map(|e| e.unwrap())
            .map(|e| (e.path().unwrap().to_str().unwrap().to_string(), e.header().clone()))
            .collect::<Vec<_>>();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].0, "test.txt");
        let (name, index_header) = &entries[1];
        assert_eq!(name, "archive.tar.idx");
        assert_eq!(index_header.mode().unwrap(), 0o644);
        assert!(index_header.mtime().unwrap() > 0);

        // index is found by scanning back from the end of the tar
        let tar_bytes = fs::read(&final_tar_path).unwrap();
        let mut scanner = TarIndexScanner::new(tar_bytes.len() as u64).unwrap();
        scanner.push_front(&tar_bytes);
        match scanner.scan() {
            ScanResult::Found(range) => {
                let index = String::from_utf8(scanner.slice(range).to_vec()).unwrap();
                assert!(index.starts_with("test.txt 512 7 "));
            },
            other => panic!("index not found: {:?}", other),
        }
        ArchiveService::purge_tmp_dir(&tmp_dir);
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use clap::Parser;
    use crate::client::{MockArchiveCachingClient, MockChunkCachingClient, MockPointerCachingClient};
    use crate::service::crypto_service::CryptoService;
    use crate::service::pointer_service::PointerService;
    use crate::error::GetError;
    use crate::error::public_data_error::PublicDataError;
    use crate::service::chunk_service::Chunk;
    use crate::service::file_service::MockFileService;
    use crate::service::public_data_service::MockPublicDataService;
    use crate::service::resolver_service::MockResolverService;

    const APP_PRIVATE_SEED: &str = "55dcbc4624699d219b8ec293339a3b81e68815397f5a502026784d8122d09fce";

    fn config() -> AntTpConfig {
        AntTpConfig::parse_from(&["anttp", "--app-private-seed", APP_PRIVATE_SEED])
    }

    fn resolver() -> MockResolverService {
        let mut resolver_service = MockResolverService::default();
        resolver_service.expect_resolve_name().returning(|address| Some(address.clone()));
        resolver_service.expect_resolve_name_with_signer().returning(|address| Some((address.clone(), None)));
        resolver_service
    }

    // an archive client holding an archive with the given index
    fn archive_client(index: &'static str) -> MockArchiveCachingClient {
        let mut archive_caching_client = MockArchiveCachingClient::default();
        archive_caching_client.expect_archive_get()
            .returning(move |address| Ok(Arc::new(Archive::build_from_tar(&address, Bytes::from(index)))));
        archive_caching_client
    }

    /// Finds no identity document for the app key.
    fn identity_service() -> Data<IdentityService> {
        let mut pointer_client = MockPointerCachingClient::default();
        pointer_client.expect_pointer_get_fresh().returning(|_| Err(GetError::RecordNotFound("none".to_string()).into()));
        pointer_client.expect_pointer_get_cached().returning(|_| Ok(None));
        let pointer_service = PointerService::new(pointer_client, config(), MockResolverService::default());
        Data::new(IdentityService::new(MockChunkCachingClient::default(), Data::new(pointer_service), CryptoService::new(config()), config()))
    }

    fn service(public_data_service: MockPublicDataService, archive_caching_client: MockArchiveCachingClient, file_service: MockFileService) -> ArchiveService {
        ArchiveService::new(public_data_service, archive_caching_client, file_service, resolver(), identity_service(), Data::new(IdentityFilterService::without_contacts(identity_service())), config())
    }

    fn tar_of(files: &[(&str, &[u8])]) -> Bytes {
        let mut tar = Vec::new();
        {
            let mut builder = Builder::new(&mut tar);
            for (path, data) in files {
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len() as u64);
                header.set_path(path).unwrap();
                header.set_cksum();
                builder.append(&header, *data).unwrap();
            }
            builder.finish().unwrap();
        }
        Bytes::from(tar)
    }

    fn tar_paths(tar: &[u8]) -> Vec<String> {
        tar::Archive::new(tar).entries().unwrap()
            .map(|e| e.unwrap().path().unwrap().to_str().unwrap().to_string())
            .collect()
    }

    #[tokio::test]
    async fn test_truncate_archive() {
        let mut public_data_service = MockPublicDataService::default();
        let tar = tar_of(&[("keep.txt", b"content1"), ("delete.txt", b"content2")]);
        public_data_service.expect_get_public_data_binary().returning(move |_| Ok(tar.clone()));
        let uploaded = Arc::new(std::sync::Mutex::new(Bytes::new()));
        let uploaded_by_mock = uploaded.clone();
        public_data_service.expect_create_public_data().times(1).returning(move |bytes, _| {
            *uploaded_by_mock.lock().unwrap() = bytes;
            Ok(Chunk::new(None, Some(XorName::from([1; 32]).encode_hex())))
        });
        let service = service(public_data_service, archive_client(""), MockFileService::default());

        let result = service.truncate_archive(XorName::default().encode_hex(), "delete.txt".to_string(), StoreType::Disk).await.unwrap();

        assert_eq!(result.address, Some(XorName::from([1; 32]).encode_hex()));
        assert_eq!(tar_paths(&uploaded.lock().unwrap()), vec!["keep.txt", "archive.tar.idx"]);
    }

    #[test]
    fn test_copied_files_keep_their_signatures() {
        let xorname = |data: &[u8]| hex::encode(xor_name::XorName::from_content(data).0);
        let (document, other) = ("d0".repeat(32), "ab".repeat(32));
        // signed with a document, signed before there were any, not signed, of other content, and not in the index
        let files: [(&str, &[u8]); 6] = [("a.txt", b"a"), ("gone.txt", b"gone"), ("b.txt", b"bb"), ("c.txt", b"ccc"), ("d.txt", b"dddd"), ("e.txt", b"eeeee")];
        let index = format!("a.txt 512 1 {} aa {}\ngone.txt 1536 4 {} 99\nb.txt 2560 2 {} bb\nc.txt 3584 3\nd.txt 4608 4 {} dd {}\n",
            xorname(b"a"), document, xorname(b"gone"), xorname(b"bb"), other, document);
        let existing = tar_of(&[&files[..], &[("archive.tar.idx", index.as_bytes())]].concat());

        let mut tar = Vec::new();
        let kept = {
            let mut builder = Builder::new(&mut tar);
            let kept = ArchiveService::copy_entries(&mut builder, &existing, |path| path != "gone.txt").unwrap();
            let mut header = tar::Header::new_gnu();
            header.set_size(3);
            builder.append_data(&mut header, "new.txt", &b"new"[..]).unwrap();
            builder.finish().unwrap();
            kept
        };
        let (_, secret_key) = saorsa_pqc::ml_dsa_65().generate_keypair().unwrap();
        let signer = FileSigner { secret_key, document: Some(other.clone()) };
        let index = Archive::index(&mut std::io::Cursor::new(tar), Some(&signer), &kept).unwrap();

        let lines: Vec<&str> = index.lines().collect();
        assert_eq!(lines[..5], [
            format!("a.txt 512 1 {} aa {}", xorname(b"a"), document),
            format!("b.txt 1536 2 {} bb", xorname(b"bb")),
            format!("c.txt 2560 3 {}", xorname(b"ccc")),
            format!("d.txt 3584 4 {} dd {}", other, document),
            format!("e.txt 4608 5 {}", xorname(b"eeeee")),
        ]);
        let new: Vec<&str> = lines[5].split(' ').collect();
        assert_eq!((new[0], new[3], new[4].len(), new[5]), ("new.txt", xorname(b"new").as_str(), 6618, other.as_str()));
        assert_eq!(lines.len(), 6);
    }

    #[test]
    fn test_refused_signer_keeps_its_status() {
        use actix_web::ResponseError;
        assert_eq!(ArchiveError::from(IdentityError::KeyMismatch("rotated".to_string())).status_code().as_u16(), 403);
        assert_eq!(ArchiveError::from(IdentityError::Unresolved("offline".to_string())).status_code().as_u16(), 503);
    }

    #[tokio::test]
    async fn test_get_archive_directory_listing() {
        let service = service(MockPublicDataService::default(), archive_client("file1.txt 512 11\n"), MockFileService::default());

        let result = service.get_archive(XorName::default().encode_hex(), None, IdentityFilter::default(), StoreType::Disk).await.unwrap();

        assert_eq!(result.items.len(), 1);
        assert_eq!(result.items[0].display, "file1.txt");
        assert!(result.content.is_empty());
    }

    #[tokio::test]
    async fn test_get_archive_file() {
        let mut file_service = MockFileService::default();
        file_service.expect_download_data_bytes()
            .withf(|_, offset, size| *offset == 512 && *size == 8)
            .returning(|_, _, _| Ok(bytes::BytesMut::from(b"content1".as_slice())));
        let service = service(MockPublicDataService::default(), archive_client("file1.txt 512 8\n"), file_service);

        let result = service.get_archive(XorName::default().encode_hex(), Some("file1.txt".to_string()), IdentityFilter::default(), StoreType::Disk).await.unwrap();

        assert!(result.items.is_empty());
        assert_eq!(BASE64_STANDARD.decode(result.content).unwrap(), b"content1");
    }

    #[tokio::test]
    async fn test_push_archive_success() {
        let mut public_data_service = MockPublicDataService::default();
        let expected_hex: String = XorName::from([2; 32]).encode_hex();
        let returned_hex = expected_hex.clone();
        public_data_service.expect_push_public_data()
            .returning(move |_, _| Ok(Chunk::new(None, Some(returned_hex.clone()))));
        let service = service(public_data_service, archive_client(""), MockFileService::default());

        let upload = service.push_archive(XorName::default().encode_hex(), StoreType::Network).await.unwrap();

        assert_eq!(upload.address, Some(expected_hex));
    }

    #[tokio::test]
    async fn test_build_indexed_tar_with_app_private_key() {
        let service = service(MockPublicDataService::default(), MockArchiveCachingClient::default(), MockFileService::default());
        let tmp_dir = ArchiveService::create_tmp_dir().unwrap();
        let tar_path = tmp_dir.join("test.tar");
        fs::write(&tar_path, tar_of(&[("test.txt", b"content")])).unwrap();

        let signer = service.file_signer(&StoreType::Network).await.unwrap();
        assert_eq!(signer.document, None);
        let final_tar_path = ArchiveService::build_indexed_tar(&tar_path, &tmp_dir, Some(&signer), &[]).unwrap();

        assert_eq!(tar_paths(&fs::read(final_tar_path).unwrap()), vec!["test.txt", "archive.tar.idx"]);
        ArchiveService::purge_tmp_dir(&tmp_dir);
    }

    // an archive service whose uploads take a while, recording each read, and each upload as it finishes.
    // mockall runs one call of a method at a time, so overlapping uploads can't be seen directly: a
    // truncate that isn't waiting for another reads while the other's upload is still in progress.
    fn slow_upload_service() -> (Arc<ArchiveService>, Arc<std::sync::Mutex<Vec<&'static str>>>) {
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut public_data_service = MockPublicDataService::default();
        let tar = tar_of(&[("keep.txt", b"content1")]);
        let read_events = events.clone();
        public_data_service.expect_get_public_data_binary().returning(move |_| {
            read_events.lock().unwrap().push("read");
            Ok(tar.clone())
        });
        let upload_events = events.clone();
        public_data_service.expect_create_public_data().returning(move |_, _| {
            // block_in_place, so the other truncate isn't left queued behind this one on the same worker
            tokio::task::block_in_place(|| std::thread::sleep(Duration::from_millis(200)));
            upload_events.lock().unwrap().push("uploaded");
            Ok(Chunk::new(None, Some(XorName::from([1; 32]).encode_hex())))
        });
        let service = Arc::new(service(public_data_service, archive_client(""), MockFileService::default()));
        (service, events)
    }

    async fn truncate_both(service: &Arc<ArchiveService>, address_a: String, address_b: String) {
        let (service_a, service_b) = (service.clone(), service.clone());
        let a = tokio::spawn(async move { service_a.truncate_archive(address_a, "delete.txt".to_string(), StoreType::Disk).await.unwrap() });
        let b = tokio::spawn(async move { service_b.truncate_archive(address_b, "delete.txt".to_string(), StoreType::Disk).await.unwrap() });
        a.await.unwrap();
        b.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_concurrent_truncate_same_address_serialized() {
        let (service, events) = slow_upload_service();
        let address: String = XorName::from([9; 32]).encode_hex();

        truncate_both(&service, address.clone(), address).await;

        assert_eq!(*events.lock().unwrap(), vec!["read", "uploaded", "read", "uploaded"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_concurrent_truncate_different_addresses_parallel() {
        let (service, events) = slow_upload_service();

        truncate_both(&service, XorName::from([9; 32]).encode_hex(), XorName::from([8; 32]).encode_hex()).await;

        assert_eq!(*events.lock().unwrap(), vec!["read", "read", "uploaded", "uploaded"]);
    }

    // an archive that exists, but whose data can't be read in full
    fn service_with_failed_read() -> ArchiveService {
        let mut public_data_service = MockPublicDataService::default();
        public_data_service.expect_get_public_data_binary()
            .returning(|_| Err(PublicDataError::GetError(GetError::RecordNotFound("chunk missing".to_string()))));
        public_data_service.expect_create_public_data().never();
        public_data_service.expect_push_public_data().never();
        service(public_data_service, archive_client(""), MockFileService::default())
    }

    #[tokio::test]
    async fn test_truncate_archive_uploads_nothing_when_the_read_fails() {
        let result = service_with_failed_read()
            .truncate_archive(XorName::default().encode_hex(), "delete.txt".to_string(), StoreType::Network).await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_update_archive_uploads_nothing_when_the_read_fails() {
        let archive_form = MultipartForm(ArchiveForm { files: Vec::new() });

        let result = service_with_failed_read()
            .update_archive(XorName::default().encode_hex(), None, archive_form, StoreType::Network).await;

        assert!(result.is_err());
    }
}
