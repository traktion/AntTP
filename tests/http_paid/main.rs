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

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use reqwest::multipart::{Form, Part};
use serde_json::{json, Value};
use common::{send, send_json, str_field, unique_name, Api, ServerOptions, TestServer};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Existing tarchive (a blog) and archive on the network, named in the lanes test.
const BLOG_ADDRESS: &str = "c9f7d82c093dcf47b3647a4a5b9ae64dfda038e5dabf3ff4f1f60ffaff870b5b";
const IMIM_ADDRESS: &str = "15df7d1f7cd46d0b1b9f801e79958e1f77c006c84fbe403da710d28690120902";

fn server() -> &'static TestServer {
    common::server(|| {
        let wallet_key = std::env::var("ANTTP_TEST_WALLET_KEY")
            .expect("ANTTP_TEST_WALLET_KEY must be set to a funded wallet private key to run paid tests");
        let mut extra_args = vec![
            "--wallet-private-key".to_string(), wallet_key,
            // random per run, so PNR names are registered in a namespace of their own rather than
            // claimed for good in the public one, and tests can be run again
            "--resolver-seed".to_string(), format!("anttp-http-paid-tests-{}", uuid::Uuid::new_v4()),
        ];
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
///
/// Progress is read from the command list endpoint (`GET /anttp-0/command`) and printed on
/// every poll (shown with `--nocapture`). Returns every list polled, oldest first.
async fn wait_for_commands(api: &Api) -> Vec<Vec<Value>> {
    let started = Instant::now();
    let mut snapshots = Vec::new();
    loop {
        let commands = send_json(api.get("/anttp-0/command"), 200).await;
        let commands = commands.as_array().expect("expected a list of commands").clone();
        println!("{}", progress(started.elapsed(), &commands));
        let failed: Vec<&Value> = commands.iter().filter(|c| c["state"] == "FAILED").collect();
        assert!(failed.is_empty(), "network commands failed: {:?}", failed);
        let finished = commands.iter().all(|c| c["state"] == "COMPLETED" || c["state"] == "ABORTED");
        snapshots.push(commands);
        if finished {
            return snapshots;
        }
        assert!(started.elapsed() < COMMAND_TIMEOUT, "network commands did not finish within {:?}: {:?}", COMMAND_TIMEOUT, snapshots.last());
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

/// One line of progress: the number of commands in each state, and which are running.
fn progress(elapsed: Duration, commands: &[Value]) -> String {
    let count = |state: &str| commands.iter().filter(|c| c["state"] == state).count();
    let running: Vec<&str> = commands.iter()
        .filter(|c| c["state"] == "RUNNING")
        .map(|c| c["name"].as_str().unwrap_or("?"))
        .collect();
    format!("[{:>4}s] commands: {} waiting, {} running {:?}, {} completed, {} aborted, {} failed",
        elapsed.as_secs(), count("WAITING"), count("RUNNING"), running, count("COMPLETED"), count("ABORTED"), count("FAILED"))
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

fn now_millis() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64
}

fn millis(command: &Value, field: &str) -> u64 {
    command[field].as_u64().unwrap_or_else(|| panic!("command has no [{}]: {}", field, command))
}

/// Registers a mutable PNR name whose root record points at `address`.
async fn create_pnr(api: &Api, name: &str, address: &str) {
    send_json(api.post("/anttp-0/pnr/mutable")
        .json(&json!({ "name": name, "records": { "": { "address": address, "record_type": "A", "ttl": 60 } } })), 201).await;
}

/// Publishes a large upload, PNR names, chunks and a pointer at once, so each type of command
/// runs on its own lane, then re-uploads a downloaded tarchive behind the large upload.
///
/// The large upload is the release binary (about 20 chunks): build it first with
/// `cargo build --release`.
#[tokio::test]
#[ignore = "spends tokens: needs ANTTP_TEST_WALLET_KEY"]
async fn publish_types_on_their_own_lanes() {
    let api = api();
    let started_at = now_millis();

    // large upload: whole uploads run on the bulk lane
    let binary_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target/release/anttp");
    let binary = std::fs::read(&binary_path)
        .unwrap_or_else(|e| panic!("cannot read [{:?}] ({}): run `cargo build --release` first", binary_path, e));
    let form = Form::new().part("files", Part::bytes(binary.clone()).file_name("anttp"));
    let binary_archive = str_field(&send_json(api.post("/anttp-0/multipart/archive").multipart(form), 201).await, "address").to_string();

    // smaller writes, queued behind the large upload: each key runs on a keyed lane
    create_pnr(&api, "traktion-blog", BLOG_ADDRESS).await;
    create_pnr(&api, "imim", IMIM_ADDRESS).await;
    let name = unique_name("paid-lanes");
    let chunk_a = str_field(&send_json(api.post("/anttp-0/binary/chunk").body(format!("{} a", name)), 201).await, "address").to_string();
    let chunk_b = str_field(&send_json(api.post("/anttp-0/binary/chunk").body(format!("{} b", name)), 201).await, "address").to_string();
    let pointer = str_field(&send_json(api.post("/anttp-0/pointer").json(&json!({ "name": name, "content": chunk_a })), 201).await, "address").to_string();
    // same pointer again: must run after its creation, on the same lane
    send_json(api.put(&format!("/anttp-0/pointer/{}", pointer)).json(&json!({ "name": name, "content": chunk_b })), 200).await;

    // download the blog through its new name, as a tarchive (from the network: reads are free)
    let blog_tar = send(api.get("/anttp-0/binary/public_data/traktion-blog"), 200).await.bytes().await.unwrap();
    let blog_by_address = send(api.get(&format!("/anttp-0/binary/public_data/{}", BLOG_ADDRESS)), 200).await.bytes().await.unwrap();
    assert!(blog_tar == blog_by_address, "blog downloaded by name differs from the blog at its address");
    assert!(blog_tar.len() > 262 && &blog_tar[257..262] == b"ustar", "blog is not a tarchive");

    // re-upload it: queued on the bulk lane, behind the large upload
    let reuploaded = str_field(&send_json(api.post("/anttp-0/public_data/traktion-blog"), 200).await, "address").to_string();
    println!("blog re-uploaded at [{}] (originally [{}])", reuploaded, BLOG_ADDRESS);

    let snapshots = wait_for_commands(&api).await;

    // seen live through the command list: a smaller write sent after the large upload had
    // completed while the large upload was still running
    let id_of = |command: &Value| command["id"].as_str().unwrap().to_string();
    let first_upload = snapshots.iter().flatten()
        .filter(|c| c["name"] == "CreatePublicDataCommand" && millis(c, "waiting_at") >= started_at)
        .min_by_key(|c| millis(c, "waiting_at"))
        .expect("large upload not in the command list");
    let (upload_id, upload_waiting_at) = (id_of(first_upload), millis(first_upload, "waiting_at"));
    let seen_in_parallel = snapshots.iter().any(|commands| {
        commands.iter().any(|c| id_of(c) == upload_id && c["state"] == "RUNNING")
            && commands.iter().any(|c| c["name"] != "CreatePublicDataCommand" && c["state"] == "COMPLETED"
                && millis(c, "waiting_at") > upload_waiting_at)
    });
    assert!(seen_in_parallel, "the command list never showed a smaller write completed while the large upload was running");

    // every type ran, and smaller writes finished while the large upload was still running
    let commands = send_json(api.get("/anttp-0/command"), 200).await;
    let commands: Vec<&Value> = commands.as_array().unwrap().iter()
        .filter(|c| millis(c, "waiting_at") >= started_at)
        .collect();
    let named = |name: &str| commands.iter().copied().filter(|c| c["name"] == name).collect::<Vec<&Value>>();
    let uploads = named("CreatePublicDataCommand");
    assert_eq!(uploads.len(), 2, "expected the large upload and the blog re-upload: {:?}", commands);
    assert!(named("CreateChunkCommand").len() >= 4, "expected 2 chunks and 2 PNR zones: {:?}", commands);
    assert!(named("CreatePointerCommand").len() >= 3, "expected 1 pointer and 2 PNR personal pointers: {:?}", commands);
    assert_eq!(named("UpdatePointerCommand").len(), 1, "{:?}", commands);
    assert_eq!(named("FinalizePointerCommand").len(), 2, "expected 2 PNR resolver transfers: {:?}", commands);

    let large_upload = uploads[0];
    let finished_alongside = commands.iter()
        .filter(|c| c["name"] != "CreatePublicDataCommand"
            && millis(c, "waiting_at") > millis(large_upload, "waiting_at")
            && millis(c, "terminated_at") < millis(large_upload, "terminated_at"))
        .count();
    assert!(finished_alongside > 0, "no write finished while the large upload ran: lanes did not run in parallel: {:?}", commands);
    // the re-upload shares the bulk lane, so it ran after the large upload
    assert!(millis(uploads[1], "running_at") >= millis(large_upload, "terminated_at"), "{:?}", uploads);

    // the pointer update ran after its creation
    let pointer_commands: Vec<&Value> = commands.iter().copied()
        .filter(|c| c["properties"].as_array().unwrap().iter().any(|p| p["value"] == pointer))
        .collect();
    assert_eq!(pointer_commands.len(), 2, "{:?}", pointer_commands);
    assert!(millis(pointer_commands[1], "running_at") >= millis(pointer_commands[0], "terminated_at"), "{:?}", pointer_commands);

    // everything reads back
    let response = send(api.get(&format!("/{}/anttp", binary_archive)), 200).await;
    let body = response.bytes().await.unwrap();
    assert!(body.as_ref() == binary.as_slice(), "large upload content differs");
    for (name, address) in [("traktion-blog", BLOG_ADDRESS), ("imim", IMIM_ADDRESS)] {
        let resolved = send_json(api.get(&format!("/anttp-0/resolve/{}", name)), 200).await;
        assert_eq!(str_field(&resolved, "content"), address);
    }
    let fetched = send_json(api.get(&format!("/anttp-0/pointer/{}", pointer)), 200).await;
    assert_eq!(str_field(&fetched, "content"), chunk_b);
    let reuploaded_tar = send(api.get(&format!("/anttp-0/binary/public_data/{}", reuploaded)), 200).await.bytes().await.unwrap();
    assert!(reuploaded_tar == blog_tar, "re-uploaded blog differs");
}
