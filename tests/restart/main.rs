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
use anttp::Listeners;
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
}
