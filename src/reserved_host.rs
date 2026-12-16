//! Hosts that AntTP keeps for its own services.
//!
//! Every name under the `api` and `anttp` top level domains belongs to AntTP. They are routed to
//! AntTP's services before any bookmark or name lookup, and unknown ones are not found, so they
//! can never be used to serve content. Browsers send all traffic through AntTP, so these hosts
//! never reach the live web.
//!
//! The API has its own host, rather than a path on every host, so that calls from apps are always
//! cross-origin: browsers then apply CORS and send `Origin`, and content can't be served with the
//! API's origin.

use actix_web::body::MessageBody;
use actix_web::dev::{RequestHead, ServiceRequest, ServiceResponse};
use actix_web::middleware::Next;
use actix_web::guard::{Guard, GuardContext};
use actix_web::http::header;
use actix_web::http::header::ContentType;
use actix_web::HttpResponse;

/// Host of the REST API.
pub const REST_API_HOST: &str = "v1.rest.api";
/// Host of the MCP tools.
pub const MCP_API_HOST: &str = "v1.mcp.api";
/// Host of the Swagger UI. It is an HTML app, so it must not share an origin with the API.
pub const SWAGGER_HOST: &str = "swagger.anttp";
/// Where the Swagger UI loads the OpenAPI document from. It must be `http://`, even when the page is
/// `anttp://`: Swagger UI only resolves the `$ref`s of an OpenAPI 3.1 document loaded over http(s),
/// and shows every referenced schema as `"string"` otherwise (see chromium-anttp#6).
pub const OPENAPI_URL: &str = "http://v1.rest.api/api-docs/openapi.json";
/// Path of the OpenAPI document on the REST API host.
pub const OPENAPI_PATH: &str = "/api-docs/openapi.json";
/// Top level domains that belong to AntTP.
const RESERVED_TLDS: [&str; 2] = ["api", "anttp"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReservedHost {
    RestApi,
    McpApi,
    Swagger,
    /// A reserved name with no service, which is not found.
    Unknown,
}

/// Whether a name is under a reserved top level domain, e.g. `foo.api`, `anttp`.
pub fn is_reserved_name(name: &str) -> bool {
    let name = name.trim_end_matches('.').to_ascii_lowercase();
    let tld = name.rsplit('.').next().unwrap_or_default();
    RESERVED_TLDS.contains(&tld)
}

/// The reserved host that a `Host` value (which may include a port) is for, if any.
pub fn classify(host: &str) -> Option<ReservedHost> {
    // IP addresses (including IPv6, e.g. [::1]:80) are never reserved
    if host.starts_with('[') {
        return None;
    }
    let name = host.split(':').next().unwrap_or_default().trim_end_matches('.').to_ascii_lowercase();
    if !is_reserved_name(&name) {
        return None;
    }
    Some(match name.as_str() {
        REST_API_HOST => ReservedHost::RestApi,
        MCP_API_HOST => ReservedHost::McpApi,
        SWAGGER_HOST => ReservedHost::Swagger,
        _ => ReservedHost::Unknown,
    })
}

/// The reserved host that a request is for, if any.
///
/// Only the request target (which proxy requests carry in full) and the `Host` header are used.
/// Headers like `Forwarded` or `X-Forwarded-Host` are ignored, as an app could set them on a
/// same-origin request to reach the API as its own origin.
pub fn of_request(head: &RequestHead) -> Option<ReservedHost> {
    // the host alone, so that user info (e.g. `u:p@v1.rest.api`) can't hide a reserved name
    let host = match head.uri.authority() {
        Some(authority) => Some(authority.host()),
        None => head.headers.get(header::HOST).and_then(|value| value.to_str().ok()),
    };
    host.and_then(classify)
}

/// Matches requests for one reserved host.
pub struct HostGuard(pub ReservedHost);

impl Guard for HostGuard {
    fn check(&self, ctx: &GuardContext<'_>) -> bool {
        of_request(ctx.head()) == Some(self.0)
    }
}

/// Matches requests for any reserved host.
pub struct AnyReservedGuard;

impl Guard for AnyReservedGuard {
    fn check(&self, ctx: &GuardContext<'_>) -> bool {
        of_request(ctx.head()).is_some()
    }
}

/// Adds `X-Content-Type-Options: nosniff` to responses from reserved hosts, so that browsers never
/// treat an API response as another type (e.g. data uploaded by an app as HTML or a script).
///
/// Content is left alone: its type is guessed from the file extension (`text/html` if there is
/// none), and sites load scripts and stylesheets by address, which `nosniff` would block.
pub async fn add_nosniff(request: ServiceRequest, next: Next<impl MessageBody>) -> Result<ServiceResponse<impl MessageBody>, actix_web::Error> {
    let is_reserved = of_request(request.head()).is_some();
    let mut response = next.call(request).await?;
    if is_reserved {
        response.headers_mut().insert(header::X_CONTENT_TYPE_OPTIONS, header::HeaderValue::from_static("nosniff"));
    }
    Ok(response)
}

/// Response for anything on a reserved host that has no route.
pub async fn not_found() -> HttpResponse {
    HttpResponse::NotFound().insert_header(ContentType::json()).body(r#"{"error":"Not found"}"#)
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::http::StatusCode;
    use actix_web::test::{call_service, init_service, TestRequest};
    use actix_web::{web, App};

    #[test]
    fn test_classify_known_hosts() {
        assert_eq!(classify("v1.rest.api"), Some(ReservedHost::RestApi));
        assert_eq!(classify("v1.mcp.api"), Some(ReservedHost::McpApi));
        assert_eq!(classify("swagger.anttp"), Some(ReservedHost::Swagger));
    }

    #[test]
    fn test_classify_ignores_case_port_and_trailing_dot() {
        for host in ["V1.Rest.API", "v1.rest.api:80", "v1.rest.api.", "V1.REST.API.:18888"] {
            assert_eq!(classify(host), Some(ReservedHost::RestApi), "{}", host);
        }
    }

    #[test]
    fn test_classify_unknown_reserved_hosts() {
        for host in ["api", "anttp", "rest.api", "v2.rest.api", "foo.api", "x.y.anttp", "anttp.api", "foo.anttp:443"] {
            assert_eq!(classify(host), Some(ReservedHost::Unknown), "{}", host);
        }
    }

    #[test]
    fn test_classify_other_hosts() {
        for host in ["", "v1.rest.api.evil.com", "myapi", "api.com", "anttp.net", "apiapi", "127.0.0.1:18888", "[::1]:18888", "localhost"] {
            assert_eq!(classify(host), None, "{}", host);
        }
    }

    async fn call(request: TestRequest) -> (StatusCode, String) {
        let app = init_service(App::new()
            .service(web::scope("").guard(HostGuard(ReservedHost::RestApi))
                .route("/chunk", web::get().to(|| async { "api" }))
                .default_service(web::to(not_found)))
            .service(web::scope("").guard(AnyReservedGuard).default_service(web::to(not_found)))
            .default_service(web::to(|| async { "content" }))
        ).await;
        let response = call_service(&app, request.to_request()).await;
        let status = response.status();
        (status, String::from_utf8(actix_web::test::read_body(response).await.to_vec()).unwrap())
    }

    #[actix_web::test]
    async fn test_guard_routes_by_host_header_and_proxy_target() {
        assert_eq!(call(TestRequest::get().uri("/chunk").insert_header((header::HOST, "v1.rest.api"))).await.1, "api");
        assert_eq!(call(TestRequest::get().uri("http://v1.rest.api/chunk")).await.1, "api");
        // the request target wins over the Host header, as for proxy requests
        assert_eq!(call(TestRequest::get().uri("http://someapp/chunk").insert_header((header::HOST, "v1.rest.api"))).await.1, "content");
    }

    #[actix_web::test]
    async fn test_reserved_hosts_never_fall_through_to_content() {
        for uri in ["http://v1.rest.api/missing", "http://v1.rest.api/", "http://foo.api/chunk", "http://x.anttp/"] {
            assert_eq!(call(TestRequest::get().uri(uri)).await, (StatusCode::NOT_FOUND, r#"{"error":"Not found"}"#.to_string()), "{}", uri);
        }
    }

    #[actix_web::test]
    async fn test_user_info_does_not_hide_a_reserved_host() {
        assert_eq!(call(TestRequest::get().uri("http://u:p@v1.rest.api/chunk")).await.1, "api");
        assert_eq!(call(TestRequest::get().uri("http://u:p@foo.api/")).await.0, StatusCode::NOT_FOUND);
    }

    #[actix_web::test]
    async fn test_nosniff_is_only_added_for_reserved_hosts() {
        let app = init_service(App::new()
            .wrap(actix_web::middleware::from_fn(add_nosniff))
            .default_service(web::to(|| async { "any" }))
        ).await;
        let nosniff = |uri: &'static str| TestRequest::get().uri(uri).to_request();
        for (uri, expected) in [("http://v1.rest.api/chunk", true), ("http://foo.anttp/", true), ("http://someapp/script", false), ("/address", false)] {
            let response = call_service(&app, nosniff(uri)).await;
            assert_eq!(response.headers().contains_key(header::X_CONTENT_TYPE_OPTIONS), expected, "{}", uri);
        }
    }

    #[actix_web::test]
    async fn test_forwarded_host_headers_are_ignored() {
        let request = TestRequest::get().uri("http://someapp/chunk")
            .insert_header(("x-forwarded-host", "v1.rest.api"))
            .insert_header((header::FORWARDED, "host=v1.rest.api"));
        assert_eq!(call(request).await.1, "content");
    }
}
