//! Leaving out signed content by whether its signer is known or blocked. Contacts are of the whole
//! server, so each test starts one of its own.
use reqwest::{Method, RequestBuilder, Response};
use serde_json::json;
use crate::admin::admin;
use crate::archive::create_archive;
use crate::common::{call_tool, mcp_client, send, send_json, str_field, unique_name, Api, TestServer};
use crate::file::tar_with_index;
use crate::identity::{create_identity, identity_of_its_own, identity_rotating_to_app_key, server_with_own_key, server_with_seed, sign_with};

const FILTER: &str = "x-identity-filter";

async fn add_contact(server: &TestServer, identity: &str, state: &str) {
    send_json(admin(server, Method::POST, "/contacts").json(&json!({ "address": identity, "nickname": "alice", "state": state })), 201).await;
}

async fn set_state(server: &TestServer, identity: &str, state: &str) {
    send_json(admin(server, Method::PUT, "/contacts").json(&json!({ "identity": identity, "state": state })), 200).await;
}

fn header<'a>(response: &'a Response, name: &str) -> &'a str {
    response.headers().get(name).map(|value| value.to_str().unwrap()).unwrap_or_default()
}

/// Asserts that a request is refused for `reason`, in a way that isn't cached.
async fn refused(request: RequestBuilder, reason: &str) {
    let response = send(request, 403).await;
    assert_eq!((header(&response, "x-identity-filter-reason"), header(&response, "cache-control")), (reason, "no-store"));
    let body = response.text().await.unwrap();
    assert!(body.is_empty() || body.contains(&format!("\"IdentityRefused\":\"{}\"", reason)), "{}", body);
}

#[tokio::test]
async fn blocked_signer_is_left_out_everywhere() {
    let server = server_with_own_key("filter-blocked");
    let api = Api::new(&server, "disk");
    let identity = str_field(&create_identity(&api).await, "document").to_string();
    let archive = create_archive(&api, &[("data.txt", "signed content")]).await;
    let name = unique_name("filter-blocked");
    let text = json!({ "text": "hello", "record_type": "TXT", "ttl": 60 });
    send_json(api.post("http://v1.rest.api/pnr/mutable").json(&json!({ "name": name, "is_signed": true,
        "records": { "": text, "site": { "address": archive, "record_type": "A", "ttl": 60 } } })), 201).await;
    let unsigned = send_json(api.post("http://v1.rest.api/binary/public_data").body("unsigned content"), 201).await;
    let unsigned = format!("/{}", str_field(&unsigned, "address"));

    let file = format!("/{}/data.txt", archive);
    let etag = format!("\"{}\"", archive);
    let urls = [
        file.clone(), format!("http://{}/", name), format!("http://site.{}/data.txt", name), format!("http://site.{}/", name),
        format!("http://v1.rest.api/archives/{}/data.txt", archive), format!("http://v1.rest.api/archives/site.{}", name),
        format!("http://v1.rest.api/pnr/{}", name), format!("http://v1.rest.api/pnr/{}/site", name),
    ];

    // a browser must ask again each time, or it would still show the file once its signer is blocked
    let response = send(api.get(&file), 200).await;
    assert_eq!(header(&response, "cache-control"), "no-cache");
    // the signature may be in the request, so a copy cached without it must not be used
    let vary = response.headers().get_all("vary").iter().map(|value| value.to_str().unwrap()).collect::<Vec<_>>().join(", ");
    for name in [FILTER, "x-data-signature", "x-signer-public-key"] {
        assert!(vary.to_ascii_lowercase().contains(name), "{}", vary);
    }
    let unmodified = send(api.get(&file).header("if-none-match", &etag), 304).await;
    assert_eq!(header(&unmodified, "cache-control"), "no-cache");

    add_contact(&server, &identity, "blocked").await;
    for url in &urls {
        refused(api.get(url), "blocked").await;
        send(api.get(url).header(FILTER, "all"), 200).await;
    }
    refused(api.head(&file), "blocked").await;
    refused(api.get(&file).header("range", "bytes=0-3"), "blocked").await;
    refused(api.get(&file).header("if-none-match", &etag), "blocked").await;
    refused(api.get(&file).header(FILTER, "known"), "blocked").await;
    assert!(!header(&send(api.get(&file).header(FILTER, "all"), 200).await, "x-data-signature").is_empty());
    for filter in ["known", "not-blocked", "all"] {
        assert!(header(&send(api.get(&unsigned).header(FILTER, filter), 200).await, "cache-control").contains("max-age"));
    }

    // an archive that can't be read may be signed, so the browser isn't told to keep what it has
    let unreadable = "ab".repeat(32);
    let response = api.get(&format!("/{}/data.txt", unreadable)).header("if-none-match", format!("\"{}\"", unreadable)).send().await.unwrap();
    assert!([404, 502].contains(&response.status().as_u16()), "{}", response.status());

    let mcp = mcp_client(&server).await;
    for (tool, arguments) in [("get_archive", json!({ "address": archive, "path": "data.txt" })), ("get_pnr_zone", json!({ "name": name, "store_type": "disk" }))] {
        let error = call_tool(&mcp, tool, arguments.clone()).await.unwrap_err().to_string();
        assert!(error.contains("refused by the identity filter: blocked"), "{}", error);
        let mut arguments = arguments;
        arguments["identity_filter"] = json!("all");
        call_tool(&mcp, tool, arguments).await.unwrap();
    }

    set_state(&server, &identity, "known").await;
    for url in &urls {
        send(api.get(url), 200).await;
    }
    let unmodified = send(api.get(&file).header("if-none-match", &etag).header(FILTER, "known"), 304).await;
    assert_eq!(header(&unmodified, "cache-control"), "no-cache");
}

