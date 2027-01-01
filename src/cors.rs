//! Cross-origin access (CORS) for browser apps.
//!
//! Content is public data with no logins, so pages from any origin may read it. The API and MCP
//! can spend from the wallet and use the personal key, and `/static` holds local files, so only
//! the origins in `--cors-allowed-origins` may use them. The same goes for AntTP's other reserved
//! hosts (see [`crate::reserved_host`]), such as the Swagger UI.
//!
//! This only tells browsers what other origins may read or send. It does not stop same-origin
//! apps, or requests that need no preflight, from calling the API. With `--app-permissions`,
//! [`crate::admin::permission::middleware`] does, so any REST API request that gets this far may be answered.

use actix_cors::Cors;
use actix_web::dev::{RequestHead, Url};
use actix_web::http::Uri;
use crate::config::anttp_config::AntTpConfig;
use crate::reserved_host;
use crate::reserved_host::ReservedHost;

/// As above, while a local directory is hosted there. Otherwise, it is a name like any other.
const STATIC_PATH: &str = "/static";
/// Response headers that cross-origin apps may read, besides those that browsers always allow.
const EXPOSED_HEADERS: [&str; 13] = [
    "accept-ranges", "content-length", "content-range", "etag", "mcp-session-id",
    "x-data-signature", "x-data-signature-verified", "x-signer-identity", "x-signer-key-status",
    "x-identity", "x-identity-head", "x-identity-key-status", "x-identity-filter-reason",
];
/// How long browsers may remember a preflight response, in seconds.
const PREFLIGHT_MAX_AGE: usize = 3600;

pub fn build_cors(ant_tp_config: &AntTpConfig) -> Cors {
    let allowed_origins = ant_tp_config.cors_allowed_origins.clone();
    let is_static_hosted = !ant_tp_config.static_file_directory.is_empty();
    let has_app_permissions = ant_tp_config.app_permissions;
    Cors::default()
        .allowed_origin_fn(move |origin, request| {
            is_content(request, is_static_hosted)
                || (has_app_permissions && reserved_host::of_request(request) == Some(ReservedHost::RestApi))
                || allowed_origins.iter().any(|allowed| allowed.as_bytes() == origin.as_bytes())
        })
        .allow_any_method()
        .allow_any_header()
        .expose_headers(EXPOSED_HEADERS)
        .max_age(PREFLIGHT_MAX_AGE)
        // requests from other origins still run, but without CORS headers
        .block_on_origin_mismatch(false)
}

/// Whether a request is for content, rather than a reserved host (e.g. the API) or local files.
fn is_content(request: &RequestHead, is_static_hosted: bool) -> bool {
    match reserved_host::of_request(request) {
        // the OpenAPI document only describes the API, so any app (e.g. the Swagger UI) may read it
        Some(ReservedHost::RestApi) => return Url::new(request.uri.clone()).path() == reserved_host::OPENAPI_PATH,
        Some(_) => return false,
        None => {}
    }
    // decoded as the router does, so that an encoded path can't pass as content
    let url = Url::new(request.uri.clone());
    let path = url.path();
    let is_static = path.strip_prefix(STATIC_PATH).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
    !(is_static_hosted && is_static)
}

