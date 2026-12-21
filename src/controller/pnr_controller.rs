use actix_web::{web, HttpRequest, HttpResponse};
use actix_web::web::Data;
use log::debug;
use crate::controller::{get_store_type, pnr_data_seed};
use crate::error::pointer_error::PointerError;
use crate::model::pnr::{PnrZone, PnrRecord};
use crate::service::pnr_service::PnrService;

#[utoipa::path(
    post,
    path = "/pnr/mutable",
    request_body(
        content = PnrZone
    ),
    responses(
        (status = CREATED, description = "PNR zone created successfully", body = PnrZone),
        (status = BAD_REQUEST, description = "PNR zone body or x-data-seed was invalid"),
        (status = PAYLOAD_TOO_LARGE, description = "PNR zone would be larger than a chunk (4 MiB)")
    ),
    params(
        ("x-store-type", Header, description = "Store type: memory, disk or network (default: network). memory and disk only cache locally and do not publish",
        example = "memory"),
        ("x-data-seed", Header, description = "Namespace of the name: resolver (default), personal, or any other text as a custom seed. Anyone who knows a custom seed can claim names that are not taken",
        example = "resolver"),
    ),
)]
pub async fn post_mutable_pnr(
    pnr_service: Data<PnrService>,
    pnr_zone: web::Json<PnrZone>,
    request: HttpRequest,
) -> Result<HttpResponse, PointerError> {
    debug!("Creating new mutable PNR zone");
    Ok(HttpResponse::Created().json(
        pnr_service.create_mutable_pnr(pnr_zone.into_inner(), get_store_type(&request), pnr_data_seed(&request)?).await?
    ))
}

#[utoipa::path(
    post,
    path = "/pnr/immutable",
    request_body(
        content = PnrZone
    ),
    responses(
        (status = CREATED, description = "Immutable PNR zone created successfully", body = PnrZone),
        (status = BAD_REQUEST, description = "PNR zone body or x-data-seed was invalid"),
        (status = PAYLOAD_TOO_LARGE, description = "PNR zone would be larger than a chunk (4 MiB)")
    ),
    params(
        ("x-store-type", Header, description = "Store type: memory, disk or network (default: network). memory and disk only cache locally and do not publish",
        example = "memory"),
        ("x-data-seed", Header, description = "Namespace of the name: resolver (default), personal, or any other text as a custom seed. Anyone who knows a custom seed can claim names that are not taken",
        example = "resolver"),
    ),
)]
pub async fn post_immutable_pnr(
    pnr_service: Data<PnrService>,
    pnr_zone: web::Json<PnrZone>,
    request: HttpRequest,
) -> Result<HttpResponse, PointerError> {
    debug!("Creating new immutable PNR zone");
    Ok(HttpResponse::Created().json(
        pnr_service.create_immutable_pnr(pnr_zone.into_inner(), get_store_type(&request), pnr_data_seed(&request)?).await?
    ))
}

#[utoipa::path(
    put,
    path = "/pnr/{name}",
    params(
        ("name", description = "PNR name"),
        ("x-store-type", Header, description = "Store type: memory, disk or network (default: network). memory and disk only cache locally and do not publish",
        example = "memory"),
        ("x-data-seed", Header, description = "Namespace of the name: resolver (default), personal, or any other text as a custom seed. Anyone who knows a custom seed can claim names that are not taken",
        example = "resolver"),
    ),
    request_body(
        content = PnrZone
    ),
    responses(
        (status = OK, description = "PNR zone updated successfully", body = PnrZone),
        (status = BAD_REQUEST, description = "PNR zone body or x-data-seed was invalid"),
        (status = PAYLOAD_TOO_LARGE, description = "PNR zone would be larger than a chunk (4 MiB)")
    ),
)]
pub async fn put_pnr(
    path: web::Path<String>,
    pnr_service: Data<PnrService>,
    pnr_zone: web::Json<PnrZone>,
    request: HttpRequest,
) -> Result<HttpResponse, PointerError> {
    let name = path.into_inner();

    debug!("Updating PNR zone");
    Ok(HttpResponse::Ok().json(
        pnr_service.update_pnr(name, pnr_zone.into_inner(), get_store_type(&request), pnr_data_seed(&request)?).await?
    ))
}

