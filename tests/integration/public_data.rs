use crate::{api, disk_api};
use crate::common::{send, send_json, str_field};

#[tokio::test]
async fn create_public_data_then_get() {
    let api = api();
    let content = b"Public Data Content";

    let created = send_json(api.post("http://v1.rest.api/binary/public_data")
        .header("content-type", "application/octet-stream")
        .body(content.to_vec()), 201).await;
    let address = str_field(&created, "address");

    let response = send(api.get(&format!("http://v1.rest.api/binary/public_data/{}", address)), 200).await;
    assert_eq!(response.headers()["content-type"], "application/octet-stream");
    assert_eq!(response.bytes().await.unwrap().as_ref(), content);
}

#[tokio::test]
async fn large_public_data_round_trips_across_chunks() {
    let api = api();
    // several chunks (max chunk size is 4 MB)
    let content: Vec<u8> = (0..10 * 1024 * 1024u32).map(|i| (i % 251) as u8).collect();

    let created = send_json(api.post("http://v1.rest.api/binary/public_data").body(content.clone()), 201).await;
    let address = str_field(&created, "address");

    let response = send(api.get(&format!("http://v1.rest.api/binary/public_data/{}", address)), 200).await;
    assert_eq!(response.headers()["content-length"], content.len().to_string().as_str());
    let fetched = response.bytes().await.unwrap();
    assert_eq!(fetched.len(), content.len());
    assert!(fetched.as_ref() == content.as_slice(), "large public data content differs");
}

#[tokio::test]
async fn push_public_data_from_memory_to_disk() {
    let content = b"public data to push";
    let created = send_json(api().post("http://v1.rest.api/binary/public_data").body(content.to_vec()), 201).await;
    let address = str_field(&created, "address");

    let pushed = send_json(disk_api().post(&format!("http://v1.rest.api/public_data/{}", address)), 200).await;
    assert_eq!(str_field(&pushed, "address"), address);

    let response = send(disk_api().get(&format!("http://v1.rest.api/binary/public_data/{}", address)), 200).await;
    assert_eq!(response.bytes().await.unwrap().as_ref(), content);
}
