use actix_web::{web, HttpResponse};
use actix_web::web::Data;
use log::debug;
use crate::error::pointer_error::PointerError;
use crate::service::pointer_service::PointerService;

// todo: #232 step B - re-add post_pointer/put_pointer against the ant-core pointer API

#[utoipa::path(
    get,
    path = "/anttp-0/pointer/{address}",
    params(
        ("address" = String, Path, description = "Pointer address"),
    ),
    responses(
        (status = OK, description = "Pointer found successfully", body = crate::service::pointer_service::Pointer),
        (status = NOT_FOUND, description = "Pointer was not found")
    ),
)]
pub async fn get_pointer(
    path: web::Path<String>,
    pointer_service: Data<PointerService>,
) -> Result<HttpResponse, PointerError> {
    let address = path.into_inner();

    debug!("Getting pointer at [{}]", address);
    Ok(HttpResponse::Ok().json(pointer_service.get_pointer(address).await?))
}
