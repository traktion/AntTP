use actix_web::{web, HttpRequest, HttpResponse};
use actix_web::web::Data;
use log::debug;
use crate::controller::{get_store_type, pnr_data_seed};
use crate::error::CreateError;
use crate::error::pointer_error::PointerError;
use crate::model::pnr::{PnrZone, PnrRecord, PnrZoneRecord};
use crate::service::identity_filter_service::IdentityFilter;
use crate::service::pnr_service::PnrService;

#[utoipa::path(
    post,
    path = "/pnr/mutable",
    request_body(
        content = PnrZone
    ),
    responses(
        (status = CREATED, description = "PNR zone created successfully", body = PnrZone),
        (status = BAD_REQUEST, description = "PNR name, zone body or x-data-seed was invalid. The name must be that of a zone, without dots, and not reserved"),
        (status = PAYLOAD_TOO_LARGE, description = "PNR zone would be larger than a chunk (4 MiB)"),
        (status = PRECONDITION_FAILED, description = "The zone is to be signed, but no app private seed is configured"),
        (status = NOT_FOUND, description = "The zone is to be signed, but the app key has no identity document"),
        (status = FORBIDDEN, description = "The zone is to be signed, but the app key's identity document was rotated to another key, or is marked as compromised"),
        (status = CONFLICT, description = "The zone is to be signed, but the identity of the app key is not valid"),
        (status = SERVICE_UNAVAILABLE, description = "The zone is to be signed, but whether the app key's identity document is current could not be checked, as a pointer or document could not be looked up")
    ),
    params(
        ("x-store-type", Header, description = "Store type: disk or network (default: network). disk only caches locally and does not publish. memory is deprecated, and is the same as disk",
        example = "disk"),
        ("x-data-seed", Header, description = "Namespace of the name: resolver (default), personal, or a custom seed in the format of a name, e.g. my-recipes. Anyone who knows a custom seed can claim names that are not taken",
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
        (status = BAD_REQUEST, description = "PNR name, zone body or x-data-seed was invalid. The name must be that of a zone, without dots, and not reserved"),
        (status = PAYLOAD_TOO_LARGE, description = "PNR zone would be larger than a chunk (4 MiB)"),
        (status = PRECONDITION_FAILED, description = "The zone is to be signed, but no app private seed is configured"),
        (status = NOT_FOUND, description = "The zone is to be signed, but the app key has no identity document"),
        (status = FORBIDDEN, description = "The zone is to be signed, but the app key's identity document was rotated to another key, or is marked as compromised"),
        (status = CONFLICT, description = "The zone is to be signed, but the identity of the app key is not valid"),
        (status = SERVICE_UNAVAILABLE, description = "The zone is to be signed, but whether the app key's identity document is current could not be checked, as a pointer or document could not be looked up")
    ),
    params(
        ("x-store-type", Header, description = "Store type: disk or network (default: network). disk only caches locally and does not publish. memory is deprecated, and is the same as disk",
        example = "disk"),
        ("x-data-seed", Header, description = "Namespace of the name: resolver (default), personal, or a custom seed in the format of a name, e.g. my-recipes. Anyone who knows a custom seed can claim names that are not taken",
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
        ("name", description = "Name of the PNR zone. The name in the body is ignored"),
        ("x-store-type", Header, description = "Store type: disk or network (default: network). disk only caches locally and does not publish. memory is deprecated, and is the same as disk",
        example = "disk"),
        ("x-data-seed", Header, description = "Namespace of the name: resolver (default), personal, or a custom seed in the format of a name, e.g. my-recipes. Anyone who knows a custom seed can claim names that are not taken",
        example = "resolver"),
    ),
    request_body(
        content = PnrZone
    ),
    responses(
        (status = OK, description = "PNR zone updated successfully", body = PnrZone),
        (status = BAD_REQUEST, description = "PNR name, zone body or x-data-seed was invalid. The name must be that of a zone, without dots, and not reserved"),
        (status = PAYLOAD_TOO_LARGE, description = "PNR zone would be larger than a chunk (4 MiB)"),
        (status = PRECONDITION_FAILED, description = "The zone is to be signed, but no app private seed is configured"),
        (status = NOT_FOUND, description = "PNR zone not found, or the zone is to be signed, but the app key has no identity document"),
        (status = FORBIDDEN, description = "The zone is to be signed, but the app key's identity document was rotated to another key, or is marked as compromised"),
        (status = CONFLICT, description = "The zone is to be signed, but the identity of the app key is not valid"),
        (status = SERVICE_UNAVAILABLE, description = "The zone is to be signed, but whether the app key's identity document is current could not be checked, as a pointer or document could not be looked up")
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
        ("name", description = "Name of the PNR zone. The name in the body is ignored"),
        ("x-store-type", Header, description = "Store type: disk or network (default: network). disk only caches locally and does not publish. memory is deprecated, and is the same as disk",
        example = "disk"),
        ("x-data-seed", Header, description = "Namespace of the name: resolver (default), personal, or a custom seed in the format of a name, e.g. my-recipes. Anyone who knows a custom seed can claim names that are not taken",
        example = "resolver"),
    ),
    request_body(
        content = PnrZone
    ),
    responses(
        (status = OK, description = "PNR zone records appended/replaced successfully", body = PnrZone),
        (status = BAD_REQUEST, description = "PNR name, zone body or x-data-seed was invalid. The name must be that of a zone, without dots, and not reserved"),
        (status = PAYLOAD_TOO_LARGE, description = "PNR zone would be larger than a chunk (4 MiB)"),
        (status = PRECONDITION_FAILED, description = "The zone is to be signed, but no app private seed is configured"),
        (status = NOT_FOUND, description = "PNR zone not found, or the zone is to be signed, but the app key has no identity document"),
        (status = FORBIDDEN, description = "The zone is to be signed, but the app key's identity document was rotated to another key, or is marked as compromised"),
        (status = CONFLICT, description = "The zone is to be signed, but the identity of the app key is not valid"),
        (status = SERVICE_UNAVAILABLE, description = "The zone is to be signed, but whether the app key's identity document is current could not be checked, as a pointer or document could not be looked up")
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
        ("name", description = "Name of a PNR zone, or of a record in it (e.g. blog.mysite), which returns the zone with only that record"),
        ("x-data-seed", Header, description = "Namespace of the name: resolver (default), personal, or a custom seed in the format of a name, e.g. my-recipes. Anyone who knows a custom seed can claim names that are not taken",
        example = "resolver"),
        ("x-signer-public-key", Header, description = "Verifies a signed zone. `declared` uses the identity document that the zone says signed it, which shows who signed it, but not that they are who you expect. A public key, or the address of an identity document, must also be that of the signer: an address matches zones signed by any document of the same identity. Without it, nothing is verified"),
        ("x-identity-filter", Header, description = "Signed content to return: known (only that of your contacts marked as known, and your own), not-blocked (default) or all", example = "not-blocked"),
        ("x-store-type", Header, description = "disk only looks up the pointers of the signer's identity in the local cache (default: network). memory is deprecated, and is the same as disk", example = "network"),
    ),
    responses(
        (status = OK, description = "PNR zone retrieved successfully. A signed zone has its signer in `signature`, with the verification result if x-signer-public-key was sent", body = PnrZone),
        (status = BAD_REQUEST, description = "PNR name, x-data-seed, x-signer-public-key or x-identity-filter was invalid"),
        (status = FORBIDDEN, description = "Refused by x-identity-filter, because of the signer of the zone. x-identity-filter-reason is blocked, unknown, unverified or unresolved"),
        (status = NOT_FOUND, description = "PNR zone or record not found, or the name is reserved"),
        (status = BAD_GATEWAY, description = "PNR zone could not be read from the network")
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
        pnr_service.get_pnr(name, pnr_data_seed(&request)?, get_store_type(&request), signer_header(&request)?, IdentityFilter::of_request(&request).map_err(PointerError::from)?).await?
    ))
}