#[cfg(not(grpc_disabled))]
#[tokio::test]
async fn blocked_signer_is_left_out_over_grpc() {
    use anttp::grpc::archive_handler::archive_proto::{archive_service_client::ArchiveServiceClient, GetArchiveRequest};
    use anttp::grpc::pnr_handler::pnr_proto::{GetPnrRecordRequest, GetPnrRequest};
    use tonic::Code;

    let server = server_with_own_key("filter-grpc");
    let api = Api::new(&server, "disk");
    let identity = str_field(&create_identity(&api).await, "document").to_string();
    let archive = create_archive(&api, &[("data.txt", "signed content")]).await;
    let name = unique_name("filter-grpc");
    send_json(api.post("http://v1.rest.api/pnr/mutable").json(&json!({ "name": name, "is_signed": true,
        "records": { "": { "text": "hello", "record_type": "TXT", "ttl": 60 } } })), 201).await;
    add_contact(&server, &identity, "blocked").await;

    let mut archives = ArchiveServiceClient::connect(server.grpc_url.clone()).await.unwrap();
    let mut zones = crate::common::grpc_pnr_client(&server).await;
    for (filter, expected) in [(None, Code::PermissionDenied), (Some("all"), Code::Ok), (Some("some"), Code::InvalidArgument)] {
        let (identity_filter, store_type) = (filter.map(str::to_string), Some("disk".to_string()));
        let request = GetArchiveRequest { address: archive.clone(), path: Some("data.txt".to_string()), store_type: store_type.clone(), identity_filter: identity_filter.clone() };
        assert_eq!(archives.get_archive(request).await.map_or_else(|status| status.code(), |_| Code::Ok), expected);
        let request = GetPnrRequest { name: name.clone(), store_type: store_type.clone(), identity_filter: identity_filter.clone(), ..Default::default() };
        assert_eq!(zones.get_pnr(request).await.map_or_else(|status| status.code(), |_| Code::Ok), expected);
        let request = GetPnrRecordRequest { name: name.clone(), store_type, identity_filter, ..Default::default() };
        assert_eq!(zones.get_pnr_record(request).await.map_or_else(|status| status.code(), |_| Code::Ok), expected);
    }
}

#[tokio::test]
async fn known_only_returns_verified_content_of_contacts_and_the_user() {
    let server = server_with_own_key("filter-known");
    let api = Api::new(&server, "disk");
    create_identity(&api).await;
    let own = format!("/{}/data.txt", create_archive(&api, &[("data.txt", "my own content")]).await);
    let known = |url: &str| api.get(url).header(FILTER, "known");
    send(known(&own), 200).await;

    // an archive with a file that was signed with other content, and one that was signed as it is
    let (alice, secret_key) = identity_of_its_own(&api).await;
    let mut files = vec![];
    for signed in ["content of alice", "something else"] {
        let xorname = hex::encode(xor_name::XorName::from_content(signed.as_bytes()).0);
        let signature = sign_with(&secret_key, &xorname);
        let tar = tar_with_index("content of alice", |offset, size| format!("data.txt {} {} {} {} {}\n", offset, size, xorname, signature, alice));
        let created = send_json(api.post("http://v1.rest.api/binary/public_data").body(tar), 201).await;
        files.push(str_field(&created, "address").to_string());
    }
    let [valid, tampered] = [&files[0], &files[1]].map(|archive| [format!("/{}/data.txt", archive), format!("http://v1.rest.api/archives/{}/data.txt", archive)]);
    for url in &valid {
        refused(known(url), "unknown").await;
        send(api.get(url), 200).await;
    }

    add_contact(&server, &alice, "known").await;
    // a range waits for the whole file to be checked
    assert_eq!(send(known(&valid[0]).header("range", "bytes=0-6"), 206).await.text().await.unwrap(), "content");
    for (valid, tampered) in valid.iter().zip(&tampered) {
        send(known(valid), 200).await;
        refused(known(tampered), "unverified").await;
        send(api.get(tampered), 200).await;
    }

    // data on its own, with its signature in the request
    let created = send_json(api.post("http://v1.rest.api/binary/public_data").body("signed on its own"), 201).await;
    let address = str_field(&created, "address");
    for (signed, status) in [(address, 200), (&"00".repeat(32), 403)] {
        let request = known(&format!("/{}", address)).header("x-signer-public-key", &alice).header("x-data-signature", sign_with(&secret_key, signed));
        send(request, status).await;
    }

    for request in [api.get(&own).header(FILTER, "friends"), api.get("http://v1.rest.api/pnr/some-name").header(FILTER, "friends")] {
        assert!(send(request, 400).await.text().await.unwrap().contains("InvalidIdentityFilter"));
    }
}

