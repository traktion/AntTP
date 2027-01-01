use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use serde_json::json;
use crate::{api, server};
use crate::common::{Api, send, send_json, str_field};

#[tokio::test]
async fn create_chunk_then_get_as_json_and_binary() {
    let api = api();
    let content = b"Hello World";

    let created = send_json(api.post("http://v1.rest.api/chunks")
        .json(&json!({ "content": BASE64_STANDARD.encode(content) })), 201).await;
    let address = str_field(&created, "address");
    assert_eq!(address.len(), 64);

    let fetched = send_json(api.get(&format!("http://v1.rest.api/chunks/{}", address)), 200).await;
    assert_eq!(str_field(&fetched, "address"), address);
    assert_eq!(BASE64_STANDARD.decode(str_field(&fetched, "content")).unwrap(), content);

    let response = send(api.get(&format!("http://v1.rest.api/binary/chunks/{}", address)), 200).await;
    assert_eq!(response.headers()["content-type"], "application/octet-stream");
    assert_eq!(response.bytes().await.unwrap().as_ref(), content);
}

#[tokio::test]
async fn create_binary_chunk_then_get() {
    let api = api();
    let content = b"Hello Binary World";

    let created = send_json(api.post("http://v1.rest.api/binary/chunks")
        .header("content-type", "application/octet-stream")
        .body(content.to_vec()), 201).await;
    let address = str_field(&created, "address");

    let response = send(api.get(&format!("http://v1.rest.api/binary/chunks/{}", address)), 200).await;
    assert_eq!(response.bytes().await.unwrap().as_ref(), content);

    let fetched = send_json(api.get(&format!("http://v1.rest.api/chunks/{}", address)), 200).await;
    assert_eq!(BASE64_STANDARD.decode(str_field(&fetched, "content")).unwrap(), content);
}

#[tokio::test]
async fn same_content_gives_same_address() {
    let api = api();
    let body = json!({ "content": BASE64_STANDARD.encode(b"content addressed") });

    let first = send_json(api.post("http://v1.rest.api/chunks").json(&body), 201).await;
    let second = send_json(api.post("http://v1.rest.api/chunks").json(&body), 201).await;
    assert_eq!(first["address"], second["address"]);
}

#[tokio::test]
async fn chunk_stored_with_deprecated_memory_type_is_not_published() {
    let api = Api::new(server(), "memory");
    let content = b"Hello Deprecated World";

    let created = send_json(api.post("http://v1.rest.api/binary/chunks").body(content.to_vec()), 201).await;
    assert_eq!(created["command_ids"], json!([]));
    let address = str_field(&created, "address");

    let response = send(api.get(&format!("http://v1.rest.api/binary/chunks/{}", address)), 200).await;
    assert_eq!(response.bytes().await.unwrap().as_ref(), content);
}

#[tokio::test]
async fn get_chunk_with_invalid_address_is_bad_request() {
    let response = api().get("http://v1.rest.api/chunks/not-a-valid-address").send().await.unwrap();
    assert!(response.status().is_client_error(), "unexpected status [{}]", response.status());
}
