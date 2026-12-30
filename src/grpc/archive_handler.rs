use tonic::{Request, Response, Status};
use actix_web::web::Data;
use actix_multipart::form::tempfile::TempFile;
use actix_multipart::form::MultipartForm;
use std::io::Write;
use crate::service::archive_service::{ArchiveForm, ArchiveService, ArchiveRaw as ServiceArchiveRaw, Upload as ServiceUpload};
use crate::controller::StoreType;
use crate::error::GetError;
use crate::service::identity_filter_service::IdentityFilter;
use crate::error::archive_error::ArchiveError;

pub mod archive_proto {
    tonic::include_proto!("archive");
}

use archive_proto::archive_service_server::ArchiveService as ArchiveServiceTrait;
pub use archive_proto::archive_service_server::ArchiveServiceServer;
use archive_proto::{CreateArchiveRequest, UpdateArchiveRequest, TruncateArchiveRequest, GetArchiveRequest, ListArchiveRequest, ListArchiveResponse, PushArchiveRequest, ArchiveResponse, Item, File as ProtoFile};
use crate::model::path_detail::PathDetail;

pub struct ArchiveHandler {
    archive_service: Data<ArchiveService>
}

impl ArchiveHandler {
    pub fn new(archive_service: Data<ArchiveService>) -> Self {
        Self { archive_service }
    }

    /// Writes the files to temporary files on a blocking thread, as they may be large (see #319).
    async fn map_to_multipart_form(files: Vec<ProtoFile>) -> Result<MultipartForm<ArchiveForm>, Status> {
        tokio::task::spawn_blocking(move || Self::write_temp_files(files)).await
            .map_err(|e| Status::internal(format!("Failed to write temp files: {}", e)))?
    }

    fn write_temp_files(files: Vec<ProtoFile>) -> Result<MultipartForm<ArchiveForm>, Status> {
        let mut temp_files = Vec::new();
        for file in files {
            let mut temp_file = tempfile::NamedTempFile::new().map_err(|e|
                Status::internal(format!("Failed to create temp file: {}", e))
            )?;
            temp_file.write_all(&file.content).map_err(|e|
                Status::internal(format!("Failed to write to temp file: {}", e))
            )?;

            temp_files.push(TempFile {
                file: temp_file,
                file_name: Some(file.name),
                content_type: None,
                size: file.content.len(),
            });
        }
        Ok(MultipartForm(ArchiveForm { files: temp_files }))
    }

    fn map_items(items: Vec<PathDetail>) -> Vec<Item> {
        items.into_iter().map(|pd| Item {
            name: pd.display,
            modified: pd.modified,
            size: pd.size,
            r#type: format!("{:?}", pd.path_type),
        }).collect()
    }
}

impl From<ServiceUpload> for ArchiveResponse {
    fn from(upload: ServiceUpload) -> Self {
        ArchiveResponse {
            address: upload.address,
            command_ids: upload.command_ids.unwrap_or_default(),
            ..Default::default()
        }
    }
}

impl From<ServiceArchiveRaw> for ArchiveResponse {
    fn from(res: ServiceArchiveRaw) -> Self {
        ArchiveResponse {
            address: Some(res.address),
            items: ArchiveHandler::map_items(res.items),
            content: Some(res.content.into()),
            command_ids: vec![],
        }
    }
}

impl From<ArchiveError> for Status {
    fn from(error: ArchiveError) -> Self {
        match error {
            // signing was refused, as the app key's identity isn't current
            ArchiveError::IdentityError(identity_error) => Status::from(*identity_error),
            ArchiveError::GetError(GetError::InvalidIdentityFilter(_)) => Status::invalid_argument(error.to_string()),
            error => super::status_of(&error),
        }
    }
}

#[tonic::async_trait]
impl ArchiveServiceTrait for ArchiveHandler {
    async fn create_archive(
        &self,
        request: Request<CreateArchiveRequest>,
    ) -> Result<Response<ArchiveResponse>, Status> {
        let req = request.into_inner();
        let archive_form = Self::map_to_multipart_form(req.files).await?;

        let result = self.archive_service.create_archive(
            req.path,
            archive_form,
            StoreType::from(req.store_type.unwrap_or_default())
        ).await?;

        Ok(Response::new(ArchiveResponse::from(result)))
    }

    async fn update_archive(
        &self,
        request: Request<UpdateArchiveRequest>,
    ) -> Result<Response<ArchiveResponse>, Status> {
        let req = request.into_inner();
        let archive_form = Self::map_to_multipart_form(req.files).await?;

        let result = self.archive_service.update_archive(
            req.address,
            req.path,
            archive_form,
            StoreType::from(req.store_type.unwrap_or_default()),
        ).await?;

        Ok(Response::new(ArchiveResponse::from(result)))
    }

    async fn truncate_archive(
        &self,
        request: Request<TruncateArchiveRequest>,
    ) -> Result<Response<ArchiveResponse>, Status> {
        let req = request.into_inner();

        let result = self.archive_service.truncate_archive(
            req.address,
            req.path,
            StoreType::from(req.store_type.unwrap_or_default()),
        ).await?;

        Ok(Response::new(ArchiveResponse::from(result)))
    }

    async fn get_archive(
        &self,
        request: Request<GetArchiveRequest>,
    ) -> Result<Response<ArchiveResponse>, Status> {
        let req = request.into_inner();

        let identity_filter = IdentityFilter::parse(req.identity_filter.as_deref()).map_err(ArchiveError::from)?;
        let result = self.archive_service.get_archive_binary(req.address, req.path, identity_filter, StoreType::from(req.store_type.unwrap_or_default())).await?;

        Ok(Response::new(ArchiveResponse::from(result)))
    }

    async fn list_archive(
        &self,
        request: Request<ListArchiveRequest>,
    ) -> Result<Response<ListArchiveResponse>, Status> {
        let req = request.into_inner();

        let identity_filter = IdentityFilter::parse(req.identity_filter.as_deref()).map_err(ArchiveError::from)?;
        let result = self.archive_service.get_archive_binary(req.address, req.path, identity_filter, StoreType::Network).await?;

        Ok(Response::new(ListArchiveResponse {
            address: result.address,
            items: Self::map_items(result.items),
        }))
    }

    async fn push_archive(
        &self,
        request: Request<PushArchiveRequest>,
    ) -> Result<Response<ArchiveResponse>, Status> {
        let req = request.into_inner();

        let result = self.archive_service.push_archive(
            req.address,
            StoreType::from(req.store_type.unwrap_or_else(|| "network".to_string())),
        ).await?;

        Ok(Response::new(ArchiveResponse::from(result)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_upload_mapping() {
        let upload = ServiceUpload::new(Some("0x1234".to_string()));
        let response = ArchiveResponse::from(upload);
        assert_eq!(response.address, Some("0x1234".to_string()));
        assert!(response.items.is_empty());
        assert!(response.content.is_none());
    }
}