#[tokio::test]
async fn block_covers_keys_the_identity_is_rotated_to() {
    let server = server_with_own_key("filter-rotated");
    let api = Api::new(&server, "disk");
    let (d0, _) = identity_rotating_to_app_key(&api).await;
    add_contact(&server, &d0, "blocked").await;
    send_json(api.put(&format!("http://v1.rest.api/identities/{}", d0)).json(&json!({ "next_seed": unique_name("next-seed") })), 200).await;
    let archive = create_archive(&api, &[("data.txt", "signed after the rotation")]).await;
    refused(api.get(&format!("/{}/data.txt", archive)), "blocked").await;
}

#[tokio::test]
async fn empty_signed_file_is_empty() {
    let server = server_with_own_key("filter-empty");
    let api = Api::new(&server, "disk");
    create_identity(&api).await;
    let archive = create_archive(&api, &[("empty.txt", ""), ("data.txt", "not empty")]).await;
    for filter in ["known", "all"] {
        let file = send(api.get(&format!("/{}/empty.txt", archive)).header(FILTER, filter), 200).await;
        assert_eq!((header(&file, "content-length"), header(&file, "content-type")), ("0", "text/plain"));
        assert_eq!(file.text().await.unwrap(), "");
        let read = send_json(api.get(&format!("http://v1.rest.api/archives/{}/empty.txt", archive)).header(FILTER, filter), 200).await;
        assert_eq!(str_field(&read, "content"), "");
    }
}

#[tokio::test]
async fn unmodified_content_is_cached_as_its_name_now_says() {
    let server = server_with_own_key("filter-unmodified");
    let api = Api::new(&server, "disk");
    create_identity(&api).await;
    let data = send_json(api.post("http://v1.rest.api/binary/public_data").body("the same content"), 201).await;
    let address = str_field(&data, "address");
    let etag = format!("\"{}\"", address);
    // names that lead to the same content, with other TTLs, and signed
    for (is_signed, ttl, expected) in [(false, 60, "max-age=60"), (false, 120, "max-age=120"), (true, 60, "no-cache")] {
        let name = unique_name("filter-unmodified");
        send_json(api.post("http://v1.rest.api/pnr/mutable").json(&json!({ "name": name, "is_signed": is_signed,
            "records": { "": { "address": address, "record_type": "A", "ttl": ttl } } })), 201).await;
        let unmodified = send(api.get(&format!("http://{}/", name)).header("if-none-match", &etag), 304).await;
        assert!(header(&unmodified, "cache-control").contains(expected), "{}", header(&unmodified, "cache-control"));
        assert!(!header(&unmodified, "expires").is_empty());
    }
}

#[tokio::test]
async fn cached_archive_index_respects_blocked_signer_and_name_change() {
    let server = server_with_seed("filter-cached-index", &unique_name("cached-index-seed"), vec!["--cached-mutable-ttl".to_string(), "0".to_string()]);
    let api = Api::new(&server, "disk");
    let identity = str_field(&create_identity(&api).await, "document").to_string();
    let archive_a = create_archive(&api, &[("one.txt", "archive a one"), ("two.txt", "archive a two")]).await;
    let archive_b = create_archive(&api, &[("one.txt", "archive b one")]).await;
    let name = unique_name("cached-index");
    send_json(api.post("http://v1.rest.api/pnr/mutable").json(&json!({ "name": name, "is_signed": false,
        "records": { "": { "address": archive_a, "record_type": "A", "ttl": 60 } } })), 201).await;

    // Warm the decoded archive index in memory by reading multiple files and checking 304.
    assert_eq!(send(api.get(&format!("http://{}/one.txt", name)), 200).await.text().await.unwrap(), "archive a one");
    assert_eq!(send(api.get(&format!("http://{}/two.txt", name)), 200).await.text().await.unwrap(), "archive a two");
    let etag_a = format!("\"{}\"", archive_a);
    send(api.get(&format!("http://{}/two.txt", name)).header("if-none-match", &etag_a), 304).await;

    // Blocking the signer immediately refuses the next request even though the index is in memory.
    add_contact(&server, &identity, "blocked").await;
    refused(api.get(&format!("http://{}/two.txt", name)), "blocked").await;
    refused(api.get(&format!("http://{}/two.txt", name)).header("if-none-match", &etag_a), "blocked").await;

    // Unblocking and pointing the name to another archive immediately serves the new archive.
    set_state(&server, &identity, "known").await;
    send_json(api.put(&format!("http://v1.rest.api/pnr/{}", name)).json(&json!({ "name": name, "is_signed": false,
        "records": { "": { "address": archive_b, "record_type": "A", "ttl": 60 } } })), 200).await;
    assert_eq!(send(api.get(&format!("http://{}/one.txt", name)), 200).await.text().await.unwrap(), "archive b one");
    send(api.get(&format!("http://{}/two.txt", name)), 404).await;
}
