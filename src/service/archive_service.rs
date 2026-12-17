use std::{env, fs, io};
use std::fs::create_dir;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use saorsa_pqc::api::sig::MlDsaSecretKey;
use actix_multipart::form::MultipartForm;
use actix_multipart::form::tempfile::TempFile;
use actix_web::HttpRequest;
use actix_web::web::Bytes;
use ant_core::data::XorName;
use log::{debug, info, warn};
use sanitize_filename::sanitize;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;
use tar::Builder;
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use hex::{FromHex, ToHex};
use mockall_double::double;
use tokio::sync::Mutex as TokioMutex;
#[double]
use crate::client::ArchiveCachingClient;
use crate::config::anttp_config::AntTpConfig;
use crate::config::app_config::AppConfig;
use crate::controller::StoreType;
use crate::error::archive_error::ArchiveError;
use crate::error::UpdateError;
use crate::model::archive::Archive;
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

#[derive(Serialize, Deserialize, Clone, ToSchema, Debug)]
pub struct Upload {
    #[schema(read_only)]
    pub address: Option<String>,
    /// IDs of the commands queued to send this write to the network, to follow it with `GET /command`.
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
    ant_tp_config: AntTpConfig,
    // Per-address async mutexes to serialize updates to the same archive address
    address_locks: Arc<TokioMutex<HashMap<String, Arc<TokioMutex<()>>>>>,
}

impl ArchiveService {
    pub fn new(public_data_service: PublicDataService, archive_caching_client: ArchiveCachingClient, file_service: FileService, resolver_service: ResolverService, ant_tp_config: AntTpConfig) -> Self {
        ArchiveService { public_data_service, archive_caching_client, file_service, resolver_service, ant_tp_config, address_locks: Arc::new(TokioMutex::new(HashMap::new())) }
    }

    /// Gets a file (content base64 encoded) or a directory listing (items) from an archive.
    pub async fn get_archive(&self, address: String, path: Option<String>) -> Result<ArchiveResponse, ArchiveError> {
        let res = self.get_archive_binary(address, path).await?;
        Ok(ArchiveResponse::new(res.items, BASE64_STANDARD.encode(res.content), res.address))
    }

