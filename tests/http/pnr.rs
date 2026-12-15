use serde_json::{json, Value};
use crate::api;
use crate::common::{send_json, str_field, unique_name, Api};

pub async fn create_chunk(api: &Api, content: &str) -> String {
    let created = send_json(api.post("http://v1.rest.api/binary/chunk").body(content.to_string()), 201).await;
    str_field(&created, "address").to_string()
}

pub fn record(address: &str) -> Value {
    json!({ "address": address, "record_type": "A", "ttl": 60 })
}

fn record_address<'a>(zone: &'a Value, key: &str) -> &'a str {
    zone["records"][key]["address"].as_str().unwrap_or_else(|| panic!("missing record [{}] in {}", key, zone))
}

#[tokio::test]
async fn create_mutable_pnr_then_update_append_and_get() {
    let api = api();
    let name = unique_name("pnr");
    let (home, www, blog, docs) = (
        create_chunk(&api, "pnr home").await, create_chunk(&api, "pnr www").await,
        create_chunk(&api, "pnr blog").await, create_chunk(&api, "pnr docs").await);

    let created = send_json(api.post("http://v1.rest.api/pnr/mutable")
        .json(&json!({ "name": name, "records": { "": record(&home) } })), 201).await;
    assert_eq!(str_field(&created, "name"), name);
    let resolver_address = str_field(&created, "resolver_address").to_string();
    let personal_address = str_field(&created, "personal_address").to_string();

    let fetched = send_json(api.get(&format!("http://v1.rest.api/pnr/{}", name)), 200).await;
    assert_eq!(str_field(&fetched, "resolver_address"), resolver_address);
    assert_eq!(str_field(&fetched, "personal_address"), personal_address);
    assert_eq!(record_address(&fetched, ""), home);

    // replace all records
    send_json(api.put(&format!("http://v1.rest.api/pnr/{}", name))
        .json(&json!({ "name": name, "records": { "www": record(&www) } })), 200).await;
    let fetched = send_json(api.get(&format!("http://v1.rest.api/pnr/{}", name)), 200).await;
    assert_eq!(fetched["records"].as_object().unwrap().len(), 1);
    assert_eq!(record_address(&fetched, "www"), www);

    // append records
    send_json(api.patch(&format!("http://v1.rest.api/pnr/{}", name))
        .json(&json!({ "name": name, "records": { "blog": record(&blog) } })), 200).await;
    // add or replace a single record
    send_json(api.put(&format!("http://v1.rest.api/pnr/{}/docs", name)).json(&record(&docs)), 200).await;

    let fetched = send_json(api.get(&format!("http://v1.rest.api/pnr/{}", name)), 200).await;
    assert_eq!(fetched["records"].as_object().unwrap().len(), 3);
    assert_eq!(record_address(&fetched, "www"), www);
    assert_eq!(record_address(&fetched, "blog"), blog);
    assert_eq!(record_address(&fetched, "docs"), docs);
    assert_eq!(str_field(&fetched, "resolver_address"), resolver_address);
}

#[tokio::test]
async fn create_immutable_pnr_then_get() {
    let api = api();
    let name = unique_name("ipnr");
    let home = create_chunk(&api, "immutable pnr home").await;

    let created = send_json(api.post("http://v1.rest.api/pnr/immutable")
        .json(&json!({ "name": name, "records": { "": record(&home) } })), 201).await;
    assert!(created["personal_address"].is_null());

    let fetched = send_json(api.get(&format!("http://v1.rest.api/pnr/{}", name)), 200).await;
    assert_eq!(fetched["resolver_address"], created["resolver_address"]);
    assert!(fetched["personal_address"].is_null());
    assert_eq!(record_address(&fetched, ""), home);
}

#[tokio::test]
async fn immutable_pnr_cannot_be_updated() {
    let api = api();
    let name = unique_name("ipnr-fixed");
    let home = create_chunk(&api, "immutable pnr fixed").await;
    send_json(api.post("http://v1.rest.api/pnr/immutable")
        .json(&json!({ "name": name, "records": { "": record(&home) } })), 201).await;

    let response = api.put(&format!("http://v1.rest.api/pnr/{}", name))
        .json(&json!({ "name": name, "records": {} })).send().await.unwrap();
    assert!(response.status().is_client_error(), "unexpected status [{}]", response.status());
}

#[tokio::test]
async fn immutable_pnr_with_invalid_address_is_rejected() {
    let response = api().post("http://v1.rest.api/pnr/immutable")
        .json(&json!({ "name": unique_name("ipnr-invalid"), "records": { "": record("0x123") } })).send().await.unwrap();
    assert!(response.status().is_client_error(), "unexpected status [{}]", response.status());
}

#[tokio::test]
async fn pnr_name_can_only_be_registered_once() {
    let api = api();
    let name = unique_name("pnr-taken");
    send_json(api.post("http://v1.rest.api/pnr/mutable").json(&json!({ "name": name, "records": {} })), 201).await;

    let response = api.post("http://v1.rest.api/pnr/mutable")
        .json(&json!({ "name": name, "records": {} })).send().await.unwrap();
    assert!(response.status().is_client_error(), "unexpected status [{}]", response.status());
    let response = api.post("http://v1.rest.api/pnr/immutable")
        .json(&json!({ "name": name, "records": {} })).send().await.unwrap();
    assert!(response.status().is_client_error(), "unexpected status [{}]", response.status());
}

#[tokio::test]
async fn invalid_pnr_name_is_rejected() {
    let response = api().post("http://v1.rest.api/pnr/mutable")
        .json(&json!({ "name": "-invalid name-", "records": {} })).send().await.unwrap();
    assert!(response.status().is_client_error(), "unexpected status [{}]", response.status());
}
