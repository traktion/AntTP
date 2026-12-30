use crate::api;
use crate::archive::create_archive;
use crate::common::{send, send_json, str_field};
use crate::crypto::{public_key, sign};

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
async fn head_file_range_from_archive() {
    let api = api();
    let address = create_archive(&api, &[("data.txt", CONTENT)]).await;

    let response = send(api.head(&format!("/{}/data.txt", address)).header("range", "bytes=10-19"), 206).await;
    assert_eq!(response.headers()["content-length"], "10");
    assert_eq!(response.headers()["content-range"], format!("bytes 10-19/{}", CONTENT.len()).as_str());
    assert!(response.bytes().await.unwrap().is_empty());
}

#[tokio::test]
async fn head_file_single_byte_range_from_archive() {
    let api = api();
    let address = create_archive(&api, &[("data.txt", CONTENT)]).await;

    let response = send(api.head(&format!("/{}/data.txt", address)).header("range", "bytes=5-5"), 206).await;
    assert_eq!(response.headers()["content-length"], "1");
    assert_eq!(response.headers()["content-range"], format!("bytes 5-5/{}", CONTENT.len()).as_str());
    assert!(response.bytes().await.unwrap().is_empty());
}

#[tokio::test]
async fn head_file_suffix_range_from_archive() {
    let api = api();
    let address = create_archive(&api, &[("data.txt", CONTENT)]).await;

    let response = send(api.head(&format!("/{}/data.txt", address)).header("range", "bytes=-6"), 206).await;
    assert_eq!(response.headers()["content-length"], "6");
    assert_eq!(response.headers()["content-range"], format!("bytes {}-{}/{}", CONTENT.len() - 6, CONTENT.len() - 1, CONTENT.len()).as_str());
    assert!(response.bytes().await.unwrap().is_empty());
}

#[tokio::test]
async fn get_file_range_from_archive() {
    let api = api();
    let address = create_archive(&api, &[("data.txt", CONTENT)]).await;

    let response = send(api.get(&format!("/{}/data.txt", address)).header("range", "bytes=10-19"), 206).await;
    assert_eq!(response.headers()["content-length"], "10");
    assert_eq!(response.headers()["content-range"], format!("bytes 10-19/{}", CONTENT.len()).as_str());
    assert_eq!(response.bytes().await.unwrap().as_ref(), &CONTENT.as_bytes()[10..20]);

    let response = send(api.get(&format!("/{}/data.txt", address)).header("range", "bytes=30-"), 206).await;
    assert_eq!(response.bytes().await.unwrap().as_ref(), &CONTENT.as_bytes()[30..]);
}

#[tokio::test]
async fn get_file_single_byte_range_from_archive() {
    let api = api();
    let address = create_archive(&api, &[("data.txt", CONTENT)]).await;

    for index in [0, 20, CONTENT.len() - 1] {
        let response = send(api.get(&format!("/{}/data.txt", address)).header("range", format!("bytes={}-{}", index, index)), 206).await;
        assert_eq!(response.headers()["content-range"], format!("bytes {}-{}/{}", index, index, CONTENT.len()).as_str());
        assert_eq!(response.bytes().await.unwrap().as_ref(), &CONTENT.as_bytes()[index..=index]);
    }
}

#[tokio::test]
async fn get_file_suffix_range_from_archive() {
    let api = api();
    let address = create_archive(&api, &[("data.txt", CONTENT)]).await;

    let response = send(api.get(&format!("/{}/data.txt", address)).header("range", "bytes=-6"), 206).await;
    assert_eq!(response.headers()["content-range"], format!("bytes {}-{}/{}", CONTENT.len() - 6, CONTENT.len() - 1, CONTENT.len()).as_str());
    assert_eq!(response.bytes().await.unwrap().as_ref(), &CONTENT.as_bytes()[CONTENT.len() - 6..]);
}

#[tokio::test]
async fn get_file_unsatisfiable_range_from_archive() {
    let api = api();
    let address = create_archive(&api, &[("data.txt", CONTENT)]).await;

    let response = send(api.get(&format!("/{}/data.txt", address)).header("range", format!("bytes={}-", CONTENT.len())), 416).await;
    assert_eq!(response.headers()["content-range"], format!("bytes */{}", CONTENT.len()).as_str());
    assert_eq!(response.headers()["accept-ranges"], "bytes");
}

