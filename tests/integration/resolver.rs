use serde_json::json;
use crate::api;
use crate::archive::create_archive;
use crate::common::{send, send_json, str_field, unique_name};
use crate::pnr::{create_chunk, record};

#[tokio::test]
async fn resolve_pnr_name_and_sub_name() {
    let api = api();
    let name = unique_name("resolve");
    let home = create_chunk(&api, "resolve home").await;
    let www = create_chunk(&api, "resolve www").await;
    send_json(api.post("http://v1.rest.api/pnr/mutable")
        .json(&json!({ "name": name, "records": { "": record(&home), "www": record(&www) } })), 201).await;

    let resolved = send_json(api.get(&format!("http://v1.rest.api/resolve/{}", name)), 200).await;
    assert_eq!(str_field(&resolved, "name"), name);
    assert_eq!(str_field(&resolved, "content"), home);

    let resolved = send_json(api.get(&format!("http://v1.rest.api/resolve/www.{}", name)), 200).await;
    assert_eq!(str_field(&resolved, "content"), www);
}

#[tokio::test]
async fn resolve_follows_pnr_updates() {
    let api = api();
    let name = unique_name("resolve-update");
    let first = create_chunk(&api, "resolve first").await;
    let second = create_chunk(&api, "resolve second").await;
    send_json(api.post("http://v1.rest.api/pnr/mutable")
        .json(&json!({ "name": name, "records": { "www": record(&first) } })), 201).await;
    let resolved = send_json(api.get(&format!("http://v1.rest.api/resolve/www.{}", name)), 200).await;
    assert_eq!(str_field(&resolved, "content"), first);

    send_json(api.put(&format!("http://v1.rest.api/pnr/{}/www", name)).json(&record(&second)), 200).await;
    let resolved = send_json(api.get(&format!("http://v1.rest.api/resolve/www.{}", name)), 200).await;
    assert_eq!(str_field(&resolved, "content"), second);
}

#[tokio::test]
async fn unknown_sub_name_is_not_found() {
    let api = api();
    let name = unique_name("resolve-missing");
    let home = create_chunk(&api, "resolve missing home").await;
    send_json(api.post("http://v1.rest.api/pnr/mutable")
        .json(&json!({ "name": name, "records": { "": record(&home) } })), 201).await;

    let response = api.get(&format!("http://v1.rest.api/resolve/missing.{}", name)).send().await.unwrap();
    assert_eq!(response.status().as_u16(), 404);
}

#[tokio::test]
async fn pnr_name_serves_archive_files() {
    let api = api();
    let name = unique_name("site");
    let archive = create_archive(&api, &[("index.html", "<html>site</html>"), ("page.txt", "site page")]).await;
    send_json(api.post("http://v1.rest.api/pnr/mutable")
        .json(&json!({ "name": name, "records": { "": record(&archive) } })), 201).await;

    let response = send(api.get(&format!("/{}/page.txt", name)), 200).await;
    assert_eq!(response.text().await.unwrap(), "site page");

    let listing = send_json(api.get(&format!("http://v1.rest.api/archive/{}", name)), 200).await;
    assert_eq!(str_field(&listing, "address"), archive);
}