/// Parses an origin given on the command line into the form that browsers send, so that it can be
/// compared with the `Origin` header: lower case, with no path and no default port.
pub fn parse_origin(value: &str) -> Result<String, String> {
    let expected = || format!("[{}] is not an origin, e.g. http://example:8080", value);
    let uri = value.trim().parse::<Uri>().map_err(|_| expected())?;
    let (Some(scheme), Some(authority)) = (uri.scheme_str(), uri.authority()) else { return Err(expected()) };
    if authority.as_str().contains('@') || authority.host().contains('*') || uri.path().len() > 1 || uri.query().is_some() {
        return Err(expected());
    }
    let is_default_port = matches!((scheme, authority.port_u16()), ("http", Some(80)) | ("https", Some(443)));
    let host = if is_default_port { authority.host() } else { authority.as_str() };
    Ok(format!("{}://{}", scheme, host).to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::dev::ServiceResponse;
    use actix_web::http::{header, Method, StatusCode};
    use actix_web::test::{call_service, init_service, TestRequest};
    use actix_web::{web, App, HttpResponse};
    use clap::Parser;

    const OTHER: &str = "http://other";
    const LISTED: &str = "http://listed:4200";

    async fn call(args: &[&str], method: Method, origin: &str, uri: &str) -> ServiceResponse<impl actix_web::body::MessageBody + use<>> {
        let all_args = ["anttp", "--cors-allowed-origins", LISTED].iter().chain(args);
        let config = AntTpConfig::try_parse_from(all_args).unwrap();
        let app = init_service(App::new()
            .wrap(build_cors(&config))
            .default_service(web::to(|| async { HttpResponse::Ok().body("any") }))
        ).await;
        let mut request = TestRequest::default().method(method.clone()).uri(uri).insert_header((header::ORIGIN, origin));
        if method == Method::OPTIONS {
            request = request
                .insert_header((header::ACCESS_CONTROL_REQUEST_METHOD, "PUT"))
                .insert_header((header::ACCESS_CONTROL_REQUEST_HEADERS, "x-store-type"));
        }
        call_service(&app, request.to_request()).await
    }

    fn allowed_origin<B>(response: &ServiceResponse<B>) -> Option<&str> {
        response.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).map(|value| value.to_str().unwrap())
    }

    #[actix_web::test]
    async fn test_content_is_allowed_for_any_origin() {
        for uri in ["/", "/address/file.txt", "http://someapp/chunks", "http://someapp/anttp-0/chunks", "/mcp-0", "/static/file.txt", "http://api.com/", "http://v1.rest.api.evil/"] {
            for method in [Method::GET, Method::OPTIONS] {
                assert_eq!(allowed_origin(&call(&[], method, OTHER, uri).await), Some(OTHER), "{}", uri);
            }
        }
    }

    #[actix_web::test]
    async fn test_reserved_hosts_are_only_allowed_for_listed_origins() {
        for uri in ["http://v1.rest.api/chunks", "http://V1.Rest.Api:80/chunks", "http://v1.mcp.api/", "http://swagger.anttp/", "http://foo.api/"] {
            for method in [Method::GET, Method::OPTIONS] {
                assert_eq!(allowed_origin(&call(&[], method.clone(), OTHER, uri).await), None, "{}", uri);
                assert_eq!(allowed_origin(&call(&[], method, LISTED, uri).await), Some(LISTED), "{}", uri);
            }
        }
    }

    #[actix_web::test]
    async fn test_openapi_document_is_allowed_for_any_origin() {
        for method in [Method::GET, Method::OPTIONS] {
            assert_eq!(allowed_origin(&call(&[], method, OTHER, "http://v1.rest.api/api-docs/openapi.json").await), Some(OTHER));
        }
        assert_eq!(allowed_origin(&call(&[], Method::GET, OTHER, "http://swagger.anttp/api-docs/openapi.json").await), None);
        assert_eq!(allowed_origin(&call(&[], Method::GET, OTHER, "http://v1.rest.api/api-docs/openapi.json/x").await), None);
    }

    #[actix_web::test]
    async fn test_reserved_host_header_is_only_allowed_for_listed_origins() {
        let request = TestRequest::get().uri("/chunks").insert_header((header::HOST, "v1.rest.api")).insert_header((header::ORIGIN, OTHER));
        let config = AntTpConfig::try_parse_from(["anttp"]).unwrap();
        let app = init_service(App::new().wrap(build_cors(&config)).default_service(web::to(HttpResponse::Ok))).await;
        assert_eq!(allowed_origin(&call_service(&app, request.to_request()).await), None);
    }

    #[actix_web::test]
    async fn test_hosted_static_files_are_only_allowed_for_listed_origins() {
        let args = ["--static-file-directory", "/tmp"];
        assert_eq!(allowed_origin(&call(&args, Method::GET, OTHER, "/static/file.txt").await), None);
        assert_eq!(allowed_origin(&call(&args, Method::GET, OTHER, "/%73tatic/file.txt").await), None);
        assert_eq!(allowed_origin(&call(&args, Method::GET, LISTED, "/static/file.txt").await), Some(LISTED));
    }

    #[test]
    fn test_parse_origin() {
        assert_eq!(parse_origin("http://localhost:4200").unwrap(), "http://localhost:4200");
        assert_eq!(parse_origin(" HTTP://Example:80/ ").unwrap(), "http://example");
        assert_eq!(parse_origin("https://example:443").unwrap(), "https://example");
        assert_eq!(parse_origin("https://example:80").unwrap(), "https://example:80");
        assert_eq!(parse_origin("http://[::1]:80").unwrap(), "http://[::1]");
        let address = format!("http://{}", "a1".repeat(32));
        assert_eq!(parse_origin(&address).unwrap(), address);
        for invalid in ["", "*", "null", "example", "example:80", "http://*", "http://example/path", "http://example/?q", "http://user@example"] {
            assert!(parse_origin(invalid).is_err(), "{}", invalid);
        }
    }
}
