//! Tests that AntTP can be stopped and started again in one process, as an app that has it inside may do,
//! and which signals it handles.
//! They have a test binary of their own, as `stop_server` stops every server in the process, and a
//! single test, as it changes the environment. Run with `cargo test --test restart`.
#[path = "../common/mod.rs"]
mod common;

use std::fs::File;
use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use actix_web::rt::task::JoinHandle;
use anttp::config::anttp_config::AntTpConfig;
use anttp::config::target_network::TargetNetwork;
use anttp::Listeners;
use clap::Parser;
use common::{send, send_json, str_field, Api, TestServer};
use serde_json::json;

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

fn assert_queue_is_locked(config: &AntTpConfig) {
    let lock = File::options().write(true).open(Path::new(&config.queue_directory).join("queue.lock")).unwrap();
    assert!(lock.try_lock().is_err(), "expected the queue directory to be locked while starting");
}

/// Config pointing at a devnet manifest whose peers never answer and whose payment RPC holds
/// connections open, keeping startup in `check_devnet` until stopped.
fn devnet_config(directory: &Path, rpc_address: std::net::SocketAddr) -> (AntTpConfig, AntTpConfig) {
    let manifest_path = directory.join("devnet-manifest.json");
    let manifest = json!({
        "base_port": 20000,
        "node_count": 25,
        "data_dir": "/tmp/devnet",
        "created_at": "2026-12-31T00:00:00Z",
        "bootstrap": ["/ip4/127.0.0.1/udp/9/quic"],
        "evm": {
            "rpc_url": format!("http://{}/", rpc_address),
            "wallet_private_key": format!("0x{}", WALLET_KEY),
            "payment_token_address": "0x5FbDB2315678afecb367f032d93F642f64180aa3",
            "payment_vault_address": "0x8464135c8F25Da09e49BC8782676a84730C318bC",
        },
    });
    std::fs::write(&manifest_path, manifest.to_string()).unwrap();

    let path = |name: &str| directory.join(name).to_string_lossy().into_owned();
    let addresses: Vec<String> = [(); 4].map(|_| TcpListener::bind("127.0.0.1:0").unwrap()).iter()
        .map(|listener| listener.local_addr().unwrap().to_string()).collect();
    let admin_port = addresses[3].rsplit(':').next().unwrap();
    let config = AntTpConfig::try_parse_from([
        "anttp", "--listen-address", &addresses[0], "--https-listen-address", &addresses[1], "--grpc-listen-address", &addresses[2],
        "--map-cache-directory", &path("cache"), "--queue-directory", &path("queue"),
        "--immutable-disk-cache-size", "64", "--devnet-manifest", manifest_path.to_str().unwrap(),
        "--admin-port", admin_port, "--admin-token-file", &path("admin-token"), "--contacts-file", &path("contacts.json"),
    ]).unwrap();
    let mut resolved = config.clone();
    TargetNetwork::select(&mut resolved).unwrap();
    (config, resolved)
}