#[tokio::test]
async fn get_file_invalid_range_from_archive_returns_full_file() {
    let api = api();
    let address = create_archive(&api, &[("data.txt", CONTENT)]).await;

    let response = send(api.get(&format!("/{}/data.txt", address)).header("range", "bytes=20-10"), 200).await;
    assert_eq!(response.bytes().await.unwrap().as_ref(), CONTENT.as_bytes());
}

#[tokio::test]
async fn empty_file_from_archive() {
    let api = api();
    let address = create_archive(&api, &[("before.txt", CONTENT), ("empty.txt", ""), ("data.txt", CONTENT)]).await;
    let url = format!("/{}/empty.txt", address);

    // an invalid range is ignored
    for request in [api.get(&url), api.head(&url), api.get(&url).header("range", "bytes=20-10")] {
        let response = send(request, 200).await;
        assert_eq!(response.headers()["content-length"], "0");
        assert!(response.bytes().await.unwrap().is_empty());
    }

    for range in ["bytes=0-0", "bytes=0-", "bytes=-1"] {
        for request in [api.get(&url), api.head(&url)] {
            let response = send(request.header("range", range), 416).await;
            assert_eq!(response.headers()["content-range"], "bytes */0", "{}", range);
            assert_eq!(response.headers()["accept-ranges"], "bytes", "{}", range);
        }
    }
}

#[tokio::test]
async fn get_public_data_directly() {
    let api = api();
    let created = send_json(api.post("http://v1.rest.api/binary/public_data").body(CONTENT), 201).await;
    let address = str_field(&created, "address");

    let response = send(api.get(&format!("/{}", address)), 200).await;
    assert_eq!(response.bytes().await.unwrap().as_ref(), CONTENT.as_bytes());
}

#[tokio::test]
async fn head_public_data_directly() {
    let api = api();
    let created = send_json(api.post("http://v1.rest.api/binary/public_data").body(CONTENT), 201).await;
    let address = str_field(&created, "address");

    let response = send(api.head(&format!("/{}", address)), 200).await;
    assert_eq!(response.headers()["content-length"], CONTENT.len().to_string().as_str());
    assert!(response.bytes().await.unwrap().is_empty());
}

#[tokio::test]
async fn head_public_data_range_directly() {
    let api = api();
    let created = send_json(api.post("http://v1.rest.api/binary/public_data").body(CONTENT), 201).await;
    let address = str_field(&created, "address");

    let response = send(api.head(&format!("/{}", address)).header("range", "bytes=10-19"), 206).await;
    assert_eq!(response.headers()["content-length"], "10");
    assert_eq!(response.headers()["content-range"], format!("bytes 10-19/{}", CONTENT.len()).as_str());
    assert!(response.bytes().await.unwrap().is_empty());
}

#[tokio::test]
async fn public_data_signature_is_verified() {
    let api = api();
    let created = send_json(api.post("http://v1.rest.api/binary/public_data").body(CONTENT), 201).await;
    let address = str_field(&created, "address");
    let public_key = public_key(&api).await;

    for (signed_address, verified) in [(address, "true"), (&"00".repeat(32), "false")] {
        let signature = sign(&api, signed_address).await;
        for (request, status) in [
            (api.get(&format!("/{}", address)), 200),
            (api.head(&format!("/{}", address)), 200),
            (api.get(&format!("/{}", address)).header("range", "bytes=10-19"), 206),
        ] {
            let response = send(request.header("x-signer-public-key", &public_key).header("x-data-signature", &signature), status).await;
            assert_eq!(response.headers()["x-data-signature-verified"], verified);
        }
    }

    let response = send(api.get(&format!("/{}", address)), 200).await;
    assert!(!response.headers().contains_key("x-data-signature-verified"));
}

