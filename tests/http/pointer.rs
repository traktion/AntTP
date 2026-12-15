use serde_json::json;
use crate::api;
use crate::common::{send_json, str_field, unique_name, Api};

async fn create_chunk(api: &Api, content: &[u8]) -> String {
    let created = send_json(api.post("http://v1.rest.api/binary/chunk").body(content.to_vec()), 201).await;
    str_field(&created, "address").to_string()
}

#[tokio::test]
async fn create_pointer_then_update_and_get() {
    let api = api();
    let name = unique_name("pointer");
    let chunk_a = create_chunk(&api, b"pointer target a").await;
    let chunk_b = create_chunk(&api, b"pointer target b").await;

    let created = send_json(api.post("http://v1.rest.api/pointer")
        .json(&json!({ "name": name, "content": chunk_a })), 201).await;
    let address = str_field(&created, "address").to_string();
    assert_eq!(str_field(&created, "content"), chunk_a);
    assert_eq!(str_field(&created, "target_kind"), "chunk");
    assert_eq!(created["counter"], 0);

    let fetched = send_json(api.get(&format!("http://v1.rest.api/pointer/{}", address)), 200).await;
    assert_eq!(str_field(&fetched, "content"), chunk_a);

    let updated = send_json(api.put(&format!("http://v1.rest.api/pointer/{}", address))
        .json(&json!({ "name": name, "content": chunk_b })), 200).await;
    assert_eq!(str_field(&updated, "address"), address);
    assert_eq!(updated["counter"], 1);

    let fetched = send_json(api.get(&format!("http://v1.rest.api/pointer/{}", address)), 200).await;
    assert_eq!(str_field(&fetched, "content"), chunk_b);
    assert_eq!(fetched["counter"], 1);
}

#[tokio::test]
async fn get_and_update_pointer_by_name() {
    let api = api();
    let name = unique_name("named-pointer");
    let chunk_a = create_chunk(&api, b"named pointer target a").await;
    let chunk_b = create_chunk(&api, b"named pointer target b").await;

    let created = send_json(api.post("http://v1.rest.api/pointer")
        .json(&json!({ "name": name, "content": chunk_a })), 201).await;

    let fetched = send_json(api.get(&format!("http://v1.rest.api/pointer/{}", name)), 200).await;
    assert_eq!(fetched["address"], created["address"]);
    assert_eq!(str_field(&fetched, "content"), chunk_a);

    send_json(api.put(&format!("http://v1.rest.api/pointer/{}", name))
        .json(&json!({ "name": name, "content": chunk_b })), 200).await;
    let fetched = send_json(api.get(&format!("http://v1.rest.api/pointer/{}", name)), 200).await;
    assert_eq!(str_field(&fetched, "content"), chunk_b);
}

#[tokio::test]
async fn pointer_can_target_another_pointer() {
    let api = api();
    let chunk = create_chunk(&api, b"pointer chain target").await;
    let inner = send_json(api.post("http://v1.rest.api/pointer")
        .json(&json!({ "name": unique_name("inner"), "content": chunk })), 201).await;
    let inner_address = str_field(&inner, "address");

    let outer = send_json(api.post("http://v1.rest.api/pointer")
        .json(&json!({ "name": unique_name("outer"), "content": inner_address, "target_kind": "pointer" })), 201).await;
    let fetched = send_json(api.get(&format!("http://v1.rest.api/pointer/{}", str_field(&outer, "address"))), 200).await;
    assert_eq!(str_field(&fetched, "content"), inner_address);
    assert_eq!(str_field(&fetched, "target_kind"), "pointer");
}

#[tokio::test]
async fn final_pointer_cannot_be_updated() {
    let api = api();
    let name = unique_name("final-pointer");
    let chunk_a = create_chunk(&api, b"final pointer target a").await;
    let chunk_b = create_chunk(&api, b"final pointer target b").await;

    let created = send_json(api.post("http://v1.rest.api/pointer")
        .json(&json!({ "name": name, "content": chunk_a, "is_final": true })), 201).await;
    assert_eq!(created["is_final"], true);
    let address = str_field(&created, "address");

    let response = api.put(&format!("http://v1.rest.api/pointer/{}", address))
        .json(&json!({ "name": name, "content": chunk_b, "is_final": true })).send().await.unwrap();
    assert!(response.status().is_client_error(), "unexpected status [{}]", response.status());

    let fetched = send_json(api.get(&format!("http://v1.rest.api/pointer/{}", address)), 200).await;
    assert_eq!(str_field(&fetched, "content"), chunk_a);
}

#[tokio::test]
async fn update_pointer_with_another_name_is_rejected() {
    let api = api();
    let chunk = create_chunk(&api, b"pointer owner check").await;
    let created = send_json(api.post("http://v1.rest.api/pointer")
        .json(&json!({ "name": unique_name("owned"), "content": chunk })), 201).await;

    let response = api.put(&format!("http://v1.rest.api/pointer/{}", str_field(&created, "address")))
        .json(&json!({ "name": unique_name("not-owner"), "content": chunk })).send().await.unwrap();
    assert!(response.status().is_client_error(), "unexpected status [{}]", response.status());
}

#[tokio::test]
async fn create_pointer_with_invalid_target_is_rejected() {
    let response = api().post("http://v1.rest.api/pointer")
        .json(&json!({ "name": unique_name("invalid"), "content": "not-an-address" })).send().await.unwrap();
    assert!(response.status().is_client_error(), "unexpected status [{}]", response.status());
}