#[utoipa::path(
    put,
    path = "/pnr/{name}/{record}",
    params(
        ("name", description = "Name of the PNR zone. For a name beneath it (e.g. blog.mysite), the record is beneath that name"),
        ("record", description = "PNR record key"),
        ("x-store-type", Header, description = "Store type: disk or network (default: network). disk only caches locally and does not publish. memory is deprecated, and is the same as disk",
        example = "disk"),
        ("x-data-seed", Header, description = "Namespace of the name: resolver (default), personal, or a custom seed in the format of a name, e.g. my-recipes. Anyone who knows a custom seed can claim names that are not taken",
        example = "resolver"),
    ),
    request_body(
        content = PnrRecord
    ),
    responses(
        (status = OK, description = "PNR record added/updated successfully", body = PnrZone),
        (status = BAD_REQUEST, description = "PNR name, record or x-data-seed was invalid, or the name is reserved"),
        (status = PAYLOAD_TOO_LARGE, description = "PNR zone would be larger than a chunk (4 MiB)"),
        (status = PRECONDITION_FAILED, description = "The zone is to be signed, but no app private seed is configured"),
        (status = NOT_FOUND, description = "PNR zone not found, or the zone is to be signed, but the app key has no identity document"),
        (status = FORBIDDEN, description = "The zone is to be signed, but the app key's identity document was rotated to another key, or is marked as compromised"),
        (status = CONFLICT, description = "The zone is to be signed, but the identity of the app key is not valid"),
        (status = SERVICE_UNAVAILABLE, description = "The zone is to be signed, but whether the app key's identity document is current could not be checked, as a pointer or document could not be looked up")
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
        ("name", description = "Name of the PNR zone. For a name beneath it (e.g. blog.mysite), the record is beneath that name"),
        ("record", description = "PNR record key"),
        ("x-data-seed", Header, description = "Namespace of the name: resolver (default), personal, or a custom seed in the format of a name, e.g. my-recipes. Anyone who knows a custom seed can claim names that are not taken",
        example = "resolver"),
        ("x-signer-public-key", Header, description = "Verifies a signed zone. `declared` uses the identity document that the zone says signed it, which shows who signed it, but not that they are who you expect. A public key, or the address of an identity document, must also be that of the signer: an address matches zones signed by any document of the same identity. Without it, nothing is verified"),
        ("x-identity-filter", Header, description = "Signed content to return: known (only that of your contacts marked as known, and your own), not-blocked (default) or all", example = "not-blocked"),
        ("x-store-type", Header, description = "disk only looks up the pointers of the signer's identity, or of the identity of an ID record, in the local cache (default: network). memory is deprecated, and is the same as disk", example = "network"),
    ),
    responses(
        (status = OK, description = "PNR record retrieved successfully, with the version and signature of its zone. An ID record has its identity too, resolved to the head of its chain, unless it could not be resolved", body = PnrZoneRecord),
        (status = BAD_REQUEST, description = "PNR name, x-data-seed, x-signer-public-key or x-identity-filter was invalid"),
        (status = FORBIDDEN, description = "Refused by x-identity-filter, because of the signer of the zone. x-identity-filter-reason is blocked, unknown, unverified or unresolved"),
        (status = NOT_FOUND, description = "PNR zone or record not found"),
        (status = BAD_GATEWAY, description = "PNR zone could not be read from the network")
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
        pnr_service.get_pnr_record(name, record_key, pnr_data_seed(&request)?, get_store_type(&request), signer_header(&request)?, IdentityFilter::of_request(&request).map_err(PointerError::from)?).await?
    ))
}

