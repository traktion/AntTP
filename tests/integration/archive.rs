use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use reqwest::multipart::{Form, Part};
use serde_json::Value;
use crate::{api, disk_api};
use crate::common::{send_json, str_field, Api};

pub fn files_form(files: &[(&str, &str)]) -> Form {
    files.iter().fold(Form::new(), |form, (name, content)| {
        form.part("files", Part::bytes(content.as_bytes().to_vec()).file_name(name.to_string()))
    })
}

/// Creates an archive at the root with the given files and returns its address.
pub async fn create_archive(api: &Api, files: &[(&str, &str)]) -> String {
    let created = send_json(api.post("http://v1.rest.api/multipart/archive").multipart(files_form(files)), 201).await;
    str_field(&created, "address").to_string()
}

fn item_paths(listing: &Value) -> Vec<String> {
    let mut paths: Vec<String> = listing["items"].as_array().expect("missing items")
        .iter().map(|item| str_field(item, "path").to_string())
        .filter(|path| path != "../") // parent directory link in sub-directory listings
        .collect();
    paths.sort();
    paths
}

async fn get_file(api: &Api, address: &str, path: &str) -> String {
    let file = send_json(api.get(&format!("http://v1.rest.api/archive/{}/{}", address, path)), 200).await;
    String::from_utf8(BASE64_STANDARD.decode(str_field(&file, "content")).unwrap()).unwrap()
}

#[tokio::test]
async fn create_archive_then_list_and_get_files() {
    let api = api();
    let address = create_archive(&api, &[("one.txt", "test content 1"), ("two.txt", "test content 2")]).await;

    let listing = send_json(api.get(&format!("http://v1.rest.api/archive/{}", address)), 200).await;
    assert_eq!(str_field(&listing, "address"), address);
    assert_eq!(item_paths(&listing), vec!["one.txt", "two.txt"]);

    assert_eq!(get_file(&api, &address, "one.txt").await, "test content 1");
    assert_eq!(get_file(&api, &address, "two.txt").await, "test content 2");
}

#[tokio::test]
async fn create_archive_at_path_then_list_directories() {
    let api = api();
    let created = send_json(api.post("http://v1.rest.api/multipart/archive/docs/v1")
        .multipart(files_form(&[("readme.txt", "test content path 1")])), 201).await;
    let address = str_field(&created, "address");

    let root = send_json(api.get(&format!("http://v1.rest.api/archive/{}", address)), 200).await;
    assert_eq!(item_paths(&root), vec!["docs/"]);
    let docs = send_json(api.get(&format!("http://v1.rest.api/archive/{}/docs", address)), 200).await;
    assert_eq!(item_paths(&docs), vec!["docs/v1/"]);
    let v1 = send_json(api.get(&format!("http://v1.rest.api/archive/{}/docs/v1", address)), 200).await;
    assert_eq!(item_paths(&v1), vec!["docs/v1/readme.txt"]);

    assert_eq!(get_file(&api, address, "docs/v1/readme.txt").await, "test content path 1");
}

#[tokio::test]
async fn update_archive_adds_files() {
    let api = api();
    let address = create_archive(&api, &[("one.txt", "original content")]).await;

    let updated = send_json(api.put(&format!("http://v1.rest.api/multipart/archive/{}", address))
        .multipart(files_form(&[("two.txt", "updated content")])), 200).await;
    let updated_address = str_field(&updated, "address");
    assert_ne!(updated_address, address);

    let listing = send_json(api.get(&format!("http://v1.rest.api/archive/{}", updated_address)), 200).await;
    assert_eq!(item_paths(&listing), vec!["one.txt", "two.txt"]);
    assert_eq!(get_file(&api, updated_address, "one.txt").await, "original content");
    assert_eq!(get_file(&api, updated_address, "two.txt").await, "updated content");

    // the original archive is unchanged
    let original = send_json(api.get(&format!("http://v1.rest.api/archive/{}", address)), 200).await;
    assert_eq!(item_paths(&original), vec!["one.txt"]);
}

#[tokio::test]
async fn update_archive_at_path_then_delete_path() {
    let api = api();
    let created = send_json(api.post("http://v1.rest.api/multipart/archive/docs/v1")
        .multipart(files_form(&[("one.txt", "version 1")])), 201).await;
    let address = str_field(&created, "address");

    let updated = send_json(api.put(&format!("http://v1.rest.api/multipart/archive/{}/docs/v2", address))
        .multipart(files_form(&[("one.txt", "version 2")])), 200).await;
    let updated_address = str_field(&updated, "address");
    let docs = send_json(api.get(&format!("http://v1.rest.api/archive/{}/docs", updated_address)), 200).await;
    assert_eq!(item_paths(&docs), vec!["docs/v1/", "docs/v2/"]);
    assert_eq!(get_file(&api, updated_address, "docs/v2/one.txt").await, "version 2");

    let truncated = send_json(api.delete(&format!("http://v1.rest.api/archive/{}/docs/v1", updated_address)), 200).await;
    let truncated_address = str_field(&truncated, "address");
    let docs = send_json(api.get(&format!("http://v1.rest.api/archive/{}/docs", truncated_address)), 200).await;
    assert_eq!(item_paths(&docs), vec!["docs/v2/"]);
}

#[tokio::test]
async fn push_archive_from_memory_to_disk() {
    let address = create_archive(&api(), &[("pushed.txt", "pushed content")]).await;

    let pushed = send_json(disk_api().post(&format!("http://v1.rest.api/archive/{}", address)), 200).await;
    assert_eq!(str_field(&pushed, "address"), address);
    assert_eq!(get_file(&disk_api(), &address, "pushed.txt").await, "pushed content");
}

#[tokio::test]
async fn create_archive_without_files_is_rejected() {
    let response = api().post("http://v1.rest.api/multipart/archive").multipart(Form::new()).send().await.unwrap();
    assert!(response.status().is_client_error(), "unexpected status [{}]", response.status());
}

#[tokio::test]
async fn create_archive_over_50_mib() {
    // multipart forms are limited to 50 MiB unless the form-wide limit is raised
    let api = api();
    let content: Vec<u8> = (0..60 * 1024 * 1024).map(|i: usize| (i % 251) as u8).collect();
    let form = Form::new().part("files", Part::bytes(content.clone()).file_name("large.bin"));
    let created = send_json(api.post("http://v1.rest.api/multipart/archive").multipart(form), 201).await;
    let address = str_field(&created, "address");

    let response = crate::common::send(api.get(&format!("/{}/large.bin", address)), 200).await;
    let body = response.bytes().await.unwrap();
    assert_eq!(body.len(), content.len());
    assert!(body.as_ref() == content.as_slice(), "large file content differs");
}
