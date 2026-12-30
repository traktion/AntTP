//! Tests that AntTP can be stopped and started again in one process, as an app that has it inside may do.
//! They have a test binary of their own, as `stop_server` stops every server in the process, and a
//! single test, as it changes the environment. Run with `cargo test --test restart`.
#[path = "../common/mod.rs"]
mod common;

use std::fs::File;
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::time::{Duration, Instant};
use actix_web::rt::task::JoinHandle;
use anttp::config::anttp_config::AntTpConfig;
use clap::Parser;
use common::{send, send_json, str_field, Api, TestServer};

/// A well-known key that holds nothing. Network writes are only kept for a server with a wallet, and
/// this one is never used, as the server can't connect.
const WALLET_KEY: &str = "ac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";

struct Server {
    config: AntTpConfig,
    task: JoinHandle<std::io::Result<()>>,
}

fn config(directory: &Path) -> AntTpConfig {
    let path = |name: &str| directory.join(name).to_string_lossy().into_owned();
    let addresses: Vec<String> = [(); 4].map(|_| TcpListener::bind("127.0.0.1:0").unwrap()).iter()
        .map(|listener| listener.local_addr().unwrap().to_string()).collect();
    let admin_port = addresses[3].rsplit(':').next().unwrap();
    AntTpConfig::try_parse_from([
        "anttp", "--listen-address", &addresses[0], "--https-listen-address", &addresses[1], "--grpc-listen-address", &addresses[2],
        "--map-cache-directory", &path("cache"), "--queue-directory", &path("queue"),
        "--immutable-disk-cache-size", "64", "--wallet-private-key", WALLET_KEY,
        "--admin-port", admin_port, "--admin-token-file", &path("admin-token"), "--contacts-file", &path("contacts.json"),
    ]).unwrap()
}

async fn start(config: &AntTpConfig) -> (Server, TestServer) {
    let task = actix_web::rt::spawn(common::run_server(config.clone()));
    let started = Instant::now();
    while TcpStream::connect(config.listen_address).is_err() {
        assert!(!task.is_finished() && started.elapsed() < Duration::from_secs(30), "the server did not start");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let server = TestServer {
        base_url: format!("http://{}", config.listen_address), grpc_url: format!("http://{}", config.grpc_listen_address),
        admin_address: ([127, 0, 0, 1], 0).into(), admin_token_file: Default::default(),
    };
    (Server { config: config.clone(), task }, server)
}

impl Server {
    /// Stops the server, and checks that nothing is left of it.
    async fn stop(self) {
        let started = Instant::now();
        anttp::stop_server().await.unwrap();
        assert!(started.elapsed() < Duration::from_secs(20), "took {:?} to stop", started.elapsed());
        assert_queue_is_released(&self.config);
        let admin_address = ([127, 0, 0, 1], self.config.admin_port).into();
        for address in [self.config.listen_address, self.config.https_listen_address, self.config.grpc_listen_address, admin_address] {
            assert!(TcpStream::connect(address).is_err(), "still listening on [{}]", address);
        }
        self.task.await.unwrap().unwrap();
    }
}

fn assert_queue_is_released(config: &AntTpConfig) {
    let lock = File::options().write(true).open(Path::new(&config.queue_directory).join("queue.lock")).unwrap();
    lock.try_lock().expect("the queue directory is still locked");
}

fn queued(config: &AntTpConfig, kind: &str) -> usize {
    std::fs::read_dir(Path::new(&config.queue_directory).join(kind)).unwrap().count()
}

#[actix_web::test]
async fn stopped_server_can_be_started_again_and_resumes_its_writes() {
    let _ = env_logger::builder().is_test(true).try_init();
    let directory = tempfile::tempdir().unwrap();
    // where the bootstrap peers are looked for on each system. Without any, writes wait for good
    for variable in ["XDG_CONFIG_HOME", "HOME", "APPDATA"] {
        // SAFETY: nothing else runs yet that reads the environment
        unsafe { std::env::set_var(variable, directory.path()) };
    }
    let config = config(directory.path());

    let (first, server) = start(&config).await;
    let created = send_json(Api::new(&server, "disk").post("http://v1.rest.api/binary/chunk").body("cached"), 201).await;
    let cached = str_field(&created, "address").to_string();
    let created = send_json(Api::new(&server, "network").post("http://v1.rest.api/binary/chunk").body("queued"), 201).await;
    let command_id = created["command_ids"][0].clone();
    assert!(!command_id.is_null(), "{}", created);
    assert!(TcpStream::connect(("127.0.0.1", config.admin_port)).is_ok(), "the admin API is not listening");
    first.stop().await;
    assert_eq!((queued(&config, "commands"), queued(&config, "chunks")), (1, 1), "the unfinished write must be kept");

    // on the same ports, with the same directories
    let (second, server) = start(&config).await;
    let api = Api::new(&server, "disk");
    let commands = send_json(api.get("http://v1.rest.api/command"), 200).await;
    assert_eq!((&commands["total"], &commands["items"][0]["id"]), (&1.into(), &command_id), "{}", commands);
    let response = send(api.get(&format!("http://v1.rest.api/binary/chunk/{}", cached)), 200).await;
    assert_eq!(response.text().await.unwrap(), "cached");
    send_json(Api::new(&server, "network").post("http://v1.rest.api/binary/chunk").body("queued later"), 201).await;
    second.stop().await;
    assert_eq!(queued(&config, "commands"), 2);

    // a server that fails to start releases everything too
    let taken = TcpListener::bind(config.listen_address).unwrap();
    let error = common::run_server(config.clone()).await.unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse, "{}", error);
    assert_queue_is_released(&config);
    drop(taken);
    let (third, _) = start(&config).await;
    third.stop().await;
}
