//! Paid HTTP integration tests: data is published to the network, which spends tokens. They are
//! ignored by default and need a funded wallet, given only through the environment:
//!
//! ```text
//! ANTTP_TEST_WALLET_KEY=<private key> cargo test --test http_paid -- --ignored --test-threads 1
//! ```
//!
//! `ANTTP_TEST_EVM_NETWORK` optionally selects the EVM network (e.g. `arbitrumsepoliatest`).
//! Never commit a wallet key.
#[path = "../common/mod.rs"]
mod common;

use std::time::{Duration, Instant};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use reqwest::multipart::{Form, Part};
use serde_json::{json, Value};
use common::{send, send_json, str_field, unique_name, Api, ServerOptions, TestServer};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(15 * 60);

fn server() -> &'static TestServer {
    common::server(|| {
        let wallet_key = std::env::var("ANTTP_TEST_WALLET_KEY")
            .expect("ANTTP_TEST_WALLET_KEY must be set to a funded wallet private key to run paid tests");
        let mut extra_args = vec!["--wallet-private-key".to_string(), wallet_key];
        if let Ok(evm_network) = std::env::var("ANTTP_TEST_EVM_NETWORK") {
            extra_args.extend(["--evm-network".to_string(), evm_network]);
        }
        ServerOptions { name: "http-paid", extra_args }
    })
}

/// Client that publishes to the network.
fn api() -> Api {
    Api::new(server(), "network")
}

/// Waits until every queued network command has finished, failing if any failed. Aborted
/// commands were skipped as repeats of the command before them, so they count as finished.
async fn wait_for_commands(api: &Api) {
    let started = Instant::now();
    loop {
        let commands = send_json(api.get("/anttp-0/command"), 200).await;
        let commands = commands.as_array().expect("expected a list of commands");
        let failed: Vec<&Value> = commands.iter().filter(|c| c["state"] == "FAILED").collect();
        assert!(failed.is_empty(), "network commands failed: {:?}", failed);
        if commands.iter().all(|c| c["state"] == "COMPLETED" || c["state"] == "ABORTED") {
            return;
        }
        assert!(started.elapsed() < COMMAND_TIMEOUT, "network commands did not finish within {:?}: {:?}", COMMAND_TIMEOUT, commands);
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

#[tokio::test]
#[ignore = "spends tokens: needs ANTTP_TEST_WALLET_KEY"]
async fn publish_chunk() {
    let api = api();
    let content = format!("paid chunk {}", unique_name("chunk"));
    let created = send_json(api.post("/anttp-0/chunk")
        .json(&json!({ "content": BASE64_STANDARD.encode(&content) })), 201).await;
    wait_for_commands(&api).await;

    let response = send(api.get(&format!("/anttp-0/binary/chunk/{}", str_field(&created, "address"))), 200).await;
    assert_eq!(response.text().await.unwrap(), content);
}

#[tokio::test]
#[ignore = "spends tokens: needs ANTTP_TEST_WALLET_KEY"]
async fn publish_public_data() {
    let api = api();
    let content = format!("paid public data {}", unique_name("data"));
    let created = send_json(api.post("/anttp-0/binary/public_data").body(content.clone()), 201).await;
    wait_for_commands(&api).await;

    let response = send(api.get(&format!("/anttp-0/binary/public_data/{}", str_field(&created, "address"))), 200).await;
    assert_eq!(response.text().await.unwrap(), content);
}

#[tokio::test]
#[ignore = "spends tokens: needs ANTTP_TEST_WALLET_KEY"]
async fn publish_pointer_then_update() {
    let api = api();
    let name = unique_name("paid-pointer");
    let chunk_a = str_field(&send_json(api.post("/anttp-0/binary/chunk").body(format!("{} a", name)), 201).await, "address").to_string();
    let chunk_b = str_field(&send_json(api.post("/anttp-0/binary/chunk").body(format!("{} b", name)), 201).await, "address").to_string();

    let created = send_json(api.post("/anttp-0/pointer").json(&json!({ "name": name, "content": chunk_a })), 201).await;
    let address = str_field(&created, "address").to_string();
    wait_for_commands(&api).await;

    send_json(api.put(&format!("/anttp-0/pointer/{}", address)).json(&json!({ "name": name, "content": chunk_b })), 200).await;
    wait_for_commands(&api).await;

    let fetched = send_json(api.get(&format!("/anttp-0/pointer/{}", address)), 200).await;
    assert_eq!(str_field(&fetched, "content"), chunk_b);
}

#[tokio::test]
#[ignore = "spends tokens: needs ANTTP_TEST_WALLET_KEY"]
async fn publish_archive_from_memory() {
    // build the archive locally for free, then publish it in one go
    let memory_api = Api::new(server(), "memory");
    let form = Form::new().part("files", Part::bytes(b"paid archive file".to_vec()).file_name("file.txt"));
    let created = send_json(memory_api.post("/anttp-0/multipart/archive").multipart(form), 201).await;
    let address = str_field(&created, "address");

    let api = api();
    let pushed = send_json(api.post(&format!("/anttp-0/archive/{}", address)), 200).await;
    assert_eq!(str_field(&pushed, "address"), address);
    wait_for_commands(&api).await;

    let response = send(api.get(&format!("/{}/file.txt", address)), 200).await;
    assert_eq!(response.text().await.unwrap(), "paid archive file");
}

#[tokio::test]
#[ignore = "spends tokens: needs ANTTP_TEST_WALLET_KEY"]
async fn publish_mutable_pnr() {
    let api = api();
    let name = unique_name("paid-pnr");
    let home = str_field(&send_json(api.post("/anttp-0/binary/chunk").body(format!("{} home", name)), 201).await, "address").to_string();

    send_json(api.post("/anttp-0/pnr/mutable")
        .json(&json!({ "name": name, "records": { "": { "address": home, "record_type": "A", "ttl": 60 } } })), 201).await;
    wait_for_commands(&api).await;

    let resolved = send_json(api.get(&format!("/anttp-0/resolve/{}", name)), 200).await;
    assert_eq!(str_field(&resolved, "content"), home);
}
