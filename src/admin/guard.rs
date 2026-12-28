//! Refuses requests to the admin API that don't come from the user's own programs.

use actix_web::body::{EitherBody, MessageBody};
use actix_web::dev::{RequestHead, ServiceRequest, ServiceResponse};
use actix_web::http::{header, StatusCode};
use actix_web::middleware::Next;
use actix_web::web::Data;
use actix_web::HttpResponse;
use serde_json::json;

/// What a request needs to be accepted, as `Authorization: Bearer <token>`. It is new at each start.
pub struct AdminToken(String);

impl AdminToken {
    pub fn new() -> Self {
        Self(hex::encode(rand::random::<[u8; 32]>()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn is(&self, token: &str) -> bool {
        // hashes are compared in constant time, so the time taken doesn't give the token away
        blake3::hash(self.0.as_bytes()) == blake3::hash(token.as_bytes())
    }
}

/// Whether a `Host` is this computer. Any other name could be a website's, which leads here so that its
/// pages can send requests as if to themselves (DNS rebinding).
fn is_loopback_host(host: &str) -> bool {
    let name = match host.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or_default(),
        None => host.split(':').next().unwrap_or_default(),
    };
    name.eq_ignore_ascii_case("localhost") || name.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Why a request is refused, if it is.
fn refusal(request: &RequestHead, token: &AdminToken) -> Option<(StatusCode, &'static str)> {
    if request.headers.contains_key(header::ORIGIN) {
        return Some((StatusCode::FORBIDDEN, "web pages can't use the admin API"));
    }
    let host = request.headers.get(header::HOST).and_then(|host| host.to_str().ok());
    // a request sent as if to a proxy has a host in its target too
    let hosts = host.into_iter().chain(request.uri.authority().map(|authority| authority.as_str()));
    if host.is_none() || !hosts.into_iter().all(is_loopback_host) {
        return Some((StatusCode::FORBIDDEN, "the admin API is only served on localhost"));
    }
    let sent = request.headers.get(header::AUTHORIZATION).and_then(|value| value.to_str().ok()).and_then(|value| value.strip_prefix("Bearer "));
    if !sent.is_some_and(|sent| token.is(sent)) {
        return Some((StatusCode::UNAUTHORIZED, "the admin token is missing or wrong. It changes each time AntTP starts"));
    }
    None
}

/// Middleware that only passes on requests with the token, which no web page can have sent.
pub async fn check<B: MessageBody>(token: Data<AdminToken>, request: ServiceRequest, next: Next<B>) -> Result<ServiceResponse<EitherBody<B>>, actix_web::Error> {
    match refusal(request.head(), &token) {
        None => Ok(next.call(request).await?.map_into_left_body()),
        Some((status, reason)) => {
            log::warn!("refused {} {} on the admin port: {}", request.method(), request.path(), reason);
            Ok(request.into_response(HttpResponse::build(status).json(json!({ "error": reason }))).map_into_right_body())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::test::TestRequest;

    fn status(token: &AdminToken, uri: &str, headers: &[(&'static str, String)]) -> u16 {
        let mut request = TestRequest::get().uri(uri);
        for (name, value) in headers {
            request = request.append_header((*name, value.as_str()));
        }
        refusal(request.to_request().head(), token).map_or(200, |(status, _)| status.as_u16())
    }

    #[test]
    fn test_token_is_needed_and_new_each_time() {
        let token = AdminToken::new();
        assert_eq!(token.as_str().len(), 64);
        let host = ("host", "127.0.0.1:18886".to_string());
        let bearer = |value: &str| vec![host.clone(), ("authorization", format!("Bearer {}", value))];
        assert_eq!(status(&token, "/apps", &bearer(token.as_str())), 200);
        assert_eq!(status(&token, "/apps", &[host.clone()]), 401);
        assert_eq!(status(&token, "/apps", &[host.clone(), ("authorization", token.as_str().to_string())]), 401);
        for wrong in ["", &token.as_str()[1..], &format!("{}0", token.as_str()), AdminToken::new().as_str()] {
            assert_eq!(status(&token, "/apps", &bearer(wrong)), 401, "{}", wrong);
        }
    }

    #[test]
    fn test_web_pages_are_refused_even_with_the_token() {
        let token = AdminToken::new();
        let with = |name: &'static str, value: &str| {
            let mut headers = vec![("authorization", format!("Bearer {}", token.as_str())), (name, value.to_string())];
            if name != "host" { headers.push(("host", "localhost".to_string())); }
            headers
        };
        for origin in ["http://my-app", "anttp://my-app", "null", "http://localhost:18886"] {
            assert_eq!(status(&token, "/apps", &with("origin", origin)), 403, "{}", origin);
        }
        for host in ["my-app", "my-app:18886", "localhost.my-app", "my-app.localhost", "127.0.0.1.my-app", "192.168.1.2:18886", "0.0.0.0", "[::2]:18886", ""] {
            assert_eq!(status(&token, "/apps", &with("host", host)), 403, "{}", host);
        }
        for host in ["localhost:18886", "LOCALHOST", "127.0.0.1:18886", "[::1]:18886"] {
            assert_eq!(status(&token, "/apps", &with("host", host)), 200, "{}", host);
        }
        assert_eq!(status(&token, "http://my-app/apps", &with("host", "localhost")), 403);
        assert_eq!(status(&token, "/apps", &[("authorization", format!("Bearer {}", token.as_str()))]), 403, "no host");
    }
}
