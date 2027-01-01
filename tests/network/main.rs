//! Network tests, which publish data to a network. They run on a local devnet, where it costs
//! nothing, and are ignored by default as they need one. This starts a devnet, runs them and stops it:
//!
//! ```text
//! devnet/test.sh
//! ```
//!
//! To run them on a public network, which spends tokens, name it and give a funded wallet key through
//! the environment. Never commit a wallet key.
//!
//! ```text
//! ANTTP_TEST_EVM_NETWORK=evm-arbitrum-one ANTTP_TEST_WALLET_KEY=<private key> \
//!     cargo test --test network -- --ignored --test-threads 1
//! ```
#[path = "../common/mod.rs"]
mod common;

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use ant_core::data::{ml_dsa_65, pointer_address, Client, ClientConfig, Pointer, PointerTarget, PointerTargetKind, FINAL_COUNTER};
use anttp::config::anttp_config::AntTpConfig;
use anttp::config::target_network::TargetNetwork;
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use clap::Parser;
use evmlib::wallet::journal::{PaymentRequest, PaymentStatus};
use evmlib::wallet::Wallet;
use reqwest::multipart::{Form, Part};
use serde_json::{json, Value};
use common::{call_tool, mcp_client, send, send_json, str_field, unique_name, Api, ServerOptions, TestServer};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// How often to check whether commands have finished. Short enough to see writes overlap on a devnet.
const POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Addresses for pointers and names to point at. Nothing needs to be stored there.
const TARGET_A: &str = "c9f7d82c093dcf47b3647a4a5b9ae64dfda038e5dabf3ff4f1f60ffaff870b5b";
const TARGET_B: &str = "15df7d1f7cd46d0b1b9f801e79958e1f77c006c84fbe403da710d28690120902";

/// The options that choose the network: a devnet, unless a public network is named.
fn network_args() -> Vec<String> {
    if let Ok(evm_network) = std::env::var("ANTTP_TEST_EVM_NETWORK") {
        let wallet_key = std::env::var("ANTTP_TEST_WALLET_KEY")
            .expect("ANTTP_TEST_WALLET_KEY must be set to a funded wallet private key to run these tests on a public network");
        return vec!["--evm-network".to_string(), evm_network, "--wallet-private-key".to_string(), wallet_key];
    }
    let manifest = std::env::var("ANTTP_TEST_DEVNET_MANIFEST")
        .unwrap_or_else(|_| concat!(env!("CARGO_MANIFEST_DIR"), "/target/devnet-manifest.json").to_string());
    assert!(std::path::Path::new(&manifest).exists(), "no devnet manifest at [{}]: run these tests with devnet/test.sh", manifest);
    vec!["--devnet-manifest".to_string(), manifest]
}

fn server() -> &'static TestServer {
    common::server(|| {
        let mut extra_args = network_args();
        // random per run, so PNR names are registered in a namespace of their own rather than
        // claimed for good in the public one, and tests can be run again
        extra_args.extend(["--resolver-seed".to_string(), format!("anttp-network-tests-{}", uuid::Uuid::new_v4())]);
        ServerOptions { name: "network", extra_args }
    })
}

/// A server of its own on the network, with the app key of `seed`, as AntTP is run with each key
/// of an identity in turn. Cached pointers expire at once, so a stale "not found" would be seen.
fn server_with_seed(name: &'static str, seed: &str) -> TestServer {
    let mut extra_args = network_args();
    extra_args.extend(["--app-private-seed".to_string(), seed.to_string(), "--cached-mutable-ttl".to_string(), "0".to_string()]);
    common::start_server(ServerOptions { name, extra_args })
}

/// Content that is never already stored, and does not compress.
fn random_bytes(size: usize) -> Vec<u8> {
    let mut bytes = vec![0u8; size];
    rand::fill(&mut bytes[..]);
    bytes
}

/// Client that publishes to the network.
fn api() -> Api {
    Api::new(server(), "network")
}

