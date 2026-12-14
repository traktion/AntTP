//! Cross-origin access (CORS) for browser apps.
//!
//! Content is public data with no logins, so pages from any origin may read it. The API and MCP
//! can spend from the wallet and use the personal key, and `/static` holds local files, so only
//! their own origin and those in `--cors-allowed-origins` may read them.
//!
//! This only tells browsers what other origins may read or send. It does not stop same-origin
//! apps, or requests that need no preflight, from calling the API.

use actix_cors::Cors;
use actix_web::dev::Url;
use actix_web::http::Uri;
use crate::config::anttp_config::AntTpConfig;

/// Paths, along with everything below them, that other origins may only use if they are listed.
const API_PATHS: [&str; 2] = ["/anttp-0", "/mcp-0"];
/// As above, while a local directory is hosted there. Otherwise, it is a name like any other.
const STATIC_PATH: &str = "/static";
/// Response headers that cross-origin apps may read, besides those that browsers always allow.
const EXPOSED_HEADERS: [&str; 7] = [
    "accept-ranges", "content-length", "content-range", "etag", "mcp-session-id",
    "x-data-signature", "x-data-signature-verified",
];
/// How long browsers may remember a preflight response, in seconds.
const PREFLIGHT_MAX_AGE: usize = 3600;

pub fn build_cors(ant_tp_config: &AntTpConfig) -> Cors {
    let allowed_origins = ant_tp_config.cors_allowed_origins.clone();
    let is_static_hosted = !ant_tp_config.static_file_directory.is_empty();
    Cors::default()
        .allowed_origin_fn(move |origin, request| {
            is_content(&request.uri, is_static_hosted)
                || allowed_origins.iter().any(|allowed| allowed.as_bytes() == origin.as_bytes())
        })
        .allow_any_method()
        .allow_any_header()
        .expose_headers(EXPOSED_HEADERS)
        .max_age(PREFLIGHT_MAX_AGE)
        // requests from other origins still run, but without CORS headers
        .block_on_origin_mismatch(false)
}

/// Whether a URI is for content, rather than the API or local files.
fn is_content(uri: &Uri, is_static_hosted: bool) -> bool {
    // decoded as the router does, so that an encoded API path can't pass as content
    let url = Url::new(uri.clone());
    let path = url.path();
    let is_in = |base: &str| path.strip_prefix(base).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
    !API_PATHS.iter().any(|base| is_in(base)) && !(is_static_hosted && is_in(STATIC_PATH))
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

    async fn call(args: &[&str], method: Method, origin: &str, path: &str) -> ServiceResponse<impl actix_web::body::MessageBody + use<>> {
        let all_args = ["anttp", "--cors-allowed-origins", LISTED].iter().chain(args);
        let config = AntTpConfig::try_parse_from(all_args).unwrap();
        let app = init_service(App::new()
            .wrap(build_cors(&config))
            .route("/anttp-0/chunk", web::to(|| async { HttpResponse::Ok().body("api") }))
            .default_service(web::to(|| async { HttpResponse::NotFound().body("content") }))
        ).await;
        let mut request = TestRequest::default().method(method.clone()).uri(path).insert_header((header::ORIGIN, origin));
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
        for path in ["/", "/address/file.txt", "/address/anttp-0/chunk", "/anttp-01", "/static/file.txt"] {
            for method in [Method::GET, Method::OPTIONS] {
                assert_eq!(allowed_origin(&call(&[], method, OTHER, path).await), Some(OTHER), "{}", path);
            }
        }
    }

    #[actix_web::test]
    async fn test_api_is_only_allowed_for_listed_origins() {
        for path in ["/anttp-0/chunk", "/%61nttp-0/chunk", "/anttp%2D0/chunk", "http://host/anttp-0/chunk", "/anttp-0", "/mcp-0", "/mcp-0/"] {
            for method in [Method::GET, Method::OPTIONS] {
                assert_eq!(allowed_origin(&call(&[], method.clone(), OTHER, path).await), None, "{}", path);
                assert_eq!(allowed_origin(&call(&[], method, LISTED, path).await), Some(LISTED), "{}", path);
            }
        }
    }

    #[actix_web::test]
    async fn test_encoded_api_path_reaches_the_api() {
        // if this changes, is_content no longer needs to decode the path
        assert_eq!(call(&[], Method::GET, OTHER, "/%61nttp-0/chunk").await.status(), StatusCode::OK);
    }

    #[actix_web::test]
    async fn test_hosted_static_files_are_only_allowed_for_listed_origins() {
        let args = ["--static-file-directory", "/tmp"];
        assert_eq!(allowed_origin(&call(&args, Method::GET, OTHER, "/static/file.txt").await), None);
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
