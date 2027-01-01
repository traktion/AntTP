//! Refuses REST API requests from apps that the user hasn't allowed (`--app-permissions`).
//!
//! CORS alone can't do this: browsers send some writes (e.g. multipart uploads) without asking first,
//! and other clients don't use it. So each request is checked here, before CORS is applied and before
//! its body is read. A refusal has no CORS headers, so an app sees it as a failed request, whether its
//! preflight or the request itself was refused. It can then ask for its state at [`PERMISSIONS_PATH`].

use actix_web::body::{EitherBody, MessageBody};
use actix_web::dev::{RequestHead, ServiceRequest, ServiceResponse, Url};
use actix_web::http::header::{self, HeaderMap};
use actix_web::http::Method;
use actix_web::middleware::Next;
use actix_web::web::Data;
use actix_web::HttpResponse;
use log::info;
use serde_json::json;
use crate::reserved_host::{self, ReservedHost};
use crate::admin::permission::{App, OriginError, Permissions, AppState};

/// Where an app can find out whether it may write.
pub const PERMISSIONS_PATH: &str = "/permissions";
/// The first part of the paths that can't be read without permission, as they show the writes of other apps.
const PRIVATE_PATHS: [&str; 2] = ["commands", "queues"];

/// The app that sent a request. Fails for an origin that can't be allowed, e.g. `null`.
pub fn app_of(headers: &HeaderMap) -> Result<App, OriginError> {
    let mut origins = headers.get_all(header::ORIGIN);
    match (origins.next(), origins.next()) {
        (None, _) => Ok(App::without_origin()),
        (Some(origin), None) => origin.to_str().unwrap_or_default().parse(),
        // browsers only send one
        (Some(_), Some(_)) => "".parse(),
    }
}

/// Whether a request needs permission: every REST API request does, except to read public data. A
/// preflight needs what the request it asks for does. `CONNECT` doesn't: it only opens a tunnel to AntTP's
/// own HTTPS listener, where each request in it is checked.
fn needs_permission(request: &RequestHead) -> bool {
    if request.method == Method::CONNECT || reserved_host::of_request(request) != Some(ReservedHost::RestApi) {
        return false;
    }
    let requested_method = request.headers.get(header::ACCESS_CONTROL_REQUEST_METHOD).filter(|_| request.method == Method::OPTIONS);
    let is_read = match requested_method {
        Some(method) => matches!(method.as_bytes(), b"GET" | b"HEAD"),
        None => matches!(request.method, Method::GET | Method::HEAD),
    };
    // decoded as the router does, so that an encoded path can't pass as another one
    let url = Url::new(request.uri.clone());
    let first_part = url.path().trim_start_matches('/').split('/').next().unwrap_or_default();
    !is_read || PRIVATE_PATHS.contains(&first_part)
}