#[tokio::test]
async fn archive_file_signature_is_verified() {
    let api = api();
    let address = create_archive(&api, &[("index.html", "<html>home</html>"), ("data.txt", CONTENT)]).await;
    let public_key = public_key(&api).await;
    let other_public_key = hex::encode(saorsa_pqc::ml_dsa_65().generate_keypair().unwrap().0.to_bytes());

    // the last one is served as the default file of the directory
    for path in ["data.txt", "index.html", ""] {
        let url = format!("/{}/{}", address, path);
        for (key, verified) in [(&public_key, "true"), (&other_public_key, "false")] {
            for request in [api.get(&url), api.head(&url)] {
                let response = send(request.header("x-signer-public-key", key), 200).await;
                assert_eq!(response.headers()["x-data-signature-verified"], verified, "{}", path);
                assert_eq!(response.headers()["x-data-signature"].len(), 6618, "{}", path);
            }
        }
    }

    // the signature of another file is not valid for this one
    let response = send(api.head(&format!("/{}/index.html", address)), 200).await;
    let other_signature = response.headers()["x-data-signature"].clone();
    let request = api.get(&format!("/{}/data.txt", address)).header("x-signer-public-key", &public_key).header("x-data-signature", other_signature);
    assert_eq!(send(request, 200).await.headers()["x-data-signature-verified"], "false");
}

#[tokio::test]
async fn archive_file_range_is_verified_once_hashed() {
    let api = api();
    let address = create_archive(&api, &[("data.txt", CONTENT)]).await;
    let public_key = public_key(&api).await;
    let url = format!("/{}/data.txt", address);

    // the content of a range is not hashed, so nothing is known yet
    let response = send(api.get(&url).header("x-signer-public-key", &public_key).header("range", "bytes=10-19"), 206).await;
    assert!(!response.headers().contains_key("x-data-signature-verified"));

    send(api.head(&url).header("x-signer-public-key", &public_key), 200).await;
    let response = send(api.get(&url).header("x-signer-public-key", &public_key).header("range", "bytes=10-19"), 206).await;
    assert_eq!(response.headers()["x-data-signature-verified"], "true");
}

/// A tar whose index pairs `data.txt` with the `xorname` and signature of other content.
pub fn tar_with_index(content: &str, index_line: impl Fn(u64, u64) -> String) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(content.len() as u64);
    header.set_mode(0o644);
    builder.append_data(&mut header, "data.txt", content.as_bytes()).unwrap();
    // the content follows the header of the first entry
    let index = index_line(512, content.len() as u64);
    let mut header = tar::Header::new_gnu();
    header.set_size(index.len() as u64);
    header.set_mode(0o644);
    builder.append_data(&mut header, "archive.tar.idx", index.as_bytes()).unwrap();
    builder.into_inner().unwrap()
}

#[tokio::test]
async fn archive_file_with_other_content_is_not_verified() {
    let api = api();
    let public_key = public_key(&api).await;
    let signed_xorname = hex::encode(xor_name::XorName::from_content(CONTENT.as_bytes()).0);
    let signature = sign(&api, &signed_xorname).await;
    let other_content = "this is not the content that was signed";

    for (content, verified) in [(CONTENT, "true"), (other_content, "false")] {
        let tar = tar_with_index(content, |offset, size| format!("data.txt {} {} {} {}\n", offset, size, signed_xorname, signature));
        let created = send_json(api.post("http://v1.rest.api/binary/public_data").body(tar), 201).await;
        let url = format!("/{}/data.txt", str_field(&created, "address"));

        for request in [api.head(&url), api.get(&url)] {
            let response = send(request.header("x-signer-public-key", &public_key), 200).await;
            assert_eq!(response.headers()["x-data-signature-verified"], verified, "{}", content);
            // the content is still sent, for the client to decide what to do
            if let Some(length) = response.content_length().filter(|length| *length > 0) {
                assert_eq!(length, content.len() as u64);
            }
        }
        let response = send(api.get(&url).header("x-signer-public-key", &public_key), 200).await;
        assert_eq!(response.bytes().await.unwrap().as_ref(), content.as_bytes());
    }
}

#[tokio::test]
async fn missing_file_in_archive_is_not_found() {
    let api = api();
    let address = create_archive(&api, &[("data.txt", CONTENT)]).await;

    send(api.get(&format!("/{}/missing.txt", address)), 404).await;
    send(api.head(&format!("/{}/missing.txt", address)), 404).await;
}
