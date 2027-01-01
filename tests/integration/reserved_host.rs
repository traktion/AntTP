//! AntTP's own hosts (`*.api`, `*.anttp`), which are never looked up as names.
use crate::api;
use crate::archive::create_archive;
use crate::common::{send, send_json};

fn nosniff(response: &reqwest::Response) -> Option<&str> {
    response.headers().get("x-content-type-options").map(|value| value.to_str().unwrap())
}

#[tokio::test]
async fn unknown_reserved_hosts_are_not_found() {
    let api = api();
    for url in ["http://foo.api/commands", "http://v2.rest.api/commands", "http://rest.api/", "http://x.anttp/", "http://anttp/"] {
        let response = send(api.get(url), 404).await;
        assert_eq!(response.headers()["content-type"], "application/json", "{}", url);
    }
}

#[tokio::test]
async fn unknown_api_paths_are_not_found_rather_than_content() {
    let api = api();
    let address = create_archive(&api, &[("data.txt", "data")]).await;
    // this path is content on any other host
    send(api.get(&format!("http://v1.rest.api/{}/data.txt", address)), 404).await;
    send(api.get("http://v1.rest.api/"), 404).await;
}

#[tokio::test]
async fn api_is_not_served_on_old_paths_or_on_anttp_own_address() {
    let api = api();
    for path in ["/anttp-0/commands", "/commands"] {
        let response = api.get(path).send().await.unwrap();
        let body = response.text().await.unwrap();
        assert!(serde_json::from_str::<serde_json::Value>(&body).map_or(true, |body| body.get("items").is_none()), "{} returned the command list", path);
    }
    // singular collection paths have no aliases or redirects
    let address = create_archive(&api, &[("data.txt", "data")]).await;
    for url in [
        format!("http://v1.rest.api/chunk/{}", address),
        format!("http://v1.rest.api/binary/chunk/{}", address),
        format!("http://v1.rest.api/pointer/{}", address),
        format!("http://v1.rest.api/archive/{}", address),
        format!("http://v1.rest.api/archive/{}/data.txt", address),
        "http://v1.rest.api/identity".to_string(),
        format!("http://v1.rest.api/identity/{}", address),
        "http://v1.rest.api/command".to_string(),
        "http://v1.rest.api/command/1".to_string(),
        "http://v1.rest.api/queue".to_string(),
    ] {
        send(api.get(&url), 404).await;
    }
    for url in [
        "http://v1.rest.api/chunk",
        "http://v1.rest.api/binary/chunk",
        "http://v1.rest.api/pointer",
        "http://v1.rest.api/identity",
        "http://v1.rest.api/multipart/archive",
    ] {
        send(api.post(url), 404).await;
    }
}

#[tokio::test]
async fn only_reserved_host_responses_are_nosniff() {
    let api = api();
    let address = create_archive(&api, &[("data.txt", "data")]).await;
    for url in [
        "http://v1.rest.api/commands".to_string(),
        format!("http://v1.rest.api/archives/{}", address),
        "http://foo.api/".to_string(),
        "http://swagger.anttp/".to_string(),
    ] {
        let response = api.get(&url).send().await.unwrap();
        assert_eq!(nosniff(&response), Some("nosniff"), "{}", url);
    }
    // content types are guessed from the extension, and sites load scripts by address
    let response = send(api.get(&format!("/{}/data.txt", address)), 200).await;
    assert_eq!(nosniff(&response), None);
}

#[tokio::test]
async fn openapi_document_is_on_the_api_host() {
    let openapi = send_json(api().get("http://v1.rest.api/api-docs/openapi.json"), 200).await;
    assert_eq!(openapi["servers"][0]["url"], "//v1.rest.api");
    assert!(openapi["paths"]["/chunks/{address}"].is_object(), "paths are relative to the API host");
}

#[tokio::test]
async fn swagger_ui_is_on_its_own_host_and_loads_the_api_document() {
    let api = api();
    let response = send(api.get("http://swagger.anttp/"), 200).await;
    assert!(response.headers()["content-type"].to_str().unwrap().starts_with("text/html"));

    let initializer = send(api.get("http://swagger.anttp/swagger-initializer.js"), 200).await.text().await.unwrap();
    // http://, even on anttp:// pages, or Swagger UI does not resolve $refs (chromium-anttp#6)
    assert!(initializer.contains(r#""http://v1.rest.api/api-docs/openapi.json""#), "{}", initializer);
    assert!(initializer.contains(r#"validatorUrl: "none""#), "{}", initializer);
    // sends API requests with the scheme of the page
    assert!(initializer.contains("requestInterceptor"), "{}", initializer);

    // the Swagger UI is another origin, and can read the document
    let response = send(api.get("http://v1.rest.api/api-docs/openapi.json").header("origin", "http://swagger.anttp"), 200).await;
    assert_eq!(response.headers()["access-control-allow-origin"], "http://swagger.anttp");

    // only on its own host, not on every site
    send(api.get("http://v1.rest.api/swagger-ui/"), 404).await;
}

#[tokio::test]
async fn mcp_is_on_its_own_host() {
    let request = api().post("http://v1.mcp.api/")
        .header("accept", "application/json, text/event-stream")
        .json(&serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": { "name": "test", "version": "1" } }
        }));
    let response = send(request, 200).await;
    assert!(response.headers().contains_key("mcp-session-id"));
}
