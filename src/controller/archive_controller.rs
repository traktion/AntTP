use actix_multipart::form::MultipartForm;
use actix_web::{web, web::Data, HttpRequest, HttpResponse};
use crate::controller::get_store_type;
use crate::error::archive_error::ArchiveError;
use log::debug;
use crate::service::identity_filter_service::IdentityFilter;
use crate::service::archive_service::{ArchiveForm, ArchiveResponse, ArchiveService, Upload};

/// GET /archives/{address}
#[utoipa::path(
    get,
    path = "/archives/{address}",
    responses(
        (status = OK, description = "Archive retrieved successfully", body = ArchiveResponse),
        (status = BAD_REQUEST, description = "Address or x-identity-filter was invalid"),
        (status = FORBIDDEN, description = "Refused by x-identity-filter, because of the signer of the zone of the name. x-identity-filter-reason is blocked, unknown, unverified or unresolved"),
        (status = NOT_FOUND, description = "Archive not found")
    ),
    params(
        ("address" = String, Path, description = "Archive address"),
        ("x-identity-filter" = Option<String>, Header, description = "Signed content to return: known (only that of your contacts marked as known, and your own), not-blocked (default) or all")
    )
)]
pub async fn get_archive_root(
    path_params: web::Path<String>,
    archive_service: Data<ArchiveService>,
    request: HttpRequest,
) -> Result<HttpResponse, ArchiveError> {
    let address = path_params.into_inner();
    let res = archive_service.get_archive(address, None, IdentityFilter::of_request(&request)?, get_store_type(&request)).await?;
    Ok(HttpResponse::Ok().json(res))
}

/// GET /archives/{address}/{path}
#[utoipa::path(
    get,
    path = "/archives/{address}/{path}",
    responses(
        (status = OK, description = "Archive content retrieved successfully", body = ArchiveResponse),
        (status = BAD_REQUEST, description = "Address or x-identity-filter was invalid"),
        (status = FORBIDDEN, description = "Refused by x-identity-filter, because of the signer of the file, or of the zone of the name. x-identity-filter-reason is blocked, unknown, unverified or unresolved"),
        (status = NOT_FOUND, description = "Archive or path not found")
    ),
    params(
        ("address" = String, Path, description = "Archive address"),
        ("path" = String, Path, description = "Path within the archive"),
        ("x-identity-filter" = Option<String>, Header, description = "Signed content to return: known (only that of your contacts marked as known, and your own), not-blocked (default) or all")
    )
)]
pub async fn get_archive(
    path_params: web::Path<(String, String)>,
    archive_service: Data<ArchiveService>,
    request: HttpRequest,
) -> Result<HttpResponse, ArchiveError> {
    let (address, path) = path_params.into_inner();
    let res = archive_service.get_archive(address, Some(path), IdentityFilter::of_request(&request)?, get_store_type(&request)).await?;
    Ok(HttpResponse::Ok().json(res))
}

/// POST /multipart/archives
#[utoipa::path(
    post,
    path = "/multipart/archives",
    request_body(content = ArchiveForm, content_type = "multipart/form-data"),
    responses(
        (status = CREATED, description = "Archive created successfully", body = Upload),
        (status = PRECONDITION_FAILED, description = "No app private seed is configured to sign the files with"),
        (status = FORBIDDEN, description = "The app key's identity document was rotated to another key, or is marked as compromised, so the files can't be signed"),
        (status = CONFLICT, description = "The identity of the app key is not valid"),
        (status = BAD_GATEWAY, description = "The app key's identity document could not be looked up on the network"),
        (status = SERVICE_UNAVAILABLE, description = "Whether the app key's identity document is current could not be checked")
    ),
    params(
        ("x-store-type" = Option<String>, Header, description = "Store type: disk or network (default: network). disk only caches locally and does not publish. memory is deprecated, and is the same as disk")
    )
)]
pub async fn post_archive_root(
    archive_form: MultipartForm<ArchiveForm>,
    archive_service: Data<ArchiveService>,
    request: HttpRequest,
) -> Result<HttpResponse, ArchiveError> {
    debug!("Creating new archive from multipart POST");
    let res = archive_service.create_archive(None, archive_form, get_store_type(&request)).await?;
    Ok(HttpResponse::Created().json(res))
}

/// POST /multipart/archives/{path}
#[utoipa::path(
    post,
    path = "/multipart/archives/{path}",
    request_body(content = ArchiveForm, content_type = "multipart/form-data"),
    responses(
        (status = CREATED, description = "Archive created successfully", body = Upload),
        (status = PRECONDITION_FAILED, description = "No app private seed is configured to sign the files with"),
        (status = FORBIDDEN, description = "The app key's identity document was rotated to another key, or is marked as compromised, so the files can't be signed"),
        (status = CONFLICT, description = "The identity of the app key is not valid"),
        (status = BAD_GATEWAY, description = "The app key's identity document could not be looked up on the network"),
        (status = SERVICE_UNAVAILABLE, description = "Whether the app key's identity document is current could not be checked")
    ),
    params(
        ("path" = String, Path, description = "Target path (directory) for all uploads"),
        ("x-store-type" = Option<String>, Header, description = "Store type: disk or network (default: network). disk only caches locally and does not publish. memory is deprecated, and is the same as disk")
    )
)]
pub async fn post_archive(
    path_params: web::Path<String>,
    archive_form: MultipartForm<ArchiveForm>,
    archive_service: Data<ArchiveService>,
    request: HttpRequest,
) -> Result<HttpResponse, ArchiveError> {
    let path = path_params.into_inner().replace("%2F", "/");
    debug!("Creating new archive from multipart POST at path [{}]", path);
    let res = archive_service.create_archive(Some(path), archive_form, get_store_type(&request)).await?;
    Ok(HttpResponse::Created().json(res))
}