/// Tests stopping servers while they are still starting (alone, with unfinished writes, and alongside
/// a running server), as well as stopping when nothing is starting or running.
async fn assert_stop_during_startup(directory: &Path) {
    assert!(anttp::stop_server().await.is_err(), "stop_server must fail when nothing is starting or running");

    let startup_dir = directory.join("startup-stop");
    std::fs::create_dir_all(&startup_dir).unwrap();
    let rpc = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (devnet_cfg, resolved_cfg) = devnet_config(&startup_dir, rpc.local_addr().unwrap());

    // seed an unfinished network write in the devnet's queue and cache directories
    let mut seed_cfg = config(&startup_dir);
    seed_cfg.queue_directory = resolved_cfg.queue_directory.clone();
    seed_cfg.map_cache_directory = resolved_cfg.map_cache_directory.clone();
    let (seeder, server) = start(&seed_cfg).await;
    let created = send_json(Api::new(&server, "network").post("http://v1.rest.api/binary/chunks").body("queued before startup stop"), 201).await;
    let command_id = created["command_ids"][0].clone();
    assert!(!command_id.is_null(), "{}", created);
    seeder.stop().await;
    assert_eq!(queued(&resolved_cfg, "commands"), 1);

    // start an embedded server with open listeners and stop it while it waits in check_devnet
    let listeners = Listeners { http: TcpListener::bind("127.0.0.1:0").unwrap(), https: TcpListener::bind("127.0.0.1:0").unwrap() };
    let (http_addr, https_addr) = (listeners.http.local_addr().unwrap(), listeners.https.local_addr().unwrap());
    let (sender, mut ready) = tokio::sync::oneshot::channel();
    let mut embedded = actix_web::rt::spawn(anttp::run_embedded_server(devnet_cfg.clone(), Some(listeners), sender));

    // accept and hold the RPC connection so we know startup opened the queue and cache and reached check_devnet
    let (_rpc_conn, _) = tokio::select! {
        accepted = tokio::time::timeout(Duration::from_secs(15), rpc.accept()) => {
            accepted.expect("server did not reach check_devnet").unwrap()
        }
        ended = &mut embedded => {
            panic!("embedded server exited before reaching check_devnet: {:?}", ended);
        }
    };
    assert_queue_is_locked(&resolved_cfg);
    assert!(ready.try_recv().is_err(), "embedded server must not be ready while still starting");

    let stop_started = Instant::now();
    anttp::stop_server().await.unwrap();
    assert!(stop_started.elapsed() < Duration::from_secs(15), "stopping during startup took {:?}", stop_started.elapsed());
    assert_queue_is_released(&resolved_cfg);
    for address in [http_addr, https_addr, devnet_cfg.grpc_listen_address] {
        assert!(TcpStream::connect(address).is_err(), "still listening on [{}]", address);
    }
    embedded.await.unwrap().unwrap();
    assert!(ready.await.is_err(), "embedded server stopped during startup must not send ready");
    drop(_rpc_conn);

    // starting again with the same directories resumes the unfinished write
    let (resumed, server) = start(&seed_cfg).await;
    let commands = send_json(Api::new(&server, "disk").get("http://v1.rest.api/commands"), 200).await;
    assert_eq!((&commands["total"], &commands["items"][0]["id"]), (&1.into(), &command_id), "{}", commands);
    resumed.stop().await;

    // one running server and one starting server: stop_server stops both
    let running_dir = directory.join("running-alongside-starting");
    std::fs::create_dir_all(&running_dir).unwrap();
    let running_cfg = config(&running_dir);
    let (running, _) = start(&running_cfg).await;

    let (sender, ready) = tokio::sync::oneshot::channel();
    let starting = actix_web::rt::spawn(anttp::run_embedded_server(devnet_cfg.clone(), None, sender));
    let (_rpc_conn, _) = tokio::time::timeout(Duration::from_secs(15), rpc.accept())
        .await.expect("second server did not reach check_devnet").unwrap();
    assert_queue_is_locked(&resolved_cfg);

    let stop_started = Instant::now();
    anttp::stop_server().await.unwrap();
    assert!(stop_started.elapsed() < Duration::from_secs(20), "stopping both servers took {:?}", stop_started.elapsed());
    assert_queue_is_released(&running_cfg);
    assert_queue_is_released(&resolved_cfg);
    let running_admin = ([127, 0, 0, 1], running_cfg.admin_port).into();
    for address in [running_cfg.listen_address, running_cfg.https_listen_address, running_cfg.grpc_listen_address, running_admin,
        devnet_cfg.listen_address, devnet_cfg.https_listen_address, devnet_cfg.grpc_listen_address] {
        assert!(TcpStream::connect(address).is_err(), "still listening on [{}]", address);
    }
    running.task.await.unwrap().unwrap();
    starting.await.unwrap().unwrap();
    assert!(ready.await.is_err(), "starting server must not send ready");
    drop(_rpc_conn);

    assert!(anttp::stop_server().await.is_err(), "stop_server must fail once all servers have stopped");
}

/// The UDP sockets this process has open, which only a P2P node uses.
#[cfg(target_os = "linux")]
fn udp_sockets() -> usize {
    let sockets: Vec<String> = ["/proc/self/net/udp", "/proc/self/net/udp6"].iter()
        .flat_map(|path| std::fs::read_to_string(path).unwrap_or_default().lines().skip(1)
            .filter_map(|line| line.split_whitespace().nth(9).map(|inode| format!("socket:[{}]", inode))).collect::<Vec<_>>())
        .collect();
    std::fs::read_dir("/proc/self/fd").unwrap().flatten()
        .filter_map(|entry| std::fs::read_link(entry.path()).ok())
        .filter(|link| sockets.iter().any(|socket| link.as_os_str() == socket.as_str())).count()
}

/// How often a P2P node was shut down, as told by the log.
static NODES_SHUT_DOWN: AtomicUsize = AtomicUsize::new(0);

fn start_logging() {
    env_logger::builder().is_test(true).filter_module("anttp", log::LevelFilter::Info).format(|out, record| {
        let message = record.args().to_string();
        if message == "network node shut down" {
            NODES_SHUT_DOWN.fetch_add(1, Ordering::SeqCst);
        }
        writeln!(out, "[{} {}] {}", record.level(), record.target(), message)
    }).init();
}

fn queued(config: &AntTpConfig, kind: &str) -> usize {
    std::fs::read_dir(Path::new(&config.queue_directory).join(kind)).unwrap().count()
}

