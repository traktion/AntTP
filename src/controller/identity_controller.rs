use actix_web::{web, HttpRequest, HttpResponse};
use actix_web::web::Data;
use crate::controller::get_store_type;
use crate::error::identity_error::IdentityError;
use crate::service::identity_service::{Identity, IdentityRequest, IdentityService};

#[utoipa::path(
    post,
    path = "/identity",
    request_body(
        content = IdentityRequest,
        description = "The next key, as its public key or seed. Only the public key of a seed is used: the seed is not stored",
        example = json!({ "next_seed": "my long next app seed, kept offline", "claims": "nickname: alice" })
    ),
    params(
        ("x-store-type", Header, description = "Store type: memory, disk or network (default: network). memory and disk only cache locally and do not publish",
        example = "memory"),
    ),
    responses(
        (status = CREATED, description = "First document of the identity, holding the app key. Its address is the identity", body = Identity),
        (status = BAD_REQUEST, description = "No next key, or an invalid one, was sent"),
        (status = PRECONDITION_FAILED, description = "No app private seed is configured"),
    )
)]
pub async fn post_identity(
    identity_service: Data<IdentityService>,
    identity_request: web::Json<IdentityRequest>,
    request: HttpRequest,
) -> Result<HttpResponse, IdentityError> {
    Ok(HttpResponse::Created().json(identity_service.create_identity(identity_request.into_inner(), get_store_type(&request)).await?))
}

#[utoipa::path(
    put,
    path = "/identity/{address}",
    request_body(
        content = IdentityRequest,
        description = "The key after the app key, as its public key or seed, and earlier documents to mark as compromised",
        example = json!({ "next_seed": "my long app seed after this one, kept offline", "compromised": [] })
    ),
    params(
        ("address" = String, Path, description = "Address of the identity, or of any document of its chain"),
        ("x-store-type", Header, description = "Store type: memory, disk or network (default: network). memory and disk only cache locally and do not publish, \
            and only look up pointers in the local cache", example = "memory"),
    ),
    responses(
        (status = OK, description = "New head of the identity, holding the app key, and linked from a final pointer owned by the app key", body = Identity),
        (status = BAD_REQUEST, description = "No next key, or an invalid one, was sent, or a document to mark as compromised is not in the chain"),
        (status = FORBIDDEN, description = "The app key is not the next key of the head. Run AntTP with the next seed as its app seed"),
        (status = CONFLICT, description = "The identity was already rotated to the app key, or its chain is invalid"),
        (status = PRECONDITION_FAILED, description = "No app private seed is configured"),
        (status = SERVICE_UNAVAILABLE, description = "The head could not be found, as a pointer could not be looked up"),
    )
)]
pub async fn put_identity(
    path: web::Path<String>,
    identity_service: Data<IdentityService>,
    identity_request: web::Json<IdentityRequest>,
    request: HttpRequest,
) -> Result<HttpResponse, IdentityError> {
    Ok(HttpResponse::Ok().json(identity_service.rotate_identity(path.into_inner(), identity_request.into_inner(), get_store_type(&request)).await?))
}

#[utoipa::path(
    get,
    path = "/identity/{address}",
    params(
        ("address" = String, Path, description = "Address of the identity, or of any document of its chain"),
        ("x-store-type", Header, description = "memory or disk only looks up pointers in the local cache (default: network)", example = "network"),
    ),
    responses(
        (status = OK, description = "The document, its identity and head, and the status of its key. A broken link is reported with valid set to false", body = Identity),
        (status = BAD_REQUEST, description = "The address is not an address, or not of an identity document"),
        (status = NOT_FOUND, description = "No document was found at the address"),
    )
)]
pub async fn get_identity(
    path: web::Path<String>,
    identity_service: Data<IdentityService>,
    request: HttpRequest,
) -> Result<HttpResponse, IdentityError> {
    Ok(HttpResponse::Ok().json(identity_service.resolve_identity(path.into_inner(), get_store_type(&request)).await?))
}

#[utoipa::path(
    get,
    path = "/identity",
    params(
        ("x-store-type", Header, description = "memory or disk only looks up pointers in the local cache (default: network)", example = "network"),
    ),
    responses(
        (status = OK, description = "The configured identity document of the app key (--app-identity)", body = Identity),
        (status = NOT_FOUND, description = "No app identity is configured, or its document was not found"),
        (status = PRECONDITION_FAILED, description = "The app identity does not hold the app key, or no app private seed is configured"),
    )
)]
pub async fn get_app_identity(
    identity_service: Data<IdentityService>,
    request: HttpRequest,
) -> Result<HttpResponse, IdentityError> {
    Ok(HttpResponse::Ok().json(identity_service.get_app_identity(get_store_type(&request)).await?))
}
