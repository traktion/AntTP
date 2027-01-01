//! Cross-origin requests, as browsers send them.
use reqwest::{Method, Response};
use crate::api;
use crate::archive::create_archive;
use crate::common::{send, str_field, Api};

/// The origin that the test server allows to use the API.
pub const LISTED_ORIGIN: &str = "http://listed:4200";
const OTHER_ORIGIN: &str = "http://other";
const CONTENT: &str = "0123456789abcdefghijklmnopqrstuvwxyz";

fn header<'a>(response: &'a Response, name: &str) -> Option<&'a str> {
    response.headers().get(name).map(|value| value.to_str().unwrap())
}

fn allowed_origin(response: &Response) -> Option<&str> {
    header(response, "access-control-allow-origin")
}

fn header_list(response: &Response, name: &str) -> Vec<String> {
    header(response, name).unwrap_or_default().split(',').map(|item| item.trim().to_lowercase()).collect()
}

async fn preflight(api: &Api, path: &str, origin: &str, method: &str, headers: &str, expected_status: u16) -> Response {
    send(api.request(Method::OPTIONS, path)
        .header("origin", origin)
        .header("access-control-request-method", method)
        .header("access-control-request-headers", headers), expected_status).await
}

#[tokio::test]
async fn suffix_range_is_preflighted_then_read_from_any_origin() {
    let api = api();
    let address = create_archive(&api, &[("data.txt", CONTENT)]).await;
    let path = format!("/{}/data.txt", address);

    let response = preflight(&api, &path, OTHER_ORIGIN, "GET", "range", 200).await;
    assert_eq!(allowed_origin(&response), Some(OTHER_ORIGIN));
    assert!(header_list(&response, "access-control-allow-methods").contains(&"get".to_string()));
    assert!(header_list(&response, "access-control-allow-headers").contains(&"range".to_string()));
    assert_eq!(header(&response, "access-control-max-age"), Some("3600"));

    let response = send(api.get(&path).header("origin", OTHER_ORIGIN).header("range", "bytes=-6"), 206).await;
    assert_eq!(allowed_origin(&response), Some(OTHER_ORIGIN));
    assert_eq!(header(&response, "access-control-allow-credentials"), None);
    let exposed = header_list(&response, "access-control-expose-headers");
    for name in ["content-range", "accept-ranges", "content-length", "etag", "x-data-signature", "x-data-signature-verified", "x-signer-identity", "x-signer-key-status"] {
        assert!(exposed.contains(&name.to_string()), "{} is not in {:?}", name, exposed);
    }
    assert_eq!(response.bytes().await.unwrap().as_ref(), &CONTENT.as_bytes()[CONTENT.len() - 6..]);
}

#[tokio::test]
async fn listing_not_modified_and_errors_can_be_read_from_any_origin() {
    let api = api();
    let address = create_archive(&api, &[("data.txt", CONTENT)]).await;
    let file = format!("/{}/data.txt", address);
    let get = |path: &str| api.get(path).header("origin", OTHER_ORIGIN);

    for (request, status) in [
        (get(&format!("/{}/", address)).header("accept", "application/json"), 200),
        (get(&file).header("if-none-match", format!("\"{}\"", address)), 304),
        (get(&file).header("range", "bytes=1000-"), 416),
        (get(&format!("/{}/missing.txt", address)), 404),
    ] {
        assert_eq!(allowed_origin(&send(request, status).await), Some(OTHER_ORIGIN), "{}", status);
    }
}

#[tokio::test]
async fn redirect_can_be_followed_from_any_origin() {
    let api = api();
    let address = create_archive(&api, &[("data.txt", CONTENT)]).await;
    let client = reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none()).build().unwrap();

    let response = send(client.get(api.url(&format!("/{}", address))).header("origin", OTHER_ORIGIN), 301).await;
    assert_eq!(allowed_origin(&response), Some(OTHER_ORIGIN));
}

/// Browsers cache content for a long time, so a response to a request with no `Origin` must not be
/// reused for a cross-origin one.
#[tokio::test]
async fn content_varies_by_origin() {
    let api = api();
    let address = create_archive(&api, &[("data.txt", CONTENT)]).await;

    let response = send(api.get(&format!("/{}/data.txt", address)), 200).await;
    assert_eq!(allowed_origin(&response), None);
    assert!(header_list(&response, "vary").contains(&"origin".to_string()));
}

#[tokio::test]
async fn api_is_not_shared_with_other_origins() {
    let api = api();
    for (path, method) in [("http://v1.rest.api/pointers", "POST"), ("http://v1.rest.api/archives/address/file", "DELETE"), ("http://v1.mcp.api/", "POST")] {
        let response = preflight(&api, path, OTHER_ORIGIN, method, "content-type,x-store-type", 400).await;
        assert_eq!(allowed_origin(&response), None, "{}", path);
    }
    let response = send(api.get("http://v1.rest.api/commands").header("origin", OTHER_ORIGIN), 200).await;
    assert_eq!(allowed_origin(&response), None);
}

#[tokio::test]
async fn api_can_be_used_from_listed_origin() {
    let api = api();
    for (path, method) in [("http://v1.rest.api/pointers", "POST"), ("http://v1.rest.api/archives/address/file", "DELETE"), ("http://v1.mcp.api/", "POST")] {
        let response = preflight(&api, path, LISTED_ORIGIN, method, "content-type,x-store-type", 200).await;
        assert_eq!(allowed_origin(&response), Some(LISTED_ORIGIN), "{}", path);
        assert!(header_list(&response, "access-control-allow-methods").contains(&method.to_lowercase()));
        assert!(header_list(&response, "access-control-allow-headers").contains(&"x-store-type".to_string()));
    }

    let request = api.post("http://v1.rest.api/binary/public_data").header("origin", LISTED_ORIGIN).body(CONTENT);
    let response = send(request, 201).await;
    assert_eq!(allowed_origin(&response), Some(LISTED_ORIGIN));
    let created: serde_json::Value = response.json().await.unwrap();
    assert!(!str_field(&created, "address").is_empty());

    let response = send(api.post("http://v1.rest.api/pointers").header("origin", LISTED_ORIGIN).json("not a pointer"), 400).await;
    assert_eq!(allowed_origin(&response), Some(LISTED_ORIGIN));
}