    /// Gets a file (raw content) or a directory listing (items) from an archive.
    pub async fn get_archive_binary(&self, address: String, path: Option<String>) -> Result<ArchiveRaw, ArchiveError> {
        let resolved_address = self.resolver_service.resolve_name(&address).await.unwrap_or(address);
        let data_address = XorName::from_hex(resolved_address)?;
        let archive = self.archive_caching_client.archive_get(data_address).await?;
        let path = path.unwrap_or_default();

        match archive.find_file(&path) {
            Some(data_address_offset) => {
                debug!("download file from archive at [{}]", path);
                let bytes = self.file_service.download_data_bytes(data_address_offset.data_address, data_address_offset.offset, data_address_offset.size).await?;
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
        let tmp_dir = Self::create_tmp_dir()?;
        let tar_path = tmp_dir.join("archive.tar");

        // Create new tar file
        {
            let tar_file = fs::File::create(&tar_path)?;
            let mut builder = Builder::new(tar_file);
            self.build_tar_from_form(&mut builder, target_path, archive_form)?;
            builder.finish()?;
        }

        // Generate index and create final tar
        let final_tar_path = self.rebuild_with_index(&tar_path, &tmp_dir)?;

        // Upload as public data
        let result = self.upload_tar(&final_tar_path, store_type).await;
        Self::purge_tmp_dir(&tmp_dir);
        result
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
        let tmp_dir = Self::create_tmp_dir()?;
        let tar_path = tmp_dir.join("archive.tar");

        // Download existing tar
        let existing_data = self.public_data_service.get_public_data_binary(resolved_address).await?;
        let mut tar_file = fs::File::create(&tar_path)?;
        tar_file.write_all(&existing_data)?;

        // Create a new tar by adding files from existing tar AND new files from form
        let updated_tar_path = tmp_dir.join("updated_archive.tar");
        {
            let updated_tar_file = fs::File::create(&updated_tar_path)?;
            let mut builder = Builder::new(updated_tar_file);

            // Add existing entries
            let mut existing_tar_file = fs::File::open(&tar_path)?;
            let mut archive = tar::Archive::new(&mut existing_tar_file);
            for entry_result in archive.entries()? {
                let mut entry = entry_result?;
                let header = entry.header().clone();
                let path = entry.path()?.to_path_buf();
                // Skip existing index if it exists, it will be recreated
                if path.to_str() == Some("archive.tar.idx") {
                    continue;
                }
                builder.append_data(&mut header.clone(), path, &mut entry)?;
            }

            // Add new files from form
            self.build_tar_from_form(&mut builder, target_path, archive_form)?;
            builder.finish()?;
        }

        // Generate index and create final tar
        let final_tar_path = self.rebuild_with_index(&updated_tar_path, &tmp_dir)?;

        // Upload as public data
        let result = self.upload_tar(&final_tar_path, store_type).await;
        Self::purge_tmp_dir(&tmp_dir);
        result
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
        let tmp_dir = Self::create_tmp_dir()?;
        let tar_path = tmp_dir.join("archive.tar");

        // Download existing tar
        let existing_data = self.public_data_service.get_public_data_binary(resolved_address).await?;
        let mut tar_file = fs::File::create(&tar_path)?;
        tar_file.write_all(&existing_data)?;

        // Create a new tar by adding files from existing tar, omitting files at path
        let updated_tar_path = tmp_dir.join("updated_archive.tar");
        {
            let updated_tar_file = fs::File::create(&updated_tar_path)?;
            let mut builder = Builder::new(updated_tar_file);

            let sanitised_delete_path = path.trim_start_matches('/').trim_end_matches('/').to_string();
            let delete_prefix = format!("{}/", sanitised_delete_path);

            // Add existing entries
            let mut existing_tar_file = fs::File::open(&tar_path)?;
            let mut archive = tar::Archive::new(&mut existing_tar_file);
            for entry_result in archive.entries()? {
                let mut entry = entry_result?;
                let header = entry.header().clone();
                let entry_path = entry.path()?.to_path_buf();
                let entry_path_str = entry_path.to_str().unwrap_or_default();

                // Skip existing index
                if entry_path_str == "archive.tar.idx" {
                    continue;
                }

                // Skip files at delete path
                if entry_path_str == sanitised_delete_path || entry_path_str.starts_with(&delete_prefix) {
                    info!("Skipping file [{}] from truncated archive", entry_path_str);
                    continue;
                }

                builder.append_data(&mut header.clone(), entry_path, &mut entry)?;
            }
            builder.finish()?;
        }

        // Generate index and create final tar
        let final_tar_path = self.rebuild_with_index(&updated_tar_path, &tmp_dir)?;

        // Upload as public data
        let result = self.upload_tar(&final_tar_path, store_type).await;
        Self::purge_tmp_dir(&tmp_dir);
        result
    }

    fn build_tar_from_form<W: Write>(&self, builder: &mut Builder<W>, target_path: Option<String>, archive_form: MultipartForm<ArchiveForm>) -> Result<(), ArchiveError> {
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

    fn rebuild_with_index(&self, tar_path: &PathBuf, tmp_dir: &PathBuf) -> Result<PathBuf, ArchiveError> {
        let app_private_key = self.ant_tp_config.get_app_private_key()
            .map_err(|_| ArchiveError::UpdateError(UpdateError::AppKeyMissing("App private key missing or invalid".to_string())))?;
        Self::build_indexed_tar(tar_path, tmp_dir, &app_private_key)
    }

    /// Copies the tar entries to a new tar, then appends a signed archive.tar.idx as the last entry.
    fn build_indexed_tar(tar_path: &Path, tmp_dir: &Path, app_private_key: &MlDsaSecretKey) -> Result<PathBuf, ArchiveError> {
        let index_str = {
            let mut tar_file = fs::File::open(tar_path)?;
            Archive::index(&mut tar_file, app_private_key)?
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

    async fn upload_tar(&self, tar_path: &PathBuf, store_type: StoreType) -> Result<Upload, ArchiveError> {
        let tar_data = fs::read(tar_path)?;
        let chunk = self.public_data_service.create_public_data(Bytes::from(tar_data), store_type).await?;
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
        let archive = resolved_address.archive.clone().expect("Archive not found");
        // load app_config from archive and resolve route
        let app_config = self.get_app_config(&archive, &resolved_address.xor_name).await;
        // resolve route
        let (resolved_route_path, has_route_map) = app_config.resolve_route(&resolved_address.file_path);

        debug!("Get data for archive_addr [{}], archive_file_name [{}]", hex::encode(resolved_address.xor_name), resolved_route_path);

        // resolve file name to chunk address
        let archive_helper = ArchiveHelper::new(archive.clone());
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
        let (_, app_private_key) = ml_dsa_65().generate_keypair().unwrap();

        let final_tar_path = ArchiveService::build_indexed_tar(&tar_path, &tmp_dir, &app_private_key).unwrap();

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

/*#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::resolver_service::MockResolverService;
    use crate::service::file_service::MockFileService;
    use crate::client::{MockPublicDataCachingClient, MockChunkCachingClient, MockArchiveCachingClient};
    use clap::Parser;


    fn create_mock_service() -> ArchiveService {
        let mock_client = MockPublicDataCachingClient::default();
        let mut mock_chunk_client = MockChunkCachingClient::default();
        mock_chunk_client.expect_clone()
            .returning(|| {
                let mut m = MockChunkCachingClient::default();
                m.expect_clone().returning(MockChunkCachingClient::default);
                m
            });
        let mock_archive_client = MockArchiveCachingClient::default();
        let mut mock_resolver = MockResolverService::default();
        let config = AntTpConfig::parse_from(&["anttp", "--app-private-seed", "55dcbc4624699d219b8ec293339a3b81e68815397f5a502026784d8122d09fce"]);

        mock_resolver.expect_resolve_name()
            .returning(|address| Some(address.clone()));
        mock_resolver.expect_clone()
            .returning(|| {
                let mut m = MockResolverService::default();
                m.expect_resolve_name()
                    .returning(|address| Some(address.clone()));
                m
            });

        let public_data_service = PublicDataService::new(mock_client, mock_resolver.clone());
        let mut file_service = MockFileService::default();
        file_service.expect_clone().returning(MockFileService::default);

        ArchiveService::new(public_data_service, mock_archive_client, file_service, mock_resolver, config)
    }

    #[test]
    fn test_truncate_archive() {
        let mut mock_client = MockPublicDataCachingClient::default();

        // Prepare initial tar data
        let mut initial_tar = Vec::new();
        {
            let mut builder = Builder::new(&mut initial_tar);
            let data = b"content1";
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_path("keep.txt").unwrap();
            header.set_cksum();
            builder.append(&header, &data[..]).unwrap();

            let data2 = b"content2";
            let mut header2 = tar::Header::new_gnu();
            header2.set_size(data2.len() as u64);
            header2.set_path("delete.txt").unwrap();
            header2.set_cksum();
            builder.append(&header2, &data2[..]).unwrap();

            builder.finish().unwrap();
        }

        let initial_tar_bytes = Bytes::from(initial_tar);
        let get_tar_bytes = initial_tar_bytes.clone();
        mock_client.expect_data_get_public()
            .returning(move |_| Ok(get_tar_bytes.clone()));

        let xor_name = XorName::default();

        mock_client.expect_data_put_public()
            .returning(|_, _| Ok(XorName::default()));

        let mut mock_resolver = MockResolverService::default();
        mock_resolver.expect_resolve_name()
            .returning(|address| Some(address.clone()));
        mock_resolver.expect_clone()
            .returning(|| {
                let mut m = MockResolverService::default();
                m.expect_resolve_name()
                    .returning(|address| Some(address.clone()));
                m
            });

        let public_data_service = PublicDataService::new(mock_client, mock_resolver.clone());
        let mock_archive_client = MockArchiveCachingClient::default();
        let mut file_service = MockFileService::default();
        file_service.expect_clone().returning(MockFileService::default);
        let config = AntTpConfig::parse_from(&["anttp", "--app-private-seed", "55dcbc4624699d219b8ec293339a3b81e68815397f5a502026784d8122d09fce"]);

        let service = ArchiveService::new(public_data_service, mock_archive_client, file_service, mock_resolver, config);

        let wallet = Wallet::new_with_random_wallet(EvmNetwork::ArbitrumOne);
        let result = tokio::runtime::Runtime::new().unwrap().block_on(
            service.truncate_archive(xor_name.encode_hex(), "delete.txt".to_string(), wallet, StoreType::Memory)
        ).unwrap();

        assert!(result.address.is_some());
    }

    #[test]
    fn test_get_archive_directory_listing() {
        let mock_client = MockPublicDataCachingClient::default();
        let mut mock_archive_client = MockArchiveCachingClient::default();

        // Prepare index data
        let index_data = "file1.txt 512 11\n";

        mock_archive_client.expect_archive_get()
            .returning(move |_| Ok(Bytes::from(index_data)));

        let mut mock_resolver = MockResolverService::default();
        mock_resolver.expect_resolve_name()
            .returning(|address| Some(address.clone()));
        mock_resolver.expect_clone()
            .returning(|| {
                let mut m = MockResolverService::default();
                m.expect_resolve_name()
                    .returning(|address| Some(address.clone()));
                m
            });

        let public_data_service = PublicDataService::new(mock_client, mock_resolver.clone());
        let mut file_service = MockFileService::default();
        file_service.expect_clone().returning(MockFileService::default);
        let config = AntTpConfig::parse_from(&["anttp"]);

        let service = ArchiveService::new(public_data_service, mock_archive_client, file_service, mock_resolver, config);

        let xor_name = XorName::default();

        let result = tokio::runtime::Runtime::new().unwrap().block_on(
            service.get_archive(xor_name.encode_hex(), None)
        ).unwrap();

        assert_eq!(result.items.len(), 1);
        assert_eq!(result.items[0].display, "file1.txt");
        assert!(result.content.is_empty());
    }

    #[tokio::test]
    async fn test_push_archive_success() {
        let mut mock_client = MockPublicDataCachingClient::default();
        let xor_name = XorName::default();
        let expected_hex = xor_name.encode_hex();
        let bytes = Bytes::from("test tar data");

        let get_bytes = bytes.clone();
        mock_client
            .expect_data_get_public()
            .returning(move |_| Ok(get_bytes.clone()));

        mock_client
            .expect_data_put_public()
            .returning(move |_, _| Ok(xor_name));

        let mut mock_resolver = MockResolverService::default();
        mock_resolver.expect_resolve_name()
            .returning(|address| Some(address.clone()));
        mock_resolver.expect_clone()
            .returning(|| {
                let mut m = MockResolverService::default();
                m.expect_resolve_name()
                    .returning(|address| Some(address.clone()));
                m
            });

        let public_data_service = PublicDataService::new(mock_client, mock_resolver.clone());
        let mut file_service = MockFileService::default();
        file_service.expect_clone().returning(MockFileService::default);
        let mock_archive_client = MockArchiveCachingClient::default();
        let config = AntTpConfig::parse_from(&["anttp"]);
        let service = ArchiveService::new(public_data_service, mock_archive_client, file_service, mock_resolver, config);
        
        let wallet = Wallet::new_with_random_wallet(EvmNetwork::ArbitrumOne);

        let result = service.push_archive(xor_name.encode_hex(), wallet, StoreType::Network).await;
        assert!(result.is_ok());
        let upload = result.unwrap();
        assert_eq!(upload.address, Some(expected_hex));
    }

    #[test]
    fn test_get_archive_file() {
        let mock_client = MockPublicDataCachingClient::default();
        let mut mock_archive_client = MockArchiveCachingClient::default();

        // Prepare index data
        let index_data = "file1.txt 512 8\n";

        mock_archive_client.expect_archive_get()
            .returning(move |_| Ok(Bytes::from(index_data)));

        let mut mock_resolver = MockResolverService::default();
        mock_resolver.expect_resolve_name()
            .returning(|address| Some(address.clone()));
        mock_resolver.expect_clone()
            .returning(|| {
                let mut m = MockResolverService::default();
                m.expect_resolve_name()
                    .returning(|address| Some(address.clone()));
                m
            });

        let public_data_service = PublicDataService::new(mock_client, mock_resolver.clone());
        let mut file_service = MockFileService::default();
        file_service.expect_clone().returning(MockFileService::default);
        
        file_service.expect_download_data_bytes()
            .returning(|_, _, _| Ok(bytes::BytesMut::from(b"content1".as_slice())));

        let config = AntTpConfig::parse_from(&["anttp"]);
        let service = ArchiveService::new(public_data_service, mock_archive_client, file_service, mock_resolver, config);

        let xor_name = XorName::default();
        let address = xor_name.encode_hex();

        let result = tokio::runtime::Runtime::new().unwrap().block_on(
            service.get_archive(address, Some("file1.txt".to_string()))
        ).unwrap();

        assert!(result.items.is_empty());
        assert_eq!(BASE64_STANDARD.decode(result.content).unwrap(), b"content1");
    }

    #[test]
    fn test_rebuild_with_index() {
        let service = create_mock_service();
        let tmp_dir = ArchiveService::create_tmp_dir().unwrap();
        let tar_path = tmp_dir.join("test.tar");
        
        // Create initial tar
        {
            let file = fs::File::create(&tar_path).unwrap();
            let mut builder = Builder::new(file);
            let mut header = tar::Header::new_gnu();
            let data = b"content";
            header.set_size(data.len() as u64);
            header.set_path("test.txt").unwrap();
            header.set_cksum();
            builder.append(&header, &data[..]).unwrap();
            builder.finish().unwrap();
        }
        
        let final_tar_path = service.rebuild_with_index(&tar_path, &tmp_dir).unwrap();
        assert!(final_tar_path.exists());
        
        // Verify final tar contains both file and index
        let file = fs::File::open(final_tar_path).unwrap();
        let mut archive = tar::Archive::new(file);
        let entries: Vec<_> = archive.entries().unwrap().map(|e| e.unwrap().path().unwrap().to_str().unwrap().to_string()).collect();
        
        assert!(entries.contains(&"test.txt".to_string()));
        assert!(entries.contains(&"archive.tar.idx".to_string()));
        
        ArchiveService::purge_tmp_dir(&tmp_dir);
    }

    #[test]
    fn test_concurrent_truncate_same_address_serialized() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::{Duration, Instant};
        use std::thread::sleep;

        let mut mock_client = MockPublicDataCachingClient::default();

        // Prepare minimal tar data returned by get
        let mut initial_tar = Vec::new();
        {
            let mut builder = Builder::new(&mut initial_tar);
            let data = b"content1";
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_path("keep.txt").unwrap();
            header.set_cksum();
            builder.append(&header, &data[..]).unwrap();
            builder.finish().unwrap();
        }
        let initial_tar_bytes = Bytes::from(initial_tar);
        // Shared counter across clones
        let put_counter = Arc::new(AtomicUsize::new(0));
        let counter_for_orig = Arc::clone(&put_counter);
        let getb_for_orig = initial_tar_bytes.clone();
        mock_client
            .expect_data_get_public()
            .returning(move |_| Ok(getb_for_orig.clone()));
        mock_client
            .expect_data_put_public()
            .returning(move |_, _| {
                counter_for_orig.fetch_add(1, Ordering::SeqCst);
                sleep(Duration::from_millis(100));
                Ok(XorName::from([1; 32]))
            });
        // Service clones underlying client during concurrent calls; configure clones similarly
        let getb_for_clone = initial_tar_bytes.clone();
        let counter_for_clone = Arc::clone(&put_counter);
        mock_client
            .expect_clone()
            .returning(move || {
                let mut m = MockPublicDataCachingClient::default();
                let getb = getb_for_clone.clone();
                let c = Arc::clone(&counter_for_clone);
                m.expect_data_get_public().returning(move |_| Ok(getb.clone()));
                m.expect_data_put_public().returning(move |_, _| {
                    c.fetch_add(1, Ordering::SeqCst);
                    sleep(Duration::from_millis(100));
                    Ok(XorName::from([1; 32]))
                });
                m
            });

        let mut mock_resolver = MockResolverService::default();
        mock_resolver
            .expect_resolve_name()
            .returning(|address| Some(address.clone()));
        mock_resolver.expect_clone().returning(|| {
            let mut m = MockResolverService::default();
            m.expect_resolve_name()
                .returning(|address| Some(address.clone()));
            // Allow further clones of the resolver mock
            m.expect_clone()
                .returning(|| {
                    let mut inner = MockResolverService::default();
                    inner.expect_resolve_name().returning(|address| Some(address.clone()));
                    inner.expect_clone().returning(MockResolverService::default);
                    inner
                });
            m
        });

        let public_data_service = PublicDataService::new(mock_client, mock_resolver.clone());
        let mut file_service = MockFileService::default();
        file_service.expect_clone().returning(MockFileService::default);
        let mut mock_archive_client = MockArchiveCachingClient::default();
        mock_archive_client.expect_clone().returning(MockArchiveCachingClient::default);
        let config = AntTpConfig::parse_from(&["anttp", "--app-private-seed", "55dcbc4624699d219b8ec293339a3b81e68815397f5a502026784d8122d09fce"]);
        let service = ArchiveService::new(public_data_service, mock_archive_client, file_service, mock_resolver, config);

        let rt = tokio::runtime::Runtime::new().unwrap();
        let wallet1 = Wallet::new_with_random_wallet(EvmNetwork::ArbitrumOne);
        let wallet2 = Wallet::new_with_random_wallet(EvmNetwork::ArbitrumOne);
        let addr = hex::encode(XorName::from([9; 32]));

        let start = Instant::now();
        rt.block_on(async {
            let s1 = service.clone();
            let s2 = service.clone();
            let addr_a = addr.clone();
            let addr_b = addr.clone();
            let f1 = tokio::spawn(async move {
                s1.truncate_archive(addr_a, "keep.txt".to_string(), wallet1, StoreType::Memory)
                    .await
                    .unwrap()
            });
            let f2 = tokio::spawn(async move {
                s2.truncate_archive(addr_b, "keep.txt".to_string(), wallet2, StoreType::Memory)
                    .await
                    .unwrap()
            });
            let _ = futures_util::future::join(f1, f2).await;
        });
        let elapsed = start.elapsed();

        // Both puts were called, second should wait for first (so total >= one delay)
        assert_eq!(put_counter.load(Ordering::SeqCst), 2);
        assert!(elapsed >= Duration::from_millis(180));
    }

    #[test]
    fn test_concurrent_truncate_different_addresses_parallel() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::{Duration, Instant};
        use std::thread::sleep;

        let mut mock_client = MockPublicDataCachingClient::default();

        // Prepare minimal tar data returned by get
        let mut initial_tar = Vec::new();
        {
            let mut builder = Builder::new(&mut initial_tar);
            let data = b"content1";
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_path("keep.txt").unwrap();
            header.set_cksum();
            builder.append(&header, &data[..]).unwrap();
            builder.finish().unwrap();
        }
        let initial_tar_bytes = Bytes::from(initial_tar);
        // Shared counter across clones
        let call_counter = Arc::new(AtomicUsize::new(0));
        let counter_for_orig = Arc::clone(&call_counter);
        let getb_for_orig = initial_tar_bytes.clone();
        mock_client
            .expect_data_get_public()
            .returning(move |_| Ok(getb_for_orig.clone()));
        mock_client
            .expect_data_put_public()
            .returning(move |_, _| {
                counter_for_orig.fetch_add(1, Ordering::SeqCst);
                sleep(Duration::from_millis(100));
                Ok(XorName::from([3; 32]))
            });
        // Service clones underlying client during concurrent calls; configure clones similarly
        let getb_for_clone = initial_tar_bytes.clone();
        let counter_for_clone = Arc::clone(&call_counter);
        mock_client
            .expect_clone()
            .returning(move || {
                let mut m = MockPublicDataCachingClient::default();
                let getb = getb_for_clone.clone();
                let c = Arc::clone(&counter_for_clone);
                m.expect_data_get_public().returning(move |_| Ok(getb.clone()));
                m.expect_data_put_public().returning(move |_, _| {
                    c.fetch_add(1, Ordering::SeqCst);
                    sleep(Duration::from_millis(100));
                    Ok(XorName::from([3; 32]))
                });
                m
            });

        let mut mock_resolver = MockResolverService::default();
        mock_resolver
            .expect_resolve_name()
            .returning(|address| Some(address.clone()));
        mock_resolver.expect_clone().returning(|| {
            let mut m = MockResolverService::default();
            m.expect_resolve_name()
                .returning(|address| Some(address.clone()));
            // Allow further clones of the resolver mock
            m.expect_clone()
                .returning(|| {
                    let mut inner = MockResolverService::default();
                    inner.expect_resolve_name().returning(|address| Some(address.clone()));
                    inner.expect_clone().returning(MockResolverService::default);
                    inner
                });
            m
        });

        let public_data_service = PublicDataService::new(mock_client, mock_resolver.clone());
        let mut file_service = MockFileService::default();
        file_service.expect_clone().returning(MockFileService::default);
        let mut mock_archive_client = MockArchiveCachingClient::default();
        mock_archive_client.expect_clone().returning(MockArchiveCachingClient::default);
        let config = AntTpConfig::parse_from(&["anttp", "--app-private-seed", "55dcbc4624699d219b8ec293339a3b81e68815397f5a502026784d8122d09fce"]);
        let service = ArchiveService::new(public_data_service, mock_archive_client, file_service, mock_resolver, config);

        let rt = tokio::runtime::Runtime::new().unwrap();
        let wallet1 = Wallet::new_with_random_wallet(EvmNetwork::ArbitrumOne);
        let wallet2 = Wallet::new_with_random_wallet(EvmNetwork::ArbitrumOne);
        let addr1 = hex::encode(XorName::from([9; 32]));
        let addr2 = hex::encode(XorName::from([8; 32]));

        let start = Instant::now();
        rt.block_on(async {
            let s1 = service.clone();
            let s2 = service.clone();
            let a1 = addr1.clone();
            let a2 = addr2.clone();
            let f1 = tokio::spawn(async move {
                s1.truncate_archive(a1, "keep.txt".to_string(), wallet1, StoreType::Memory)
                    .await
                    .unwrap()
            });
            let f2 = tokio::spawn(async move {
                s2.truncate_archive(a2, "keep.txt".to_string(), wallet2, StoreType::Memory)
                    .await
                    .unwrap()
            });
            let _ = futures_util::future::join(f1, f2).await;
        });
        let elapsed = start.elapsed();

        // Both puts were called; elapsed should be close to single sleep (i.e., significantly less than serial 2x)
        assert_eq!(call_counter.load(Ordering::SeqCst), 2);
        assert!(elapsed < Duration::from_millis(180));
    }
}*/
