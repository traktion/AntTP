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

    let listing = send_json(api.get(&format!("http://v1.rest.api/archives/{}", name)), 200).await;
    assert_eq!(str_field(&listing, "address"), archive);
}

/// A zone owns every name beneath it, whoever owns a zone called the same as one of its records.
#[tokio::test]
async fn records_of_a_zone_cannot_be_taken_over() {
    let api = api();
    let (zone, docs) = (unique_name("owner"), unique_name("docs"));
    let mine = create_archive(&api, &[("page.txt", "mine")]).await;
    let theirs = create_archive(&api, &[("page.txt", "theirs")]).await;
    send_json(api.post("http://v1.rest.api/pnr/mutable")
        .json(&json!({ "name": zone, "records": { docs.as_str(): record(&mine) } })), 201).await;
    send_json(api.post("http://v1.rest.api/pnr/mutable")
        .json(&json!({ "name": docs, "records": { "": record(&theirs) } })), 201).await;

    let body = send(api.get(&format!("http://{}.{}/page.txt", docs, zone)), 200).await.text().await.unwrap();
    assert_eq!(body, "mine");

    // without the record, nothing else is served with its origin
    let other = unique_name("other");
    send_json(api.post("http://v1.rest.api/pnr/mutable").json(&json!({ "name": other, "records": {} })), 201).await;
    for host in [format!("{}.{}", docs, other), format!("{}.{}", theirs, other), format!("{}.com", docs), format!("{}.com", theirs), "example.com".to_string()] {
        for path in ["page.txt".to_string(), format!("{}/page.txt", docs), format!("{}/page.txt", theirs), format!("x/{}", theirs)] {
            send(api.get(&format!("http://{}/{}", host, path)), 404).await;
        }
    }
    // nor by the second part of a path on AntTP's own address
    send(api.get(&format!("/{}.{}/{}", docs, other, docs)), 404).await;
}

/// `<name>.localhost:<port>` reaches AntTP without a proxy.
#[tokio::test]
async fn localhost_is_removed_from_hosts() {
    let api = api();
    let name = unique_name("local");
    let archive = create_archive(&api, &[("page.txt", "local page")]).await;
    send_json(api.post("http://v1.rest.api/pnr/mutable")
        .json(&json!({ "name": name, "records": { "docs": record(&archive) } })), 201).await;

    for (host, path) in [
        (format!("docs.{}.localhost:18888", name), "/page.txt".to_string()),
        (format!("{}.localhost:18888", archive), "/page.txt".to_string()),
        ("localhost:18888".to_string(), format!("/docs.{}/page.txt", name)),
        ("localhost:18888".to_string(), format!("/{}/page.txt", archive)),
    ] {
        let body = send(api.get(&path).header("host", &host), 200).await.text().await.unwrap();
        assert_eq!(body, "local page", "{} {}", host, path);
    }
    send(api.get(&format!("/{}/page.txt", archive)).header("host", format!("missing.{}.localhost:18888", name)), 404).await;
}

/// Reserved names are not resolved, however they reach the resolver.
#[tokio::test]
async fn reserved_names_are_not_resolved() {
    let api = api();
    for name in ["api", "v1.rest.api", "foo.anttp", "example.com", "example.co.uk"] {
        send(api.get(&format!("http://v1.rest.api/resolve/{}", name)), 404).await;
        send(api.get(&format!("/{}/x", name)), 404).await;
        send(api.get("/x").header("x-forwarded-host", name), 404).await;
    }
}