/// Middleware that only passes on the requests of apps that are allowed.
pub async fn check<B: MessageBody>(
    permissions: Data<Permissions>,
    request: ServiceRequest,
    next: Next<B>,
) -> Result<ServiceResponse<EitherBody<B>>, actix_web::Error> {
    if !needs_permission(request.head()) {
        return Ok(next.call(request).await?.map_into_left_body());
    }
    let app = app_of(request.headers());
    let state = match &app {
        Ok(app) => permissions.state(app),
        Err(_) => AppState::Blocked,
    };
    if state == AppState::Allowed {
        return Ok(next.call(request).await?.map_into_left_body());
    }
    let error = match &app {
        Ok(app) => format!("[{0}] is not allowed to use this API. To allow it, run: anttp apps allow {0}{1}", app.origin(),
            // it can only be allowed for a limited time
            if app.is_shared() { " --expires-in 3600" } else { "" }),
        Err(e) => format!("{}, so it can't be allowed to use this API", e),
    };
    info!("refused {} {}, as it is {:?}: {}", request.method(), request.path(), state, error);
    // only clients other than browsers can read this
    let response = HttpResponse::Forbidden()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .json(json!({ "error": error }));
    Ok(request.into_response(response).map_into_right_body())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;
    use actix_web::http::StatusCode;
    use actix_web::middleware::from_fn;
    use actix_web::test::{call_service, init_service, read_body_json, TestRequest};
    use actix_web::{web, App as WebApp};
    use clap::Parser;
    use crate::config::anttp_config::AntTpConfig;
    use crate::controller::permission_controller;
    use crate::cors::build_cors;

    const APP: &str = "http://my-app";
    const API: &str = "http://v1.rest.api";

    struct Server {
        permissions: Data<Permissions>,
        /// How many requests reached a handler.
        handled: Arc<AtomicUsize>,
        _directory: tempfile::TempDir,
    }

    impl Server {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let permissions = Permissions::open(directory.path().join("permissions.json")).unwrap();
            Self { permissions: Data::new(permissions), handled: Default::default(), _directory: directory }
        }

        /// The status of the response, the origin that may read it, and whether the request was handled.
        async fn call(&self, request: TestRequest) -> (StatusCode, Option<String>, bool) {
            let handled = self.handled.clone();
            let config = AntTpConfig::try_parse_from(["anttp", "--app-permissions", "--cors-allowed-origins", "http://listed"]).unwrap();
            let app = init_service(WebApp::new()
                .wrap(build_cors(&config))
                .wrap(from_fn(check))
                .app_data(self.permissions.clone())
                .default_service(web::to(move || {
                    handled.fetch_add(1, Ordering::SeqCst);
                    async { HttpResponse::Ok().body("handled") }
                }))).await;
            let before = self.handled.load(Ordering::SeqCst);
            let response = call_service(&app, request.to_request()).await;
            let allowed_origin = response.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).map(|value| value.to_str().unwrap().to_string());
            (response.status(), allowed_origin, self.handled.load(Ordering::SeqCst) > before)
        }

        async fn is_handled(&self, method: Method, origin: Option<&str>, url: &str) -> bool {
            let mut request = TestRequest::default().method(method).uri(url);
            if let Some(origin) = origin {
                request = request.insert_header((header::ORIGIN, origin));
            }
            let (status, _, is_handled) = self.call(request).await;
            assert_eq!(status, if is_handled { StatusCode::OK } else { StatusCode::FORBIDDEN }, "{} {:?}", url, origin);
            is_handled
        }

        async fn can_write(&self, origin: &str) -> bool {
            self.is_handled(Method::POST, Some(origin), &format!("{}/multipart/archives", API)).await
        }
    }

    fn preflight(origin: &str, method: &str, path: &str) -> TestRequest {
        TestRequest::default().method(Method::OPTIONS).uri(&format!("{}{}", API, path))
            .insert_header((header::ORIGIN, origin.to_string()))
            .insert_header((header::ACCESS_CONTROL_REQUEST_METHOD, method.to_string()))
            .insert_header((header::ACCESS_CONTROL_REQUEST_HEADERS, "x-store-type"))
    }

    #[actix_web::test]
    async fn test_app_can_write_once_it_is_allowed() {
        let server = Server::new();
        let write = || TestRequest::post().uri("http://v1.rest.api/pointers").insert_header((header::ORIGIN, APP));
        // with and without a preflight
        assert_eq!(server.call(preflight(APP, "POST", "/pointers")).await, (StatusCode::FORBIDDEN, None, false));
        assert_eq!(server.call(write()).await, (StatusCode::FORBIDDEN, None, false));

        server.permissions.allow(APP.parse().unwrap(), Some(hex::encode([1; 32])), None).unwrap();
        assert_eq!(server.call(preflight(APP, "POST", "/pointers")).await, (StatusCode::OK, Some(APP.to_string()), false));
        assert_eq!(server.call(write()).await, (StatusCode::OK, Some(APP.to_string()), true));
        // the same app, and it is given the origin that it sent
        let other_form = "anttp://my-app";
        assert_eq!(server.call(preflight(other_form, "PUT", "/pointers/1")).await.1.as_deref(), Some(other_form));
        assert!(server.can_write(other_form).await);

        server.permissions.block(APP.parse().unwrap()).unwrap();
        assert!(!server.can_write(APP).await);
        assert!(!server.can_write(other_form).await);
    }

    #[actix_web::test]
    async fn test_permission_ends_with_its_time_limit_or_content() {
        let server = Server::new();
        server.permissions.allow(APP.parse().unwrap(), None, Some(Duration::from_millis(200))).unwrap();
        assert!(server.can_write(APP).await);
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(!server.can_write(APP).await);

        server.permissions.allow(APP.parse().unwrap(), Some(hex::encode([1; 32])), None).unwrap();
        assert!(server.can_write(APP).await);
        for byte in [2, 1] {
            server.permissions.content_served("my-app", &hex::encode([byte; 32]));
            assert!(!server.can_write(APP).await);
        }
    }

    #[actix_web::test]
    async fn test_origins_that_cannot_be_allowed() {
        let server = Server::new();
        server.permissions.allow(APP.parse().unwrap(), Some(hex::encode([1; 32])), None).unwrap();
        server.permissions.allow(App::without_origin(), None, None).unwrap();
        // listed for CORS only, which doesn't allow writes
        for origin in ["null", "https://my-app", "", "none", "http://listed", "http://my-app.other"] {
            assert!(!server.can_write(origin).await, "{}", origin);
        }
        let two = TestRequest::post().uri("http://v1.rest.api/pointers").append_header((header::ORIGIN, APP)).append_header((header::ORIGIN, APP));
        assert!(!server.call(two).await.2);
    }

    #[actix_web::test]
    async fn test_clients_without_an_origin_have_their_own_permission() {
        let server = Server::new();
        let write = || server.is_handled(Method::POST, None, "http://v1.rest.api/crypto/sign");
        assert!(!write().await);
        server.permissions.allow(App::without_origin(), None, None).unwrap();
        assert!(write().await);
        assert!(!server.can_write(APP).await);
    }

    #[actix_web::test]
    async fn test_only_public_data_can_be_read_without_permission() {
        let server = Server::new();
        for path in ["/pointers/a", "/binary/chunks/a", "/api-docs/openapi.json", "/permissions", "/resolve/commands", "/pnr/queues/commands"] {
            assert!(server.is_handled(Method::GET, Some(APP), &format!("{}{}", API, path)).await, "{}", path);
            let (status, allowed_origin, _) = server.call(preflight(APP, "GET", path)).await;
            assert_eq!((status, allowed_origin.as_deref()), (StatusCode::OK, Some(APP)), "{}", path);
        }
        for path in ["/commands", "/commands/1", "/commands?limit=1", "/queues", "/%63ommands", "//commands"] {
            assert!(!server.is_handled(Method::GET, Some(APP), &format!("{}{}", API, path)).await, "{}", path);
            assert_eq!(server.call(preflight(APP, "GET", path)).await.0, StatusCode::FORBIDDEN, "{}", path);
        }
        for method in [Method::POST, Method::PUT, Method::PATCH, Method::DELETE, Method::OPTIONS] {
            for path in ["/pointers/a", "/permissions", "/api-docs/openapi.json"] {
                assert!(!server.is_handled(method.clone(), Some(APP), &format!("{}{}", API, path)).await, "{} {}", method, path);
            }
        }
    }

    #[actix_web::test]
    async fn test_api_is_found_by_its_host_header_too() {
        let server = Server::new();
        let request = TestRequest::post().uri("/pointers").insert_header((header::HOST, "v1.rest.api")).insert_header((header::ORIGIN, APP));
        assert_eq!(server.call(request).await, (StatusCode::FORBIDDEN, None, false));
    }

    #[actix_web::test]
    async fn test_other_hosts_are_not_affected() {
        let server = Server::new();
        for (url, origin, allowed_origin) in [
            ("http://my-app/commands", APP, Some(APP)),
            ("http://v1.mcp.api/", APP, None),
            ("http://v1.mcp.api/", "http://listed", Some("http://listed")),
        ] {
            let request = TestRequest::post().uri(url).insert_header((header::ORIGIN, origin));
            assert_eq!(server.call(request).await, (StatusCode::OK, allowed_origin.map(str::to_string), true), "{} {}", url, origin);
        }
    }

    #[actix_web::test]
    async fn test_app_can_get_its_own_state() {
        let server = Server::new();
        let app = init_service(WebApp::new().app_data(server.permissions.clone())
            .route(PERMISSIONS_PATH, web::get().to(permission_controller::get_permissions))).await;
        let get = async |origin: Option<&'static str>| -> serde_json::Value {
            let mut request = TestRequest::get().uri(PERMISSIONS_PATH);
            if let Some(origin) = origin {
                request = request.insert_header((header::ORIGIN, origin));
            }
            let response = call_service(&app, request.to_request()).await;
            assert_eq!(response.headers().get(header::CACHE_CONTROL).unwrap(), "no-store");
            read_body_json(response).await
        };
        assert_eq!(get(Some(APP)).await, json!({ "origin": "anttp://my-app", "state": "undecided" }));
        assert_eq!(get(None).await, json!({ "origin": "none", "state": "undecided" }));
        assert_eq!(get(Some("null")).await, json!({ "origin": "null", "state": "blocked" }));
        server.permissions.allow(APP.parse().unwrap(), Some(hex::encode([1; 32])), None).unwrap();
        assert_eq!(get(Some(APP)).await["state"], "allowed");
        server.permissions.block(APP.parse().unwrap()).unwrap();
        assert_eq!(get(Some(APP)).await["state"], "blocked");
    }

    #[actix_web::test]
    async fn test_tunnel_to_the_api_needs_no_permission() {
        let server = Server::new();
        let request = TestRequest::default().method(Method::CONNECT).uri("v1.rest.api:443");
        assert_eq!(server.call(request).await, (StatusCode::OK, None, true));
    }
}
