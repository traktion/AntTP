use crate::api;
use crate::archive::create_archive;
use crate::common::{send, send_json, str_field};

const CONTENT: &str = "0123456789abcdefghijklmnopqrstuvwxyz";

#[tokio::test]
async fn get_file_from_archive() {
    let api = api();
    let address = create_archive(&api, &[("index.html", "<html>home</html>"), ("data.txt", CONTENT)]).await;

    let response = send(api.get(&format!("/{}/data.txt", address)), 200).await;
    assert_eq!(response.bytes().await.unwrap().as_ref(), CONTENT.as_bytes());
}

#[tokio::test]
async fn head_file_from_archive() {
    let api = api();
    let address = create_archive(&api, &[("data.txt", CONTENT)]).await;

    let response = send(api.head(&format!("/{}/data.txt", address)), 200).await;
    assert_eq!(response.headers()["content-length"], CONTENT.len().to_string().as_str());
    assert!(response.bytes().await.unwrap().is_empty());
}

#[tokio::test]
async fn get_file_range_from_archive() {
    let api = api();
    let address = create_archive(&api, &[("data.txt", CONTENT)]).await;

    let response = send(api.get(&format!("/{}/data.txt", address)).header("range", "bytes=10-19"), 206).await;
    assert_eq!(response.headers()["content-range"], format!("bytes 10-19/{}", CONTENT.len()).as_str());
    assert_eq!(response.bytes().await.unwrap().as_ref(), &CONTENT.as_bytes()[10..20]);

    let response = send(api.get(&format!("/{}/data.txt", address)).header("range", "bytes=30-"), 206).await;
    assert_eq!(response.bytes().await.unwrap().as_ref(), &CONTENT.as_bytes()[30..]);
}

#[tokio::test]
async fn get_public_data_directly() {
    let api = api();
    let created = send_json(api.post("/anttp-0/binary/public_data").body(CONTENT), 201).await;
    let address = str_field(&created, "address");

    let response = send(api.get(&format!("/{}", address)), 200).await;
    assert_eq!(response.bytes().await.unwrap().as_ref(), CONTENT.as_bytes());
}

#[tokio::test]
async fn missing_file_in_archive_is_not_found() {
    let api = api();
    let address = create_archive(&api, &[("data.txt", CONTENT)]).await;

    let response = api.get(&format!("/{}/missing.txt", address)).send().await.unwrap();
    assert_eq!(response.status().as_u16(), 404);
}