/// Waits until every queued network command has finished, failing if any failed. Aborted
/// commands were skipped as repeats of the command before them, so they count as finished.
///
/// Progress is read from the command list endpoint (`GET http://v1.rest.api/commands`) and printed
/// when it changes (shown with `--nocapture`). Returns every list polled, oldest first.
async fn wait_for_commands(api: &Api) -> Vec<Vec<Value>> {
    let started = Instant::now();
    let mut snapshots = Vec::new();
    let mut last_progress = String::new();
    loop {
        let list = send_json(api.get("http://v1.rest.api/commands?order=asc&limit=1000"), 200).await;
        let commands = list["items"].as_array().expect("expected a list of commands").clone();
        assert_eq!(list["total"], commands.len(), "there are more commands than fit on a page");
        let progress = progress(&commands);
        if progress != last_progress {
            println!("[{:>4}s] {}", started.elapsed().as_secs(), progress);
            last_progress = progress;
        }
        let failed: Vec<&Value> = commands.iter().filter(|c| c["state"] == "FAILED").collect();
        assert!(failed.is_empty(), "network commands failed: {:?}", failed);
        let finished = commands.iter().all(|c| c["state"] == "COMPLETED" || c["state"] == "ABORTED");
        snapshots.push(commands);
        if finished {
            return snapshots;
        }
        assert!(started.elapsed() < COMMAND_TIMEOUT, "network commands did not finish within {:?}: {:?}", COMMAND_TIMEOUT, snapshots.last());
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// Checks that a write returned `count` command IDs, and that each is listed straight away, so a
/// client can follow it.
async fn assert_commands_listed(api: &Api, response: &Value, count: usize) {
    let ids: Vec<&str> = response["command_ids"].as_array()
        .unwrap_or_else(|| panic!("expected command IDs in {}", response))
        .iter().map(|id| id.as_str().expect("command IDs are strings")).collect();
    assert_eq!(ids.len(), count, "unexpected command IDs in {}", response);
    for id in ids {
        let command = send_json(api.get(&format!("http://v1.rest.api/commands/{}", id)), 200).await;
        assert_eq!(command["id"], id);
    }
}

/// One line of progress: the number of commands in each state, and which are running, at what stage.
fn progress(commands: &[Value]) -> String {
    let count = |state: &str| commands.iter().filter(|c| c["state"] == state).count();
    let running: Vec<String> = commands.iter()
        .filter(|c| c["state"] == "RUNNING")
        .map(|c| format!("{}: {}", c["name"].as_str().unwrap_or("?"), c["stage"].as_str().unwrap_or("?")))
        .collect();
    format!("commands: {} waiting, {} running {:?}, {} completed, {} aborted, {} failed",
        count("WAITING"), count("RUNNING"), running, count("COMPLETED"), count("ABORTED"), count("FAILED"))
}

#[tokio::test]
#[ignore = "needs a devnet: run devnet/test.sh"]
async fn publish_chunk() {
    let api = api();
    let content = format!("paid chunk {}", unique_name("chunk"));
    let created = send_json(api.post("http://v1.rest.api/chunks")
        .json(&json!({ "content": BASE64_STANDARD.encode(&content) })), 201).await;
    assert_commands_listed(&api, &created, 1).await;
    wait_for_commands(&api).await;

    let response = send(api.get(&format!("http://v1.rest.api/binary/chunks/{}", str_field(&created, "address"))), 200).await;
    assert_eq!(response.text().await.unwrap(), content);
}

/// REST, MCP and gRPC all find a write by its command ID, with the same details.
#[tokio::test]
#[ignore = "needs a devnet: run devnet/test.sh"]
async fn follow_upload_through_each_api() {
    let api = api();
    let content = format!("followed public data {}", unique_name("data"));
    let created = send_json(api.post("http://v1.rest.api/binary/public_data").body(content), 201).await;
    let (id, address) = (created["command_ids"][0].as_str().unwrap(), str_field(&created, "address"));
    wait_for_commands(&api).await;

    let command = send_json(api.get(&format!("http://v1.rest.api/commands/{}", id)), 200).await;
    assert_eq!((&command["state"], &command["payload"]["address"]), (&json!("COMPLETED"), &json!(address)), "{}", command);

    let mcp = mcp_client(server()).await;
    assert_eq!(call_tool(&mcp, "get_command", json!({ "id": id })).await.unwrap(), command);
    let list = call_tool(&mcp, "get_commands", json!({ "address": address, "state": ["COMPLETED"] })).await.unwrap();
    assert_eq!((&list["items"], &list["total"]), (&json!([command]), &json!(1)));

    #[cfg(not(grpc_disabled))]
    {
        use anttp::grpc::command_handler::command_proto::{CommandState, GetCommandRequest, GetCommandsRequest, QueueType};
        let mut grpc = common::grpc_command_client(server()).await;
        let found = grpc.get_command(GetCommandRequest { id: id.to_string() }).await.unwrap().into_inner();
        assert_eq!((found.id.as_str(), found.state()), (id, CommandState::Completed));
        assert_eq!(found.queue.as_ref().unwrap().r#type(), QueueType::Bulk);
        assert_eq!(found.payload.as_ref().unwrap().address.as_deref(), Some(address));
        assert_eq!(json!(found.batch_ids), command["batch_ids"]);
        assert_eq!(json!(found.updated_at), command["updated_at"]);
        let filters = GetCommandsRequest { address: Some(address.to_string()), state: vec![CommandState::Completed.into()], ..Default::default() };
        let list = grpc.get_commands(filters).await.unwrap().into_inner();
        assert_eq!((list.items, list.total), (vec![found], 1));
    }
}

#[tokio::test]
#[ignore = "needs a devnet: run devnet/test.sh"]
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
#[ignore = "needs a devnet: run devnet/test.sh"]
async fn publish_pointer_then_update() {
    let api = api();
    let name = unique_name("paid-pointer");
    let chunk_a = str_field(&send_json(api.post("http://v1.rest.api/binary/chunks").body(format!("{} a", name)), 201).await, "address").to_string();
    let chunk_b = str_field(&send_json(api.post("http://v1.rest.api/binary/chunks").body(format!("{} b", name)), 201).await, "address").to_string();

    let created = send_json(api.post("http://v1.rest.api/pointers").json(&json!({ "name": name, "content": chunk_a })), 201).await;
    let address = str_field(&created, "address").to_string();
    assert_commands_listed(&api, &created, 1).await;
    wait_for_commands(&api).await;

    send_json(api.put(&format!("http://v1.rest.api/pointers/{}", address)).json(&json!({ "name": name, "content": chunk_b })), 200).await;
    wait_for_commands(&api).await;

    let fetched = send_json(api.get(&format!("http://v1.rest.api/pointers/{}", address)), 200).await;
    assert_eq!(str_field(&fetched, "content"), chunk_b);
}

/// An update of a pointer that isn't on the network must not create, and pay for, one.
#[tokio::test]
#[ignore = "needs a devnet: run devnet/test.sh"]
async fn update_missing_pointer_is_not_found() {
    let api = api();
    let name = unique_name("missing-pointer");
    let url = format!("http://v1.rest.api/pointers/{}", name);
    let create = json!({ "name": name, "content": TARGET_A });
    let created = send_json(api.post("http://v1.rest.api/pointers").header("x-data-seed", "My-Recipes").json(&create), 201).await;
    // updated while its creation is still queued
    let update = json!({ "name": name, "content": TARGET_B });
    let updated = send_json(api.put(&url).header("x-data-seed", "My-Recipes").json(&update), 200).await;
    assert_eq!((&updated["address"], &updated["counter"]), (&created["address"], &json!(1)));
    wait_for_commands(&api).await;

    let count = async || send_json(api.get("http://v1.rest.api/commands"), 200).await["total"].clone();
    let before = count().await;
    for is_final in [false, true] {
        let update = json!({ "name": name, "content": TARGET_A, "is_final": is_final });
        send(api.put(&url).header("x-data-seed", "my-recipe").json(&update), 404).await;
    }
    assert_eq!(count().await, before, "a command was queued");
    send(api.get(&url).header("x-data-seed", "my-recipe"), 404).await;
    let fetched = send_json(api.get(&url).header("x-data-seed", "My-Recipes"), 200).await;
    assert_eq!(str_field(&fetched, "content"), TARGET_B);
}

/// A pointer that was looked up before another instance created it can be updated straight away,
/// although "not found" is still cached.
#[tokio::test]
#[ignore = "needs a devnet: run devnet/test.sh"]
async fn update_pointer_created_by_another_instance() {
    let api = api();
    let name = unique_name("elsewhere");
    let url = format!("http://v1.rest.api/pointers/{}", name);
    let seed = unique_name("shared-seed");
    send(api.get(&url).header("x-data-seed", &seed), 404).await;

    let elsewhere = Api::new(&server_with_seed("elsewhere", &unique_name("elsewhere-app")), "network");
    let create = json!({ "name": name, "content": TARGET_A });
    send_json(elsewhere.post("http://v1.rest.api/pointers").header("x-data-seed", &seed).json(&create), 201).await;
    wait_for_commands(&elsewhere).await;

    let update = json!({ "name": name, "content": TARGET_B });
    let updated = send_json(api.put(&url).header("x-data-seed", &seed).json(&update), 200).await;
    assert_eq!(updated["counter"], 1);
    wait_for_commands(&api).await;
}

/// An archive that is on the network is changed on disk only, then published. The staged chunks must
/// be uploaded, although AntTP has them cached just as it does those that are on the network.
#[tokio::test]
#[ignore = "needs a devnet: run devnet/test.sh"]
async fn publish_staged_changes_to_archive() {
    let (api, local_api) = (api(), Api::new(server(), "disk"));
    let form = Form::new().part("files", Part::bytes(random_bytes(20_000_000)).file_name("large.bin"));
    let first = send_json(api.post("http://v1.rest.api/multipart/archives").multipart(form), 201).await;
    wait_for_commands(&api).await;

    let form = Form::new().part("files", Part::bytes(b"staged".to_vec()).file_name("staged.txt"));
    let staged = send_json(local_api.put(&format!("http://v1.rest.api/multipart/archives/{}", str_field(&first, "address"))).multipart(form), 200).await;
    let address = str_field(&staged, "address");
    let pushed = send_json(api.post(&format!("http://v1.rest.api/archives/{}", address)), 200).await;
    assert_eq!(str_field(&pushed, "address"), address);
    wait_for_commands(&api).await;

    // read without AntTP's cache, so every chunk has to be on the network
    let archive = download_from_network(address).await;
    assert!(archive.len() > 20_000_000);
    assert!(archive.windows(6).any(|bytes| bytes == b"staged"));
}

#[tokio::test]
#[ignore = "needs a devnet: run devnet/test.sh"]
async fn publish_archive_from_disk() {
    // build the archive locally for free, then publish it in one go
    let local_api = Api::new(server(), "disk");
    let form = Form::new().part("files", Part::bytes(b"paid archive file".to_vec()).file_name("file.txt"));
    let created = send_json(local_api.post("http://v1.rest.api/multipart/archives").multipart(form), 201).await;
    let address = str_field(&created, "address");

    let api = api();
    let pushed = send_json(api.post(&format!("http://v1.rest.api/archives/{}", address)), 200).await;
    assert_eq!(str_field(&pushed, "address"), address);
    assert_commands_listed(&api, &pushed, 1).await;
    wait_for_commands(&api).await;

    let response = send(api.get(&format!("/{}/file.txt", address)), 200).await;
    assert_eq!(response.text().await.unwrap(), "paid archive file");
}

#[tokio::test]
#[ignore = "needs a devnet: run devnet/test.sh"]
async fn publish_mutable_pnr() {
    let api = api();
    let name = unique_name("paid-pnr");
    let home = str_field(&send_json(api.post("http://v1.rest.api/binary/chunks").body(format!("{} home", name)), 201).await, "address").to_string();

    let created = send_json(api.post("http://v1.rest.api/pnr/mutable")
        .json(&json!({ "name": name, "records": { "": { "address": home, "record_type": "A", "ttl": 60 } } })), 201).await;
    // the zone chunk, the personal pointer and the public resolver pointer
    assert_commands_listed(&api, &created, 3).await;
    wait_for_commands(&api).await;

    let resolved = send_json(api.get(&format!("http://v1.rest.api/resolve/{}", name)), 200).await;
    assert_eq!(str_field(&resolved, "content"), home);
}

/// Publishes a personal zone, which has no public pointer, then makes it public on purpose.
#[tokio::test]
#[ignore = "needs a devnet: run devnet/test.sh"]
async fn publish_personal_pnr_then_make_it_public() {
    let api = api();
    let name = unique_name("paid-personal-pnr");
    let zone = |address: &str| json!({ "name": name, "records": { "": { "address": address, "record_type": "A", "ttl": 60 } } });

    let created = send_json(api.post("http://v1.rest.api/pnr/mutable").header("x-data-seed", "personal").json(&zone(TARGET_A)), 201).await;
    // the zone chunk and the personal pointer
    assert_commands_listed(&api, &created, 2).await;
    wait_for_commands(&api).await;

    // refused, as it would make the personal zone public
    send(api.post("http://v1.rest.api/pnr/mutable").json(&zone(TARGET_B)), 400).await;

    let public = json!({ "name": name, "content": created["personal_address"], "target_kind": "pointer", "is_final": true });
    send_json(api.post("http://v1.rest.api/pointers").header("x-data-seed", "resolver").json(&public), 201).await;
    wait_for_commands(&api).await;
    let resolved = send_json(api.get(&format!("http://v1.rest.api/resolve/{}", name)), 200).await;
    assert_eq!(str_field(&resolved, "content"), TARGET_A);

    let updated = send_json(api.put(&format!("http://v1.rest.api/pnr/{}", name)).json(&zone(TARGET_B)), 200).await;
    assert_commands_listed(&api, &updated, 2).await;
    wait_for_commands(&api).await;
    let resolved = send_json(api.get(&format!("http://v1.rest.api/resolve/{}", name)), 200).await;
    assert_eq!(str_field(&resolved, "content"), TARGET_B);
}

/// Downloads public data with a client of its own, bypassing the server and its cache. Finds the
/// data from its address alone, so the root data map must be on the network too.
async fn download_from_network(address: &str) -> Vec<u8> {
    let (client, _) = network_client().await;
    let address: [u8; 32] = hex::decode(address).unwrap().try_into().unwrap();
    let data_map = client.data_map_fetch(&address).await.expect("root data map is not on the network");
    client.data_download(&data_map).await.unwrap().to_vec()
}

/// A client of its own, with nothing cached, and the wallet that pays on its network.
async fn network_client() -> (Client, Wallet) {
    let mut config = AntTpConfig::try_parse_from([vec!["anttp".to_string()], network_args()].concat()).unwrap();
    let network = TargetNetwork::select(&mut config).unwrap();
    let client = match network.devnet {
        Some(devnet) => Client::connect_multiaddrs(&devnet.bootstrap_peers,
            ClientConfig { allow_loopback: devnet.allow_loopback, ..ClientConfig::default() }).await.unwrap(),
        None => {
            let peers = ant_core::config::load_bootstrap_peers().unwrap().expect("no bootstrap peers configured");
            Client::connect(&peers, ClientConfig::default()).await.unwrap()
        }
    };
    let wallet = Wallet::new_from_private_key(network.evm_network.clone(), &config.wallet_private_key).unwrap();
    (client.with_evm_network(network.evm_network), wallet)
}

/// Nodes accept a chunk, a pointer and a final pointer that were all paid for in one transaction,
/// before any of them was stored. This is how the three records of a mutable PNR name are laid out.
#[tokio::test]
#[ignore = "needs a devnet: run devnet/test.sh"]
async fn pay_for_chunk_and_pointers_in_one_transaction() {
    let (client, wallet) = network_client().await;
    while !client.network().health().await.write_ready {
        tokio::time::sleep(POLL_INTERVAL).await;
    }
    let content = bytes::Bytes::from(random_bytes(1024));
    let chunk = client.prepare_chunk_payment(content.clone()).await.unwrap().expect("chunk is already stored");
    let new_key = || ml_dsa_65().generate_keypair_from_seed(&rand::random::<[u8; 32]>());
    let (owner, secret_key) = new_key();
    let personal = Pointer::create(&secret_key, &owner, PointerTarget::new(PointerTargetKind::Chunk, chunk.address)).unwrap();
    let (owner, secret_key) = new_key();
    let target = PointerTarget::new(PointerTargetKind::Pointer, personal.address());
    let public = Pointer::sign(&secret_key, &owner, FINAL_COUNTER, target).unwrap();
    assert_eq!(public.address(), pointer_address(&owner));

    let personal_plan = client.prepare_pointer_payment(&personal).await.unwrap();
    let public_plan = client.prepare_pointer_payment(&public).await.unwrap();
    let quotes: Vec<_> = [&chunk.payment, &personal_plan.payment, &public_plan.payment].into_iter()
        .flat_map(|payment| payment.quotes.iter())
        .filter(|quote| !quote.amount.is_zero())
        .map(|quote| (quote.quote_hash, quote.rewards_address, quote.amount)).collect();
    println!("paying [{}] quotes for 3 records", quotes.len());
    let request = PaymentRequest::Quotes(quotes.clone());
    let payment = wallet.prepare_payment(&request).await.unwrap();
    wallet.broadcast_payment(&payment, &request).await.unwrap();
    let receipt = loop {
        match wallet.observe_payment(&payment, &request).await.unwrap() {
            PaymentStatus::Confirmed(receipt) => break receipt,
            PaymentStatus::Pending => tokio::time::sleep(POLL_INTERVAL).await,
            status => panic!("not paid: {:?}", status),
        }
    };
    println!("paid in transaction [{}] for [{}] wei of gas", receipt.transaction_hash, receipt.gas_cost_wei);
    let transactions = quotes.iter().map(|quote| (quote.0, receipt.transaction_hash)).collect();

    let chunk_address = client.finalize_chunk(chunk, &transactions).await.unwrap();
    client.pointer_put_paid(&personal, personal_plan.proof(&transactions).unwrap()).await.unwrap();
    client.pointer_put_paid(&public, public_plan.proof(&transactions).unwrap()).await.unwrap();

    // read back by a client that wrote none of it
    let (reader, _) = network_client().await;
    assert_eq!(reader.pointer_get(&public.address()).await.unwrap().unwrap().to_bytes(), public.to_bytes());
    assert_eq!(reader.pointer_get(&personal.address()).await.unwrap().unwrap().to_bytes(), personal.to_bytes());
    assert_eq!(reader.pointer_resolve(&public.address()).await.unwrap().address, chunk_address);
    assert_eq!(reader.chunk_get(&chunk_address).await.unwrap().unwrap().content, content);
}

/// The payments that the commands of `response` were part of, one list per command.
async fn payments_of(api: &Api, response: &Value) -> Vec<Vec<String>> {
    let mut payments = Vec::new();
    for id in response["command_ids"].as_array().expect("no command IDs") {
        let command = send_json(api.get(&format!("http://v1.rest.api/commands/{}", id.as_str().unwrap())), 200).await;
        payments.push(command["batch_ids"].as_array().unwrap().iter().map(|id| id.as_str().unwrap().to_string()).collect());
    }
    payments
}

/// The chunk and pointers of a PNR zone are paid for together.
#[tokio::test]
#[ignore = "needs a devnet: run devnet/test.sh"]
async fn create_and_update_pnr_with_one_payment_each() {
    let api = api();
    let name = unique_name("one-payment");
    let zone = |address: &str| json!({ "name": name, "records": { "": { "address": address, "record_type": "A", "ttl": 60 } } });
    let created = send_json(api.post("http://v1.rest.api/pnr/mutable").json(&zone(TARGET_A)), 201).await;
    wait_for_commands(&api).await;
    let payments = payments_of(&api, &created).await;
    assert_eq!(payments.len(), 3, "expected a chunk and 2 pointers: {:?}", payments);
    assert_eq!(payments[0].len(), 1, "{:?}", payments);
    assert!(payments.iter().all(|payment| *payment == payments[0]), "must take one transaction: {:?}", payments);

    let updated = send_json(api.put(&format!("http://v1.rest.api/pnr/{}", name)).json(&zone(TARGET_B)), 200).await;
    wait_for_commands(&api).await;
    let payments = payments_of(&api, &updated).await;
    assert_eq!(payments.len(), 2, "expected a chunk and a pointer: {:?}", payments);
    assert_eq!(payments[0].len(), 1, "{:?}", payments);
    assert_eq!(payments[0], payments[1], "must take one transaction");
    let resolved = send_json(api.get(&format!("http://v1.rest.api/resolve/{}", name)), 200).await;
    assert_eq!(str_field(&resolved, "content"), TARGET_B);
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
#[tokio::test]
#[ignore = "needs a devnet: run devnet/test.sh"]
async fn publish_types_on_their_own_lanes() {
    let api = api();

    // a tarchive that is already on the network, to download by name and upload again
    let form = Form::new().part("files", Part::bytes(random_bytes(1024 * 1024)).file_name("post.bin"));
    let site = str_field(&send_json(api.post("http://v1.rest.api/multipart/archives").multipart(form), 201).await, "address").to_string();
    wait_for_commands(&api).await;
    let started_at = now_millis();

    // large upload (about 20 chunks): whole uploads run on the bulk lane
    let large_file = random_bytes(80 * 1024 * 1024);
    let form = Form::new().part("files", Part::bytes(large_file.clone()).file_name("large.bin"));
    let large_archive = str_field(&send_json(api.post("http://v1.rest.api/multipart/archives").multipart(form), 201).await, "address").to_string();

    // smaller writes, queued behind the large upload: each key runs on a keyed lane
    create_pnr(&api, "lanes-site", &site).await;
    create_pnr(&api, "lanes-other", TARGET_B).await;
    let name = unique_name("paid-lanes");
    let chunk_a = str_field(&send_json(api.post("http://v1.rest.api/binary/chunks").body(format!("{} a", name)), 201).await, "address").to_string();
    let chunk_b = str_field(&send_json(api.post("http://v1.rest.api/binary/chunks").body(format!("{} b", name)), 201).await, "address").to_string();
    let pointer = str_field(&send_json(api.post("http://v1.rest.api/pointers").json(&json!({ "name": name, "content": chunk_a })), 201).await, "address").to_string();
    // same pointer again: must run after its creation, on the same lane
    send_json(api.put(&format!("http://v1.rest.api/pointers/{}", pointer)).json(&json!({ "name": name, "content": chunk_b })), 200).await;

    // download the site through its new name, as a tarchive
    let site_tar = send(api.get("http://v1.rest.api/binary/public_data/lanes-site"), 200).await.bytes().await.unwrap();
    let site_by_address = send(api.get(&format!("http://v1.rest.api/binary/public_data/{}", site)), 200).await.bytes().await.unwrap();
    assert!(site_tar == site_by_address, "site downloaded by name differs from the site at its address");
    assert!(site_tar.len() > 262 && &site_tar[257..262] == b"ustar", "site is not a tarchive");

    // re-upload it: queued on the bulk lane, behind the large upload
    let reuploaded = str_field(&send_json(api.post("http://v1.rest.api/public_data/lanes-site"), 200).await, "address").to_string();
    println!("site re-uploaded at [{}] (originally [{}])", reuploaded, site);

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
    let commands = send_json(api.get(&format!("http://v1.rest.api/commands?from={}&order=asc&limit=1000", started_at)), 200).await;
    let commands: Vec<&Value> = commands["items"].as_array().unwrap().iter().collect();
    let named = |name: &str| commands.iter().copied().filter(|c| c["name"] == name).collect::<Vec<&Value>>();
    let uploads = named("CreatePublicDataCommand");
    assert_eq!(uploads.len(), 2, "expected the large upload and the site re-upload: {:?}", commands);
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
    let response = send(api.get(&format!("/{}/large.bin", large_archive)), 200).await;
    let body = response.bytes().await.unwrap();
    assert!(body.as_ref() == large_file.as_slice(), "large upload content differs");
    for (name, address) in [("lanes-site", site.as_str()), ("lanes-other", TARGET_B)] {
        let resolved = send_json(api.get(&format!("http://v1.rest.api/resolve/{}", name)), 200).await;
        assert_eq!(str_field(&resolved, "content"), address);
    }
    let fetched = send_json(api.get(&format!("http://v1.rest.api/pointers/{}", pointer)), 200).await;
    assert_eq!(str_field(&fetched, "content"), chunk_b);
    let reuploaded_tar = send(api.get(&format!("http://v1.rest.api/binary/public_data/{}", reuploaded)), 200).await.bytes().await.unwrap();
    assert!(reuploaded_tar == site_tar, "re-uploaded site differs");

    // the server's cache holds everything it uploads, so download it with another AntTP too, which
    // has to get it from the network
    let directory = tempfile::tempdir().unwrap();
    let (_process, other_server) = ServerProcess::start(directory.path()).await;
    let other_api = Api::new(&other_server, "network");
    let body = send(other_api.get(&format!("/{}/large.bin", large_archive)), 200).await.bytes().await.unwrap();
    assert!(body.as_ref() == large_file.as_slice(), "large upload downloaded from the network differs");
    let body = send(other_api.get(&format!("http://v1.rest.api/binary/public_data/{}", site)), 200).await.bytes().await.unwrap();
    assert!(body == site_tar, "site downloaded from the network differs");
}

/// Creates several pointers at once on separate lanes, then updates one, finalizes another and
/// registers a mutable PNR name (a personal pointer, plus the resolver pointer transferred to
/// it). The lanes quote and store in parallel, and share payments when their quotes are ready at
/// about the same time.
///
/// Spends 10 pointer writes and 1 chunk. Nothing is stored at the pointers' targets.
#[tokio::test]
#[ignore = "needs a devnet: run devnet/test.sh"]
async fn publish_pointers_paying_one_at_a_time() {
    let api = api();
    let base = unique_name("paid-split");
    let names: Vec<String> = (0..6).map(|i| format!("{}-{}", base, i)).collect();

    // six creates at once: one lane per pointer address
    let started = Instant::now();
    let mut addresses = Vec::new();
    for name in &names {
        let created = send_json(api.post("http://v1.rest.api/pointers").json(&json!({ "name": name, "content": TARGET_A })), 201).await;
        addresses.push(str_field(&created, "address").to_string());
    }
    wait_for_commands(&api).await;
    println!("6 pointers created in {:?}", started.elapsed());

    // an update and a finalize, on different lanes, plus a mutable PNR name
    let started = Instant::now();
    send_json(api.put(&format!("http://v1.rest.api/pointers/{}", addresses[0])).json(&json!({ "name": names[0], "content": TARGET_B })), 200).await;
    send_json(api.put(&format!("http://v1.rest.api/pointers/{}", addresses[1])).json(&json!({ "name": names[1], "content": TARGET_B, "is_final": true })), 200).await;
    let pnr_name = unique_name("paid-split-pnr");
    create_pnr(&api, &pnr_name, TARGET_A).await;
    wait_for_commands(&api).await;
    println!("update, finalize and PNR name done in {:?}", started.elapsed());

    for (address, content) in [(&addresses[0], TARGET_B), (&addresses[1], TARGET_B), (&addresses[2], TARGET_A)] {
        let fetched = send_json(api.get(&format!("http://v1.rest.api/pointers/{}", address)), 200).await;
        assert_eq!(str_field(&fetched, "content"), content, "pointer [{}]", address);
    }
    let resolved = send_json(api.get(&format!("http://v1.rest.api/resolve/{}", pnr_name)), 200).await;
    assert_eq!(str_field(&resolved, "content"), TARGET_A);
}

/// Creates three pointers at once, one lane each. With `RUST_LOG=anttp=debug`, the logs show each
/// lane waiting for the wallet only to pay, while quotes and stores run in parallel.
///
/// Spends 3 pointer writes.
#[tokio::test]
#[ignore = "needs a devnet: run devnet/test.sh"]
async fn publish_pointers_at_once() {
    let api = api();
    let base = unique_name("paid-at-once");
    let started = Instant::now();
    let mut addresses = Vec::new();
    for i in 0..3 {
        let created = send_json(api.post("http://v1.rest.api/pointers").json(&json!({ "name": format!("{}-{}", base, i), "content": TARGET_A })), 201).await;
        addresses.push(str_field(&created, "address").to_string());
    }
    wait_for_commands(&api).await;
    println!("3 pointers created in {:?}", started.elapsed());
    for address in &addresses {
        let fetched = send_json(api.get(&format!("http://v1.rest.api/pointers/{}", address)), 200).await;
        assert_eq!(str_field(&fetched, "content"), TARGET_A, "pointer [{}]", address);
    }
}

/// Publishes 8 chunks at once, so they are gathered into batches, each paid for in one transaction.
///
/// Spends 8 chunk writes (1 MiB each).
#[tokio::test]
#[ignore = "needs a devnet: run devnet/test.sh"]
async fn publish_chunks_in_batches() {
    const CHUNK_COUNT: usize = 8;
    const CHUNK_SIZE: usize = 1024 * 1024;

    let api = api();
    let started = Instant::now();
    let mut chunks = Vec::new();
    let mut command_ids = Vec::new();
    for _ in 0..CHUNK_COUNT {
        let content = random_bytes(CHUNK_SIZE);
        let created = send_json(api.post("http://v1.rest.api/binary/chunks").body(content.clone()), 201).await;
        command_ids.extend(created["command_ids"].as_array().unwrap().clone());
        chunks.push((str_field(&created, "address").to_string(), content));
    }
    let commands = wait_for_commands(&api).await.pop().unwrap();
    let batches: std::collections::HashSet<&str> = commands.iter()
        .filter(|c| command_ids.contains(&c["id"]))
        .flat_map(|c| c["batch_ids"].as_array().unwrap())
        .map(|id| id.as_str().unwrap()).collect();
    println!("{} chunks published in {} batches in {:?}", CHUNK_COUNT, batches.len(), started.elapsed());
    // the first may be sent before the others arrive
    assert!((1..CHUNK_COUNT).contains(&batches.len()), "chunks were not paid for together: {:?}", batches);

    for (address, content) in &chunks {
        let response = send(api.get(&format!("http://v1.rest.api/binary/chunks/{}", address)), 200).await;
        assert!(response.bytes().await.unwrap().as_ref() == content.as_slice(), "chunk [{}] content differs", address);
    }
}

const OWN_SERVER_DIRECTORY: &str = "ANTTP_TEST_OWN_SERVER_DIRECTORY";
const OWN_SERVER_ADDRESS: &str = "ANTTP_TEST_OWN_SERVER_ADDRESS";

/// Not a test: an AntTP process with its own cache and queue, which [`resume_public_data_after_kill`]
/// kills, [`resume_public_data_after_stop`] stops, and [`publish_types_on_their_own_lanes`] downloads
/// with. The network and wallet key are read from the environment, so the key never shows up in a
/// list of processes. It calls `stop_server` once it reads a line, as an app that has AntTP inside may.
#[test]
#[ignore = "only run by the tests that need another AntTP"]
fn own_server_process() {
    let (Ok(directory), Ok(address)) = (std::env::var(OWN_SERVER_DIRECTORY), std::env::var(OWN_SERVER_ADDRESS)) else { return };
    env_logger::Builder::new().parse_filters("warn,anttp=info").init();
    let mut args = vec![
        "anttp".to_string(),
        "--listen-address".to_string(), address,
        "--https-listen-address".to_string(), "127.0.0.1:0".to_string(),
        "--grpc-disabled".to_string(),
        "--map-cache-directory".to_string(), format!("{}/cache", directory),
        "--immutable-disk-cache-size".to_string(), "0".to_string(),
        "--queue-directory".to_string(), format!("{}/queue", directory),
        // not those of the user's own AntTP
        "--admin-port".to_string(), "0".to_string(),
        "--admin-token-file".to_string(), format!("{}/admin-token", directory),
        "--contacts-file".to_string(), format!("{}/contacts.json", directory),
    ];
    args.extend(network_args());
    let config = AntTpConfig::try_parse_from(args).expect("invalid server config");
    let (sender, stop) = tokio::sync::oneshot::channel();
    // a thread of its own, as nothing can interrupt it
    std::thread::spawn(move || if std::io::stdin().read_line(&mut String::new()).is_ok_and(|length| length > 0) {
        let _ = sender.send(());
    });
    actix_web::rt::System::new().block_on(async {
        let stopped = actix_web::rt::spawn(async move {
            stop.await.expect("the server ended before it was told to");
            anttp::stop_server().await
        });
        common::run_server(config).await.unwrap();
        stopped.await.unwrap().unwrap();
    });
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
            .args(["own_server_process", "--exact", "--ignored", "--nocapture"])
            .env(OWN_SERVER_DIRECTORY, directory).env(OWN_SERVER_ADDRESS, &address)
            .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped())
            .spawn().unwrap();
        let (sender, log) = std::sync::mpsc::channel();
        let lines = std::io::BufRead::lines(std::io::BufReader::new(process.stderr.take().unwrap()));
        std::thread::spawn(move || lines.map_while(Result::ok).try_for_each(|line| sender.send(line)));
        let server = Self { process, log };
        for _ in 0..300 {
            if std::net::TcpStream::connect(&address).is_ok() {
                // its admin API isn't used
                return (server, TestServer {
                    base_url: format!("http://{}", address), grpc_url: String::new(),
                    admin_address: ([127, 0, 0, 1], 0).into(), admin_token_file: Default::default(),
                });
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("server did not start");
    }

    /// Has it call `stop_server`, and waits for it to exit. Returns what it logged meanwhile.
    async fn stop(mut self) -> Vec<String> {
        let started = Instant::now();
        std::io::Write::write_all(self.process.stdin.as_mut().unwrap(), b"stop\n").unwrap();
        let status = loop {
            if let Some(status) = self.process.try_wait().unwrap() {
                break status;
            }
            assert!(started.elapsed() < Duration::from_secs(60), "the server did not stop");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        // ends with the process
        let lines: Vec<String> = self.log.iter().collect();
        assert!(status.success(), "stopping failed with {}: {:?}", status, lines);
        println!("stopped in {:?}", started.elapsed());
        lines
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

/// How the first AntTP ends in [`resume_public_data`].
#[derive(Debug, PartialEq)]
enum End { Killed, Stopped }

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a devnet: run devnet/test.sh"]
async fn resume_public_data_after_kill() {
    resume_public_data(End::Killed).await;
}

/// `stop_server` cancels an upload that is already paid for, rather than waiting for it.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a devnet: run devnet/test.sh"]
async fn resume_public_data_after_stop() {
    resume_public_data(End::Stopped).await;
}

/// Ends AntTP just after it pays for an upload, and checks that the next start finishes the upload
/// with the same payment.
async fn resume_public_data(end: End) {
    let directory = tempfile::tempdir().unwrap();
    // a devnet has a queue directory of its own
    let args = ["anttp".to_string(), "--queue-directory".to_string(), format!("{}/queue", directory.path().display())];
    let mut config = AntTpConfig::try_parse_from([args.to_vec(), network_args()].concat()).unwrap();
    TargetNetwork::select(&mut config).unwrap();
    let queued = |kind: &str| std::fs::read_dir(std::path::Path::new(&config.queue_directory).join(kind)).unwrap().count();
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
    if end == End::Stopped {
        let lines = process.stop().await;
        lines.iter().for_each(|line| println!("first run: {}", line));
        assert!(lines.iter().any(|line| line.contains("Background tasks stopped")), "it did not stop in order");
        assert!(lines.iter().all(|line| ServerProcess::payment(line).is_none()), "paid again while stopping");
    } else {
        drop(process);
    }
    println!("{:?} after paying in [{}]: [{}] commands, [{}] chunks and [{}] batches left", end, paid, queued("commands"), queued("chunks"), queued("batches"));
    assert_eq!((queued("commands"), queued("batches")), (1, 1), "{:?} too late to have anything to resume", end);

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

const DATA_HEX: &str = "68656c6c6f20776f726c64"; // "hello world"

async fn sign(api: &Api) -> String {
    let signed = send_json(api.post("http://v1.rest.api/crypto/sign").json(&json!({ DATA_HEX: {} })), 200).await;
    str_field(&signed[DATA_HEX], "signature").to_string()
}

async fn verify(api: &Api, signer: &str, signature: &str) -> Value {
    let verified = send_json(api.post(&format!("http://v1.rest.api/crypto/verify/{}", signer))
        .json(&json!({ DATA_HEX: { "signature": signature } })), 200).await;
    verified[DATA_HEX].clone()
}

async fn resolve(api: &Api, address: &str) -> Value {
    send_json(api.get(&format!("http://v1.rest.api/identities/{}", address)), 200).await
}

/// An identity is rotated twice, by servers with each next key in turn, and every server follows
/// the same chain from the network. Final pointers are checked by the nodes, and by the client
/// reading them, so this is the rotation as readers see it.
#[tokio::test]
#[ignore = "needs a devnet: run devnet/test.sh"]
async fn rotate_identity_through_each_key() {
    let seeds: Vec<String> = ["a", "b", "c", "d"].iter().map(|key| unique_name(&format!("identity-seed-{}", key))).collect();
    let (server_a, server_b, server_c) = (server_with_seed("identity-a", &seeds[0]), server_with_seed("identity-b", &seeds[1]), server_with_seed("identity-c", &seeds[2]));
    let (a, b, c) = (Api::new(&server_a, "network"), Api::new(&server_b, "network"), Api::new(&server_c, "network"));

    let claims = json!({ "nickname": "alice" });
    let created = send_json(a.post("http://v1.rest.api/identities").json(&json!({ "next_seed": seeds[1], "claims": claims })), 201).await;
    let d0 = str_field(&created, "document").to_string();
    // the document, and the pointer at a's key that leads to it
    assert_commands_listed(&a, &created, 2).await;
    wait_for_commands(&a).await;
    assert_eq!(send_json(b.get("http://v1.rest.api/identities"), 200).await, json!({ "items": [] }));
    let a_identities = send_json(a.get("http://v1.rest.api/identities"), 200).await;
    assert_eq!(a_identities["items"].as_array().unwrap().len(), 1);
    assert_eq!(a_identities["items"][0]["document"], json!(d0));
    // a key has one identity
    send(a.post("http://v1.rest.api/identities").json(&json!({ "next_seed": seeds[3] })), 409).await;
    let signed_by_a = sign(&a).await;
    // a caches that there is no pointer at the next key yet
    assert_eq!(resolve(&a, &d0).await["key_status"], "current");
    assert_eq!(verify(&a, &d0, &signed_by_a).await["verified"], true);

    // only the next key can rotate it
    send(c.put(&format!("http://v1.rest.api/identities/{}", d0)).json(&json!({ "next_seed": seeds[3] })), 403).await;

    let rotated = send_json(b.put(&format!("http://v1.rest.api/identities/{}", d0))
        .json(&json!({ "next_seed": seeds[2], "compromised": [d0] })), 200).await;
    let d1 = str_field(&rotated, "document").to_string();
    // the document and its final pointer
    assert_commands_listed(&b, &rotated, 2).await;
    wait_for_commands(&b).await;
    // and only once
    send(b.put(&format!("http://v1.rest.api/identities/{}", d0)).json(&json!({ "next_seed": seeds[3] })), 409).await;

    // a's "not found" has expired, and is looked up again before it is used
    tokio::time::sleep(Duration::from_secs(2)).await;
    let resolved = resolve(&a, &d0).await;
    assert_eq!((&resolved["key_status"], &resolved["head"]), (&json!("compromised"), &json!(d1)), "{}", resolved);
    let verified = verify(&a, &d0, &signed_by_a).await;
    assert_eq!((&verified["verified"], &verified["key_status"]), (&json!(false), &json!("compromised")), "{}", verified);

    let claims = json!({ "nickname": "alice", "website": "anttp://alice" });
    let rotated = send_json(c.put(&format!("http://v1.rest.api/identities/{}", d1)).json(&json!({ "next_seed": seeds[3], "claims": claims })), 200).await;
    let d2 = str_field(&rotated, "document").to_string();
    wait_for_commands(&c).await;
    tokio::time::sleep(Duration::from_secs(2)).await;

    let signed_by_c = sign(&c).await;
    for (api, document) in [(&a, &d0), (&b, &d1), (&c, &d2)] {
        // each server finds its key's document from its key
        let identities = send_json(api.get("http://v1.rest.api/identities"), 200).await;
        let items = identities["items"].as_array().unwrap();
        assert_eq!(items.len(), 1, "{}", identities);
        assert_eq!((&items[0]["document"], &items[0]["identity"]), (&json!(document), &json!(d0)), "{}", identities);
    }
    for api in [&a, &b, &c] {
        for (document, status) in [(&d0, "compromised"), (&d1, "superseded"), (&d2, "current")] {
            let resolved = resolve(api, document).await;
            assert_eq!((&resolved["identity"], &resolved["head"], &resolved["chain"]), (&json!(d0), &json!(d2), &json!([d0, d1, d2])), "{}", resolved);
            assert_eq!((&resolved["key_status"], &resolved["valid"]), (&json!(status), &json!(true)), "{}", resolved);
        }
        assert_eq!(resolve(api, &d2).await["claims"], claims);
        assert_eq!(verify(api, &d2, &signed_by_c).await["verified"], true);
        assert_eq!(verify(api, &d0, &signed_by_a).await["verified"], false);
    }
}
