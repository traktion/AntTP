//! Test harness that runs AntTP (as a library) in the background on free local ports, so that
//! the HTTP endpoints can be tested at the protocol level.
//!
//! One server is started per test binary (AntTP keeps its server handles in process-wide
//! statics) and shared by all tests in that binary. It runs on its own thread and actix system,
//! so it outlives the runtime of any single test. The cache directory is wiped before the
//! server starts, so every run begins with an empty cache.
#![allow(dead_code)]

use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use anttp::config::anttp_config::AntTpConfig;
use clap::Parser;
use reqwest::{Client, Method, RequestBuilder};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);

pub struct TestServer {
    pub base_url: String,
}

static SERVER: OnceLock<TestServer> = OnceLock::new();

/// Options for the shared server. Only the first call to [`server`] in a test binary applies them.
pub struct ServerOptions {
    /// Name for the cache directory, unique per test binary.
    pub name: &'static str,
    /// Extra command line arguments, e.g. a wallet key for paid tests.
    pub extra_args: Vec<String>,
}

/// Returns the shared server, starting it on first use.
pub fn server(options: impl FnOnce() -> ServerOptions) -> &'static TestServer {
    SERVER.get_or_init(|| start_server(options()))
}

fn start_server(options: ServerOptions) -> TestServer {
    let _ = env_logger::builder().is_test(true).try_init();

    let listen_address = free_local_address();
    let https_listen_address = free_local_address();
    let cache_dir = clean_cache_dir(options.name);

    let mut args: Vec<String> = vec![
        "anttp".into(),
        "--listen-address".into(), listen_address.to_string(),
        "--https-listen-address".into(), https_listen_address.to_string(),
        // a directory inside the one that is wiped, as a devnet's cache is kept next to the one given
        "--map-cache-directory".into(), cache_dir.join("cache").to_string_lossy().into_owned(),
        "--queue-directory".into(), cache_dir.join("queue").to_string_lossy().into_owned(),
        "--grpc-disabled".into(),
        "--immutable-disk-cache-size".into(), "64".into(),
        // memory-only test data is lost when evicted, so keep plenty of slots (the default is 32)
        "--immutable-memory-cache-size".into(), "4096".into(),
        // random per run, so pointer/PNR names never clash with earlier runs
        "--app-private-seed".into(), format!("anttp-http-tests-{}", uuid::Uuid::new_v4()),
    ];
    args.extend(options.extra_args);
    let config = AntTpConfig::try_parse_from(args).expect("invalid test server config");

    let server_thread = thread::Builder::new()
        .name(format!("anttp-{}", options.name))
        .spawn(move || actix_web::rt::System::new().block_on(anttp::run_server(config)))
        .expect("failed to spawn test server thread");

    let started = Instant::now();
    while TcpStream::connect_timeout(&listen_address, Duration::from_millis(200)).is_err() {
        if server_thread.is_finished() {
            panic!("test server exited during startup: {:?}", server_thread.join());
        }
        if started.elapsed() > STARTUP_TIMEOUT {
            panic!("test server did not start listening on [{}] within {:?}", listen_address, STARTUP_TIMEOUT);
        }
        thread::sleep(Duration::from_millis(100));
    }

    TestServer { base_url: format!("http://{}", listen_address) }
}

fn free_local_address() -> SocketAddr {
    TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("failed to find a free local port")
}

fn clean_cache_dir(name: &str) -> PathBuf {
    let cache_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("anttp-{}-cache", name));
    if cache_dir.exists() {
        std::fs::remove_dir_all(&cache_dir).expect("failed to clear test cache directory");
    }
    std::fs::create_dir_all(&cache_dir).expect("failed to create test cache directory");
    cache_dir
}

/// HTTP client for one test. Every request carries the `x-store-type` header.
///
/// A new client is used per test, as the connection pool is tied to the runtime of the test.
pub struct Api {
    base_url: String,
    client: Client,
    store_type: String,
}

impl Api {
    pub fn new(server: &TestServer, store_type: &str) -> Self {
        Api {
            base_url: server.base_url.clone(),
            // AntTP is the proxy, as for browsers, so that the API's own hosts reach it
            client: Client::builder()
                .proxy(reqwest::Proxy::http(&server.base_url).expect("invalid proxy address"))
                .build().expect("failed to build HTTP client"),
            store_type: store_type.to_string(),
        }
    }

    /// A full URL (e.g. on `http://v1.rest.api`) as it is, or a path on AntTP's own address.
    pub fn url(&self, path: &str) -> String {
        if path.starts_with("http://") { path.to_string() } else { format!("{}{}", self.base_url, path) }
    }

    pub fn request(&self, method: Method, path: &str) -> RequestBuilder {
        self.client.request(method, self.url(path)).header("x-store-type", &self.store_type)
    }

    pub fn get(&self, path: &str) -> RequestBuilder { self.request(Method::GET, path) }
    pub fn head(&self, path: &str) -> RequestBuilder { self.request(Method::HEAD, path) }
    pub fn post(&self, path: &str) -> RequestBuilder { self.request(Method::POST, path) }
    pub fn put(&self, path: &str) -> RequestBuilder { self.request(Method::PUT, path) }
    pub fn patch(&self, path: &str) -> RequestBuilder { self.request(Method::PATCH, path) }
    pub fn delete(&self, path: &str) -> RequestBuilder { self.request(Method::DELETE, path) }
}

/// A name that is unique to this run, as tests share the server and run in parallel.
pub fn unique_name(prefix: &str) -> String {
    format!("{}-{}", prefix, &uuid::Uuid::new_v4().simple().to_string()[..12])
}

/// Sends the request, asserts the status and returns the response body as JSON.
pub async fn send_json(request: RequestBuilder, expected_status: u16) -> serde_json::Value {
    let response = send(request, expected_status).await;
    response.json().await.expect("response body is not JSON")
}

/// Sends the request and asserts the status, showing the response body if it differs.
pub async fn send(request: RequestBuilder, expected_status: u16) -> reqwest::Response {
    let response = request.send().await.expect("request failed");
    let status = response.status().as_u16();
    if status != expected_status {
        let url = response.url().clone();
        let body = response.text().await.unwrap_or_default();
        panic!("expected status [{}] but got [{}] from [{}]: {}", expected_status, status, url, body);
    }
    response
}

/// Reads a string field from a JSON object, failing the test if it is missing.
pub fn str_field<'a>(json: &'a serde_json::Value, field: &str) -> &'a str {
    json[field].as_str().unwrap_or_else(|| panic!("missing string field [{}] in {}", field, json))
}
