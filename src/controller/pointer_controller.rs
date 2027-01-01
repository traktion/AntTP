use actix_web::{web, HttpRequest, HttpResponse};
use actix_web::web::Data;
use log::debug;
use crate::error::pointer_error::PointerError;
use crate::controller::{get_store_type, data_seed};
use crate::service::pointer_service::{Pointer, PointerService};

#[utoipa::path(
    post,
    path = "/pointers",
    request_body(
        content = Pointer
    ),
    responses(
        (status = CREATED, description = "Pointer created successfully", body = Pointer),
        (status = BAD_REQUEST, description = "Pointer body or x-data-seed was invalid")
    ),
    params(
        ("x-store-type", Header, description = "Store type: disk or network (default: network). disk only caches locally and does not publish. memory is deprecated, and is the same as disk",
        example = "disk"),
        ("x-data-seed", Header, description = "Seed of the key that owns the pointer: personal (default), resolver, or a custom seed in the format of a name, e.g. my-recipes. Anyone who knows a custom seed can update its pointers",
        example = "personal"),
    ),
)]
pub async fn post_pointer(
    pointer_service: Data<PointerService>,
    pointer: web::Json<Pointer>,
    request: HttpRequest,
) -> Result<HttpResponse, PointerError> {
    debug!("Creating new pointer");
    Ok(HttpResponse::Created().json(
        pointer_service.create_pointer(pointer.into_inner(), get_store_type(&request), data_seed(&request)?).await?
    ))
}

#[utoipa::path(
    put,
    path = "/pointers/{address}",
    params(
        ("address", description = "Address or name of pointer"),
        ("x-store-type", Header, description = "Store type: disk or network (default: network). disk only caches locally and does not publish. memory is deprecated, and is the same as disk",
        example = "disk"),
        ("x-data-seed", Header, description = "Seed of the key that owns the pointer: personal (default), resolver, or a custom seed in the format of a name, e.g. my-recipes. Anyone who knows a custom seed can update its pointers",
        example = "personal"),
    ),
    request_body(
        content = Pointer
    ),
    responses(
        (status = OK, description = "Pointer updated successfully", body = Pointer),
        (status = BAD_REQUEST, description = "Pointer body or x-data-seed was invalid, or the address is not derived from the name and seed"),
        (status = NOT_FOUND, description = "Pointer was not found. It is not created: use POST to create a pointer"),
        (status = BAD_GATEWAY, description = "Pointer could not be looked up, e.g. the network is offline")
    ),
)]
pub async fn put_pointer(
    path: web::Path<String>,
    pointer_service: Data<PointerService>,
    pointer: web::Json<Pointer>,
    request: HttpRequest,
) -> Result<HttpResponse, PointerError> {
    let address = path.into_inner();

    debug!("Updating pointer");
    Ok(HttpResponse::Ok().json(
        pointer_service.update_pointer(address, pointer.into_inner(), get_store_type(&request), data_seed(&request)?).await?
    ))
}

#[utoipa::path(
    get,
    path = "/pointers/{address}",
    params(
        ("address" = String, Path, description = "Pointer address or name"),
        ("x-data-seed", Header, description = "Seed of the key that owns the pointer, when it is requested by name: personal (default), resolver, or a custom seed in the format of a name, e.g. my-recipes",
        example = "personal"),
    ),
    responses(
        (status = OK, description = "Pointer found successfully", body = Pointer),
        (status = BAD_REQUEST, description = "x-data-seed was invalid"),
        (status = NOT_FOUND, description = "Pointer was not found")
    ),
)]
pub async fn get_pointer(
    path: web::Path<String>,
    pointer_service: Data<PointerService>,
    request: HttpRequest,
) -> Result<HttpResponse, PointerError> {
    let address = path.into_inner();

    debug!("Getting pointer at [{}]", address);
    Ok(HttpResponse::Ok().json(pointer_service.get_pointer(address, data_seed(&request)?).await?))
}