/// PUT /multipart/archives/{address}
#[utoipa::path(
    put,
    path = "/multipart/archives/{address}",
    request_body(content = ArchiveForm, content_type = "multipart/form-data"),
    responses(
        (status = OK, description = "Archive updated successfully", body = Upload),
        (status = PRECONDITION_FAILED, description = "No app private seed is configured to sign the files with"),
        (status = FORBIDDEN, description = "The app key's identity document was rotated to another key, or is marked as compromised, so the files can't be signed"),
        (status = CONFLICT, description = "The identity of the app key is not valid"),
        (status = BAD_GATEWAY, description = "The app key's identity document could not be looked up on the network"),
        (status = SERVICE_UNAVAILABLE, description = "Whether the app key's identity document is current could not be checked")
    ),
    params(
        ("address" = String, Path, description = "Archive address"),
        ("x-store-type" = Option<String>, Header, description = "Store type: disk or network (default: network). disk only caches locally and does not publish. memory is deprecated, and is the same as disk")
    )
)]
pub async fn put_archive_root(
    path_params: web::Path<String>,
    archive_form: MultipartForm<ArchiveForm>,
    archive_service: Data<ArchiveService>,
    request: HttpRequest,
) -> Result<HttpResponse, ArchiveError> {
    let address = path_params.into_inner();
    let store_type = get_store_type(&request);
    let res = archive_service
        .update_archive(
            address,
            None,
            archive_form,
            store_type,
        )
        .await?;
    Ok(HttpResponse::Ok().json(res))
}

/// PUT /multipart/archives/{address}/{path}
#[utoipa::path(
    put,
    path = "/multipart/archives/{address}/{path}",
    request_body(content = ArchiveForm, content_type = "multipart/form-data"),
    responses(
        (status = OK, description = "Archive updated successfully", body = Upload),
        (status = PRECONDITION_FAILED, description = "No app private seed is configured to sign the files with"),
        (status = FORBIDDEN, description = "The app key's identity document was rotated to another key, or is marked as compromised, so the files can't be signed"),
        (status = CONFLICT, description = "The identity of the app key is not valid"),
        (status = BAD_GATEWAY, description = "The app key's identity document could not be looked up on the network"),
        (status = SERVICE_UNAVAILABLE, description = "Whether the app key's identity document is current could not be checked")
    ),
    params(
        ("address" = String, Path, description = "Archive address"),
        ("path" = String, Path, description = "Target path within the archive"),
        ("x-store-type" = Option<String>, Header, description = "Store type: disk or network (default: network). disk only caches locally and does not publish. memory is deprecated, and is the same as disk")
    )
)]
pub async fn put_archive(
    path_params: web::Path<(String, String)>,
    archive_form: MultipartForm<ArchiveForm>,
    archive_service: Data<ArchiveService>,
    request: HttpRequest,
) -> Result<HttpResponse, ArchiveError> {
    let (address, path) = path_params.into_inner();
    let store_type = get_store_type(&request);
    let res = archive_service
        .update_archive(
            address,
            Some(path),
            archive_form,
            store_type,
        )
        .await?;
    Ok(HttpResponse::Ok().json(res))
}

/// DELETE /archives/{address}/{path}
#[utoipa::path(
    delete,
    path = "/archives/{address}/{path}",
    responses(
        (status = OK, description = "Archive truncated successfully", body = Upload)
    ),
    params(
        ("address" = String, Path, description = "Archive address"),
        ("path" = String, Path, description = "Path to truncate"),
        ("x-store-type" = Option<String>, Header, description = "Store type: disk or network (default: network). disk only caches locally and does not publish. memory is deprecated, and is the same as disk")
    )
)]
pub async fn delete_archive(
    path_params: web::Path<(String, String)>,
    archive_service: Data<ArchiveService>,
    request: HttpRequest,
) -> Result<HttpResponse, ArchiveError> {
    let (address, path) = path_params.into_inner();
    let store_type = get_store_type(&request);
    let res = archive_service
        .truncate_archive(
            address,
            path,
            store_type,
        )
        .await?;
    Ok(HttpResponse::Ok().json(res))
}

/// POST /archives/{address} (push)
#[utoipa::path(
    post,
    path = "/archives/{address}",
    responses(
        (status = OK, description = "Archive pushed successfully", body = Upload)
    ),
    params(
        ("address" = String, Path, description = "Archive address"),
        ("x-store-type" = Option<String>, Header, description = "Store type: disk or network (default: network). disk only caches locally and does not publish. memory is deprecated, and is the same as disk")
    )
)]
pub async fn push_archive(
    path_params: web::Path<String>,
    archive_service: Data<ArchiveService>,
    request: HttpRequest,
) -> Result<HttpResponse, ArchiveError> {
    let address = path_params.into_inner();
    let store_type = get_store_type(&request);
    let res = archive_service
        .push_archive(
            address,
            store_type,
        )
        .await?;
    Ok(HttpResponse::Ok().json(res))
}