/// What to verify a signed zone with: `declared`, a public key or an identity document address.
/// An empty header is treated as absent; a header that can't be read is refused, rather than
/// skipping the check of who signed the zone.
fn signer_header(request: &HttpRequest) -> Result<Option<String>, CreateError> {
    let Some(header) = request.headers().get("x-signer-public-key") else {
        return Ok(None);
    };
    let signer = header.to_str()
        .map_err(|_| CreateError::InvalidData("x-signer-public-key must be declared, or a public key or an address in hex".to_string()))?
        .trim();
    Ok((!signer.is_empty()).then(|| signer.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::http::header::HeaderValue;
    use actix_web::test::TestRequest;

    fn signer_of(value: HeaderValue) -> Result<Option<String>, CreateError> {
        signer_header(&TestRequest::default().insert_header(("x-signer-public-key", value)).to_http_request())
    }

    #[test]
    fn test_signer_header() {
        assert_eq!(signer_header(&TestRequest::default().to_http_request()).unwrap(), None);
        assert_eq!(signer_of(HeaderValue::from_static(" abcd ")).unwrap(), Some("abcd".to_string()));
        assert_eq!(signer_of(HeaderValue::from_static("  ")).unwrap(), None);
    }

    #[test]
    fn test_unreadable_signer_header_is_refused_not_ignored() {
        let error = signer_of(HeaderValue::from_bytes(b"abcd\xff").unwrap()).unwrap_err();
        assert!(matches!(error, CreateError::InvalidData(_)));
    }
}