#[utoipa::path(
    patch,
    path = "/pnr/{name}",
    params(
        ("name", description = "PNR name"),
        ("x-store-type", Header, description = "Store type: memory, disk or network (default: network). memory and disk only cache locally and do not publish",
        example = "memory"),
        ("x-data-seed", Header, description = "Namespace of the name: resolver (default), personal, or any other text as a custom seed. Anyone who knows a custom seed can claim names that are not taken",
        example = "resolver"),
    ),
    request_body(
        content = PnrZone
    ),
    responses(
        (status = OK, description = "PNR zone records appended/replaced successfully", body = PnrZone),
        (status = BAD_REQUEST, description = "PNR zone body or x-data-seed was invalid"),
        (status = PAYLOAD_TOO_LARGE, description = "PNR zone would be larger than a chunk (4 MiB)")
    ),
)]
pub async fn patch_pnr(
    path: web::Path<String>,
    pnr_service: Data<PnrService>,
    pnr_zone: web::Json<PnrZone>,
    request: HttpRequest,
) -> Result<HttpResponse, PointerError> {
    let name = path.into_inner();

    debug!("Appending PNR records to zone");
    Ok(HttpResponse::Ok().json(
        pnr_service.append_pnr(name, pnr_zone.into_inner(), get_store_type(&request), pnr_data_seed(&request)?).await?
    ))
}

#[utoipa::path(
    get,
    path = "/pnr/{name}",
    params(
        ("name", description = "PNR name"),
        ("x-data-seed", Header, description = "Namespace of the name: resolver (default), personal, or any other text as a custom seed. Anyone who knows a custom seed can claim names that are not taken",
        example = "resolver"),
    ),
    responses(
        (status = OK, description = "PNR zone retrieved successfully", body = PnrZone),
        (status = BAD_REQUEST, description = "x-data-seed was invalid"),
        (status = NOT_FOUND, description = "PNR zone not found")
    ),
)]
pub async fn get_pnr(
    path: web::Path<String>,
    pnr_service: Data<PnrService>,
    request: HttpRequest,
) -> Result<HttpResponse, PointerError> {
    let name = path.into_inner();

    debug!("Getting PNR zone");
    Ok(HttpResponse::Ok().json(
        pnr_service.get_pnr(name, pnr_data_seed(&request)?).await?
    ))
}

#[utoipa::path(
    put,
    path = "/pnr/{name}/{record}",
    params(
        ("name", description = "PNR zone name"),
        ("record", description = "PNR record key"),
        ("x-store-type", Header, description = "Store type: memory, disk or network (default: network). memory and disk only cache locally and do not publish",
        example = "memory"),
        ("x-data-seed", Header, description = "Namespace of the name: resolver (default), personal, or any other text as a custom seed. Anyone who knows a custom seed can claim names that are not taken",
        example = "resolver"),
    ),
    request_body(
        content = PnrRecord
    ),
    responses(
        (status = OK, description = "PNR record added/updated successfully", body = PnrZone),
        (status = BAD_REQUEST, description = "PNR record body or x-data-seed was invalid"),
        (status = PAYLOAD_TOO_LARGE, description = "PNR zone would be larger than a chunk (4 MiB)")
    ),
)]
pub async fn put_pnr_record(
    path: web::Path<(String, String)>,
    pnr_service: Data<PnrService>,
    pnr_record: web::Json<PnrRecord>,
    request: HttpRequest,
) -> Result<HttpResponse, PointerError> {
    let (name, record_key) = path.into_inner();

    debug!("Updating PNR record {} in zone {}", record_key, name);
    Ok(HttpResponse::Ok().json(
        pnr_service.update_pnr_record(name, record_key, pnr_record.into_inner(), get_store_type(&request), pnr_data_seed(&request)?).await?
    ))
}

#[utoipa::path(
    get,
    path = "/pnr/{name}/{record}",
    params(
        ("name", description = "PNR zone name"),
        ("record", description = "PNR record key"),
        ("x-data-seed", Header, description = "Namespace of the name: resolver (default), personal, or any other text as a custom seed. Anyone who knows a custom seed can claim names that are not taken",
        example = "resolver"),
        ("x-store-type", Header, description = "For an ID record: memory or disk only looks up the pointers of its identity in the local cache (default: network)",
        example = "network"),
    ),
    responses(
        (status = OK, description = "PNR record retrieved successfully. An ID record has its identity too, resolved to the head of its chain, unless it could not be resolved", body = PnrRecord),
        (status = BAD_REQUEST, description = "x-data-seed was invalid"),
        (status = NOT_FOUND, description = "PNR zone or record not found")
    ),
)]
pub async fn get_pnr_record(
    path: web::Path<(String, String)>,
    pnr_service: Data<PnrService>,
    request: HttpRequest,
) -> Result<HttpResponse, PointerError> {
    let (name, record_key) = path.into_inner();

    debug!("Getting PNR record {} in zone {}", record_key, name);
    Ok(HttpResponse::Ok().json(
        pnr_service.get_pnr_record(name, record_key, get_store_type(&request), pnr_data_seed(&request)?).await?
    ))
}