/// The program stops when the system tells it to, but inside an app that is up to the app.
#[cfg(unix)]
async fn assert_only_the_program_handles_signals(config: &AntTpConfig) {
    use actix_web::rt::signal::unix::{signal, SignalKind};
    let timeout = Duration::from_secs(20);
    for (name, kind) in [("INT", SignalKind::interrupt()), ("TERM", SignalKind::terminate())] {
        // without a handler, a signal would end this process
        let mut app = signal(kind).unwrap();
        let raise = || assert!(std::process::Command::new("kill").args(["-s", name, &std::process::id().to_string()]).status().unwrap().success());

        let listeners = Listeners { http: TcpListener::bind("127.0.0.1:0").unwrap(), https: TcpListener::bind("127.0.0.1:0").unwrap() };
        let address = listeners.http.local_addr().unwrap();
        let (sender, ready) = tokio::sync::oneshot::channel();
        let embedded = actix_web::rt::spawn(anttp::run_embedded_server(config.clone(), Some(listeners), sender));
        tokio::time::timeout(timeout, ready).await.unwrap().unwrap();
        raise();
        tokio::time::timeout(timeout, app.recv()).await.expect("the app was not told").unwrap();
        // long enough for the program to have stopped listening
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!embedded.is_finished() && TcpStream::connect(address).is_ok(), "SIG{} stopped the embedded AntTP", name);
        anttp::stop_server().await.unwrap();
        embedded.await.unwrap().unwrap();
        assert!(TcpStream::connect(address).is_err(), "still listening on [{}]", address);

        let (program, _) = start(config).await;
        raise();
        tokio::time::timeout(timeout, program.task).await.unwrap_or_else(|_| panic!("SIG{} did not stop the program", name)).unwrap().unwrap();
        assert_queue_is_released(config);
    }
}

#[actix_web::test]
async fn stopped_server_can_be_started_again_and_resumes_its_writes() {
    start_logging();
    let directory = tempfile::tempdir().unwrap();
    // where the bootstrap peers are looked for on each system. Without any, writes wait for good
    for variable in ["XDG_CONFIG_HOME", "HOME", "APPDATA"] {
        // SAFETY: nothing else runs yet that reads the environment
        unsafe { std::env::set_var(variable, directory.path()) };
    }
    // ensure local devnet RPC checks reach our loopback listener even if HTTP_PROXY is set
    for variable in ["NO_PROXY", "no_proxy"] {
        // SAFETY: nothing else runs yet that reads the environment
        unsafe { std::env::set_var(variable, "127.0.0.1,localhost") };
    }
    let config = config(directory.path());

    let (first, server) = start(&config).await;
    let created = send_json(Api::new(&server, "disk").post("http://v1.rest.api/binary/chunks").body("cached"), 201).await;
    let cached = str_field(&created, "address").to_string();
    let created = send_json(Api::new(&server, "network").post("http://v1.rest.api/binary/chunks").body("queued"), 201).await;
    let command_id = created["command_ids"][0].clone();
    assert!(!command_id.is_null(), "{}", created);
    assert!(TcpStream::connect(("127.0.0.1", config.admin_port)).is_ok(), "the admin API is not listening");
    first.stop().await;
    assert_eq!((queued(&config, "commands"), queued(&config, "chunks")), (1, 1), "the unfinished write must be kept");

    // on the same ports, with the same directories
    let (second, server) = start(&config).await;
    let api = Api::new(&server, "disk");
    let commands = send_json(api.get("http://v1.rest.api/commands"), 200).await;
    assert_eq!((&commands["total"], &commands["items"][0]["id"]), (&1.into(), &command_id), "{}", commands);
    let response = send(api.get(&format!("http://v1.rest.api/binary/chunks/{}", cached)), 200).await;
    assert_eq!(response.text().await.unwrap(), "cached");
    send_json(Api::new(&server, "network").post("http://v1.rest.api/binary/chunks").body("queued later"), 201).await;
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

    // here rather than in a test of its own, which would run at the same time
    #[cfg(unix)]
    assert_only_the_program_handles_signals(&config).await;

    // stopped while it connects to resume the writes, which it can't as no peer answers
    #[cfg(target_os = "linux")]
    {
        std::fs::create_dir_all(directory.path().join("ant")).unwrap();
        std::fs::write(directory.path().join("ant/bootstrap_peers.toml"), "peers = [\"127.0.0.1:9\"]").unwrap();
        assert_eq!(udp_sockets(), 0);
        let (fourth, _) = start(&config).await;
        let started = Instant::now();
        while udp_sockets() == 0 {
            assert!(started.elapsed() < Duration::from_secs(30), "did not start to connect");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(NODES_SHUT_DOWN.load(Ordering::SeqCst), 0);
        fourth.stop().await;
        // not whether its sockets are closed, as saorsa-transport leaves them open after any shutdown
        assert_eq!(NODES_SHUT_DOWN.load(Ordering::SeqCst), 1, "the node was left running");
    }

    assert_stop_during_startup(directory.path()).await;
}
