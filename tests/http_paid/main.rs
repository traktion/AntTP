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
use ant_core::data::{Client, ClientConfig};
use anttp::config::anttp_config::AntTpConfig;
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use clap::Parser;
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
/// Progress is read from the command list endpoint (`GET http://v1.rest.api/command`) and printed on
/// every poll (shown with `--nocapture`). Returns every list polled, oldest first.
async fn wait_for_commands(api: &Api) -> Vec<Vec<Value>> {
    let started = Instant::now();
    let mut snapshots = Vec::new();
    loop {
        let commands = send_json(api.get("http://v1.rest.api/command"), 200).await;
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

/// Checks that a write returned `count` command IDs, and that each is listed straight away, so a
/// client can follow it.
async fn assert_commands_listed(api: &Api, response: &Value, count: usize) {
    let ids: Vec<&str> = response["command_ids"].as_array()
        .unwrap_or_else(|| panic!("expected command IDs in {}", response))
        .iter().map(|id| id.as_str().expect("command IDs are strings")).collect();
    assert_eq!(ids.len(), count, "unexpected command IDs in {}", response);
    let commands = send_json(api.get("http://v1.rest.api/command"), 200).await;
    for id in ids {
        assert!(commands.as_array().unwrap().iter().any(|c| c["id"] == id), "command [{}] is not listed", id);
    }
}

/// One line of progress: the number of commands in each state, and which are running, at what stage.
fn progress(elapsed: Duration, commands: &[Value]) -> String {
    let count = |state: &str| commands.iter().filter(|c| c["state"] == state).count();
    let running: Vec<String> = commands.iter()
        .filter(|c| c["state"] == "RUNNING")
        .map(|c| format!("{}: {}", c["name"].as_str().unwrap_or("?"), c["stage"].as_str().unwrap_or("?")))
        .collect();
    format!("[{:>4}s] commands: {} waiting, {} running {:?}, {} completed, {} aborted, {} failed",
        elapsed.as_secs(), count("WAITING"), count("RUNNING"), running, count("COMPLETED"), count("ABORTED"), count("FAILED"))
}

#[tokio::test]
#[ignore = "spends tokens: needs ANTTP_TEST_WALLET_KEY"]
async fn publish_chunk() {
    let api = api();
    let content = format!("paid chunk {}", unique_name("chunk"));
    let created = send_json(api.post("http://v1.rest.api/chunk")
        .json(&json!({ "content": BASE64_STANDARD.encode(&content) })), 201).await;
    assert_commands_listed(&api, &created, 1).await;
    wait_for_commands(&api).await;

    let response = send(api.get(&format!("http://v1.rest.api/binary/chunk/{}", str_field(&created, "address"))), 200).await;
    assert_eq!(response.text().await.unwrap(), content);
}

#[tokio::test]
#[ignore = "spends tokens: needs ANTTP_TEST_WALLET_KEY"]
async fn publish_public_data() {
    let api = api();
    let content = format!("paid public data {}", unique_name("data"));
    let created = send_json(api.post("http://v1.rest.api/binary/public_data").body(content.clone()), 201).await;
    assert_commands_listed(&api, &created, 1).await;
    wait_for_commands(&api).await;

    let response = send(api.get(&format!("http://v1.rest.api/binary/public_data/{}", str_field(&created, "address"))), 200).await;
    assert_eq!(response.text().await.unwrap(), content);

    // the server's cache holds everything it uploads, so check the network has it all too
    let downloaded = download_from_network(str_field(&created, "address")).await;
    assert_eq!(downloaded, content.as_bytes());
}

#[tokio::test]
#[ignore = "spends tokens: needs ANTTP_TEST_WALLET_KEY"]
async fn publish_pointer_then_update() {
    let api = api();
    let name = unique_name("paid-pointer");
    let chunk_a = str_field(&send_json(api.post("http://v1.rest.api/binary/chunk").body(format!("{} a", name)), 201).await, "address").to_string();
    let chunk_b = str_field(&send_json(api.post("http://v1.rest.api/binary/chunk").body(format!("{} b", name)), 201).await, "address").to_string();

    let created = send_json(api.post("http://v1.rest.api/pointer").json(&json!({ "name": name, "content": chunk_a })), 201).await;
    let address = str_field(&created, "address").to_string();
    assert_commands_listed(&api, &created, 1).await;
    wait_for_commands(&api).await;

    send_json(api.put(&format!("http://v1.rest.api/pointer/{}", address)).json(&json!({ "name": name, "content": chunk_b })), 200).await;
    wait_for_commands(&api).await;

    let fetched = send_json(api.get(&format!("http://v1.rest.api/pointer/{}", address)), 200).await;
    assert_eq!(str_field(&fetched, "content"), chunk_b);
}

#[tokio::test]
#[ignore = "spends tokens: needs ANTTP_TEST_WALLET_KEY"]
async fn publish_archive_from_memory() {
    // build the archive locally for free, then publish it in one go
    let memory_api = Api::new(server(), "memory");
    let form = Form::new().part("files", Part::bytes(b"paid archive file".to_vec()).file_name("file.txt"));
    let created = send_json(memory_api.post("http://v1.rest.api/multipart/archive").multipart(form), 201).await;
    let address = str_field(&created, "address");

    let api = api();
    let pushed = send_json(api.post(&format!("http://v1.rest.api/archive/{}", address)), 200).await;
    assert_eq!(str_field(&pushed, "address"), address);
    assert_commands_listed(&api, &pushed, 1).await;
    wait_for_commands(&api).await;

    let response = send(api.get(&format!("/{}/file.txt", address)), 200).await;
    assert_eq!(response.text().await.unwrap(), "paid archive file");
}

#[tokio::test]
#[ignore = "spends tokens: needs ANTTP_TEST_WALLET_KEY"]
async fn publish_mutable_pnr() {
    let api = api();
    let name = unique_name("paid-pnr");
    let home = str_field(&send_json(api.post("http://v1.rest.api/binary/chunk").body(format!("{} home", name)), 201).await, "address").to_string();

    let created = send_json(api.post("http://v1.rest.api/pnr/mutable")
        .json(&json!({ "name": name, "records": { "": { "address": home, "record_type": "A", "ttl": 60 } } })), 201).await;
    // the zone chunk, the personal pointer and the public resolver pointer
    assert_commands_listed(&api, &created, 3).await;
    wait_for_commands(&api).await;

    let resolved = send_json(api.get(&format!("http://v1.rest.api/resolve/{}", name)), 200).await;
    assert_eq!(str_field(&resolved, "content"), home);
}

/// Downloads public data with a client of its own, bypassing the server and its cache. Finds the
/// data from its address alone, so the root data map must be on the network too.
async fn download_from_network(address: &str) -> Vec<u8> {
    let peers = ant_core::config::load_bootstrap_peers().unwrap().expect("no bootstrap peers configured");
    let client = Client::connect(&peers, ClientConfig::default()).await.unwrap();
    let address: [u8; 32] = hex::decode(address).unwrap().try_into().unwrap();
    let data_map = client.data_map_fetch(&address).await.expect("root data map is not on the network");
    client.data_download(&data_map).await.unwrap().to_vec()
}

fn now_millis() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64
}

fn millis(command: &Value, field: &str) -> u64 {
    command[field].as_u64().unwrap_or_else(|| panic!("command has no [{}]: {}", field, command))
}

/// Registers a mutable PNR name whose root record points at `address`.
async fn create_pnr(api: &Api, name: &str, address: &str) {
    send_json(api.post("http://v1.rest.api/pnr/mutable")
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
    let mut binary = std::fs::read(&binary_path)
        .unwrap_or_else(|e| panic!("cannot read [{:?}] ({}): run `cargo build --release` first", binary_path, e));
    // makes some chunks new on every run, so there is always something to pay for
    binary.extend_from_slice(unique_name("paid-large").as_bytes());
    let form = Form::new().part("files", Part::bytes(binary.clone()).file_name("anttp"));
    let binary_archive = str_field(&send_json(api.post("http://v1.rest.api/multipart/archive").multipart(form), 201).await, "address").to_string();

    // smaller writes, queued behind the large upload: each key runs on a keyed lane
    create_pnr(&api, "traktion-blog", BLOG_ADDRESS).await;
    create_pnr(&api, "imim", IMIM_ADDRESS).await;
    let name = unique_name("paid-lanes");
    let chunk_a = str_field(&send_json(api.post("http://v1.rest.api/binary/chunk").body(format!("{} a", name)), 201).await, "address").to_string();
    let chunk_b = str_field(&send_json(api.post("http://v1.rest.api/binary/chunk").body(format!("{} b", name)), 201).await, "address").to_string();
    let pointer = str_field(&send_json(api.post("http://v1.rest.api/pointer").json(&json!({ "name": name, "content": chunk_a })), 201).await, "address").to_string();
    // same pointer again: must run after its creation, on the same lane
    send_json(api.put(&format!("http://v1.rest.api/pointer/{}", pointer)).json(&json!({ "name": name, "content": chunk_b })), 200).await;

    // download the blog through its new name, as a tarchive (from the network: reads are free)
    let blog_tar = send(api.get("http://v1.rest.api/binary/public_data/traktion-blog"), 200).await.bytes().await.unwrap();
    let blog_by_address = send(api.get(&format!("http://v1.rest.api/binary/public_data/{}", BLOG_ADDRESS)), 200).await.bytes().await.unwrap();
    assert!(blog_tar == blog_by_address, "blog downloaded by name differs from the blog at its address");
    assert!(blog_tar.len() > 262 && &blog_tar[257..262] == b"ustar", "blog is not a tarchive");

    // re-upload it: queued on the bulk lane, behind the large upload
    let reuploaded = str_field(&send_json(api.post("http://v1.rest.api/public_data/traktion-blog"), 200).await, "address").to_string();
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
    let commands = send_json(api.get("http://v1.rest.api/command"), 200).await;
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
    // the upload's chunks were all stored, in batches, on the bulk queue
    assert_eq!(large_upload["queue"]["type"], "BULK", "{:?}", large_upload);
    let chunks = &large_upload["payload"]["chunks"];
    assert_eq!((&large_upload["progress"]["stored"], &large_upload["progress"]["total"]), (chunks, chunks), "{:?}", large_upload);
    assert!(!large_upload["batch_ids"].as_array().unwrap().is_empty(), "{:?}", large_upload);
    assert!(named("CreateChunkCommand").iter().all(|c| c["queue"]["type"] == "UNORDERED"), "{:?}", commands);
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
        .filter(|c| c["payload"]["address"] == pointer)
        .collect();
    assert_eq!(pointer_commands.len(), 2, "{:?}", pointer_commands);
    assert!(millis(pointer_commands[1], "running_at") >= millis(pointer_commands[0], "terminated_at"), "{:?}", pointer_commands);

    // everything reads back
    let response = send(api.get(&format!("/{}/anttp", binary_archive)), 200).await;
    let body = response.bytes().await.unwrap();
    assert!(body.as_ref() == binary.as_slice(), "large upload content differs");
    for (name, address) in [("traktion-blog", BLOG_ADDRESS), ("imim", IMIM_ADDRESS)] {
        let resolved = send_json(api.get(&format!("http://v1.rest.api/resolve/{}", name)), 200).await;
        assert_eq!(str_field(&resolved, "content"), address);
    }
    let fetched = send_json(api.get(&format!("http://v1.rest.api/pointer/{}", pointer)), 200).await;
    assert_eq!(str_field(&fetched, "content"), chunk_b);
    let reuploaded_tar = send(api.get(&format!("http://v1.rest.api/binary/public_data/{}", reuploaded)), 200).await.bytes().await.unwrap();
    assert!(reuploaded_tar == blog_tar, "re-uploaded blog differs");
}

/// Creates several pointers at once on separate lanes, then updates one, finalizes another and
/// registers a mutable PNR name (a personal pointer, plus the resolver pointer transferred to
/// it). Each pointer write holds the wallet lock only while paying, so the lanes quote and store
/// in parallel and only their payments take turns.
///
/// Spends 10 pointer writes and 1 chunk. Pointers target existing network data, so no target
/// chunks are paid for.
#[tokio::test]
#[ignore = "spends tokens: needs ANTTP_TEST_WALLET_KEY"]
async fn publish_pointers_paying_one_at_a_time() {
    let api = api();
    let base = unique_name("paid-split");
    let names: Vec<String> = (0..6).map(|i| format!("{}-{}", base, i)).collect();

    // six creates at once: one lane per pointer address
    let started = Instant::now();
    let mut addresses = Vec::new();
    for name in &names {
        let created = send_json(api.post("http://v1.rest.api/pointer").json(&json!({ "name": name, "content": BLOG_ADDRESS })), 201).await;
        addresses.push(str_field(&created, "address").to_string());
    }
    wait_for_commands(&api).await;
    println!("6 pointers created in {:?}", started.elapsed());

    // an update and a finalize, on different lanes, plus a mutable PNR name
    let started = Instant::now();
    send_json(api.put(&format!("http://v1.rest.api/pointer/{}", addresses[0])).json(&json!({ "name": names[0], "content": IMIM_ADDRESS })), 200).await;
    send_json(api.put(&format!("http://v1.rest.api/pointer/{}", addresses[1])).json(&json!({ "name": names[1], "content": IMIM_ADDRESS, "is_final": true })), 200).await;
    let pnr_name = unique_name("paid-split-pnr");
    create_pnr(&api, &pnr_name, BLOG_ADDRESS).await;
    wait_for_commands(&api).await;
    println!("update, finalize and PNR name done in {:?}", started.elapsed());

    for (address, content) in [(&addresses[0], IMIM_ADDRESS), (&addresses[1], IMIM_ADDRESS), (&addresses[2], BLOG_ADDRESS)] {
        let fetched = send_json(api.get(&format!("http://v1.rest.api/pointer/{}", address)), 200).await;
        assert_eq!(str_field(&fetched, "content"), content, "pointer [{}]", address);
    }
    let resolved = send_json(api.get(&format!("http://v1.rest.api/resolve/{}", pnr_name)), 200).await;
    assert_eq!(str_field(&resolved, "content"), BLOG_ADDRESS);
}

/// Creates three pointers at once, one lane each. With `RUST_LOG=anttp=debug`, the logs show each
/// lane waiting for the wallet only to pay, while quotes and stores run in parallel.
///
/// Spends 3 pointer writes.
#[tokio::test]
#[ignore = "spends tokens: needs ANTTP_TEST_WALLET_KEY"]
async fn publish_pointers_at_once() {
    let api = api();
    let base = unique_name("paid-at-once");
    let started = Instant::now();
    let mut addresses = Vec::new();
    for i in 0..3 {
        let created = send_json(api.post("http://v1.rest.api/pointer").json(&json!({ "name": format!("{}-{}", base, i), "content": BLOG_ADDRESS })), 201).await;
        addresses.push(str_field(&created, "address").to_string());
    }
    wait_for_commands(&api).await;
    println!("3 pointers created in {:?}", started.elapsed());
    for address in &addresses {
        let fetched = send_json(api.get(&format!("http://v1.rest.api/pointer/{}", address)), 200).await;
        assert_eq!(str_field(&fetched, "content"), BLOG_ADDRESS, "pointer [{}]", address);
    }
}

/// Publishes 8 chunks at once, cut from the release binary, so they are gathered into one batch
/// and paid for in one transaction (check the wallet's transaction count: one payment, not 8).
/// Each chunk starts with a unique prefix, so a run never finds them already stored.
///
/// Spends 8 chunk writes (about 1 MiB each). Build the release binary first with
/// `cargo build --release`.
#[tokio::test]
#[ignore = "spends tokens: needs ANTTP_TEST_WALLET_KEY"]
async fn publish_chunks_in_one_payment() {
    const CHUNK_COUNT: usize = 8;
    const CHUNK_SIZE: usize = 1024 * 1024;
    let binary_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target/release/anttp");
    let binary = std::fs::read(&binary_path)
        .unwrap_or_else(|e| panic!("cannot read [{:?}] ({}): run `cargo build --release` first", binary_path, e));
    assert!(binary.len() >= CHUNK_COUNT * CHUNK_SIZE, "release binary is too small");

    let api = api();
    let prefix = unique_name("paid-batch");
    let started = Instant::now();
    let mut chunks = Vec::new();
    for piece in binary.chunks(CHUNK_SIZE).take(CHUNK_COUNT) {
        let mut content = format!("{} {}\n", prefix, chunks.len()).into_bytes();
        content.extend_from_slice(&piece[..CHUNK_SIZE - content.len()]);
        let created = send_json(api.post("http://v1.rest.api/binary/chunk").body(content.clone()), 201).await;
        chunks.push((str_field(&created, "address").to_string(), content));
    }
    wait_for_commands(&api).await;
    println!("{} chunks published in {:?}", CHUNK_COUNT, started.elapsed());

    for (address, content) in &chunks {
        let response = send(api.get(&format!("http://v1.rest.api/binary/chunk/{}", address)), 200).await;
        assert!(response.bytes().await.unwrap().as_ref() == content.as_slice(), "chunk [{}] content differs", address);
    }
}

const KILLED_SERVER_DIRECTORY: &str = "ANTTP_TEST_KILLED_SERVER_DIRECTORY";
const KILLED_SERVER_ADDRESS: &str = "ANTTP_TEST_KILLED_SERVER_ADDRESS";

/// Not a test: the AntTP process that [`resume_public_data_after_kill`] kills. The wallet key is
/// read from the environment, so it never shows up in a list of processes.
#[test]
#[ignore = "only run by resume_public_data_after_kill"]
fn killed_server_process() {
    let (Ok(directory), Ok(address)) = (std::env::var(KILLED_SERVER_DIRECTORY), std::env::var(KILLED_SERVER_ADDRESS)) else { return };
    env_logger::Builder::new().parse_filters("warn,anttp=info").init();
    let mut args = vec![
        "anttp".to_string(),
        "--listen-address".to_string(), address,
        "--https-listen-address".to_string(), "127.0.0.1:0".to_string(),
        "--grpc-disabled".to_string(),
        "--map-cache-directory".to_string(), format!("{}/cache", directory),
        "--immutable-disk-cache-size".to_string(), "0".to_string(),
        "--queue-directory".to_string(), format!("{}/queue", directory),
        "--wallet-private-key".to_string(), std::env::var("ANTTP_TEST_WALLET_KEY").expect("ANTTP_TEST_WALLET_KEY must be set"),
    ];
    if let Ok(evm_network) = std::env::var("ANTTP_TEST_EVM_NETWORK") {
        args.extend(["--evm-network".to_string(), evm_network]);
    }
    let config = AntTpConfig::try_parse_from(args).expect("invalid server config");
    actix_web::rt::System::new().block_on(anttp::run_server(config)).unwrap();
}

/// An AntTP process that is killed when dropped, and the lines it logs.
struct ServerProcess {
    process: std::process::Child,
    log: std::sync::mpsc::Receiver<String>,
}

impl ServerProcess {
    async fn start(directory: &std::path::Path) -> (Self, TestServer) {
        let address = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().to_string();
        let mut process = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["killed_server_process", "--exact", "--ignored", "--nocapture"])
            .env(KILLED_SERVER_DIRECTORY, directory).env(KILLED_SERVER_ADDRESS, &address)
            .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped())
            .spawn().unwrap();
        let (sender, log) = std::sync::mpsc::channel();
        let lines = std::io::BufRead::lines(std::io::BufReader::new(process.stderr.take().unwrap()));
        std::thread::spawn(move || lines.map_while(Result::ok).try_for_each(|line| sender.send(line)));
        let server = Self { process, log };
        for _ in 0..300 {
            if std::net::TcpStream::connect(&address).is_ok() {
                return (server, TestServer { base_url: format!("http://{}", address) });
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("server did not start");
    }

    /// The transaction in a line that says chunks were paid for.
    fn payment(line: &str) -> Option<String> {
        let (_, rest) = line.split_once("paid for [")?.1.split_once("in transaction [")?;
        Some(rest.split(']').next()?.to_string())
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        // SIGKILL on Unix, so nothing is cleaned up
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "spends tokens: needs ANTTP_TEST_WALLET_KEY"]
async fn resume_public_data_after_kill() {
    let directory = tempfile::tempdir().unwrap();
    let queued = |kind: &str| std::fs::read_dir(directory.path().join("queue").join(kind)).unwrap().count();
    let content = format!("paid public data, resumed {}", unique_name("data"));

    let (process, server) = ServerProcess::start(directory.path()).await;
    let created = send_json(Api::new(&server, "network").post("http://v1.rest.api/binary/public_data").body(content.clone()), 201).await;
    let address = str_field(&created, "address").to_string();
    let paid = loop {
        let line = process.log.recv_timeout(Duration::from_secs(300)).expect("nothing was paid for");
        println!("first run: {}", line);
        if let Some(transaction) = ServerProcess::payment(&line) {
            break transaction;
        }
    };
    drop(process);
    println!("killed after paying in [{}]: [{}] commands, [{}] chunks and [{}] batches left", paid, queued("commands"), queued("chunks"), queued("batches"));
    assert_eq!((queued("commands"), queued("batches")), (1, 1), "killed too late to have anything to resume");

    let (process, server) = ServerProcess::start(directory.path()).await;
    let api = Api::new(&server, "network");
    // the cache is gone, so this comes from the queue
    let response = send(api.get(&format!("http://v1.rest.api/binary/public_data/{}", address)), 200).await;
    assert_eq!(response.text().await.unwrap(), content);
    let commands = wait_for_commands(&api).await.pop().unwrap();
    assert_eq!(commands.len(), 1);
    assert_eq!(commands[0]["state"], "COMPLETED");

    let lines: Vec<String> = process.log.try_iter().collect();
    lines.iter().for_each(|line| println!("second run: {}", line));
    // a payment that was not confirmed on disk yet is looked up again, but must be the same one
    let others: Vec<String> = lines.iter().filter_map(|line| ServerProcess::payment(line)).filter(|transaction| *transaction != paid).collect();
    assert!(others.is_empty(), "paid again: {:?}", others);
    assert_eq!((queued("commands"), queued("chunks"), queued("batches")), (0, 0, 0));
    assert_eq!(download_from_network(&address).await, content.as_bytes());
}
