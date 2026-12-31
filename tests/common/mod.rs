//! Test harness that runs AntTP (as a library) in the background on free local ports, so that
//! the REST, MCP and gRPC endpoints can be tested at the protocol level.
//!
//! One server is shared by all tests in a test binary. A test that needs a server of its own, e.g.
//! with an app key of its own, starts one with [`start_server`]. Servers run until the test binary
//! exits. It runs on its own thread and actix system,
//! so it outlives the runtime of any single test. The cache directory is wiped before the
//! server starts, so every run begins with an empty cache.
#![allow(dead_code)]

use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use anttp::config::anttp_config::AntTpConfig;
use anttp::admin::AdminServices;
use anttp::Listeners;
use clap::Parser;
use reqwest::{Client, Method, RequestBuilder};
use rmcp::{RoleClient, ServiceExt};
use rmcp::service::RunningService;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
#[cfg(not(grpc_disabled))]
use anttp::grpc::command_handler::command_proto::command_service_client::CommandServiceClient;
#[cfg(not(grpc_disabled))]
use anttp::grpc::crypto_handler::crypto_proto::crypto_service_client::CryptoServiceClient;
#[cfg(not(grpc_disabled))]
use anttp::grpc::identity_handler::identity_proto::identity_service_client::IdentityServiceClient;
#[cfg(not(grpc_disabled))]
use anttp::grpc::pointer_handler::pointer_proto::pointer_service_client::PointerServiceClient;
#[cfg(not(grpc_disabled))]
use anttp::grpc::pnr_handler::pnr_proto::pnr_service_client::PnrServiceClient;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);

pub struct TestServer {
    pub base_url: String,
    /// Empty for a server started without gRPC.
    pub grpc_url: String,
    /// Where the admin API is, and its token.
    pub admin_address: SocketAddr,
    pub admin_token_file: PathBuf,
}

static SERVER: OnceLock<TestServer> = OnceLock::new();

/// Options for the shared server. Only the first call to [`server`] in a test binary applies them.
pub struct ServerOptions {
    /// Name for the cache directory, unique per test binary.
    pub name: &'static str,
    /// Extra command line arguments, e.g. a wallet key for network tests. Without an
    /// `--app-private-seed`, a random one is used.
    pub extra_args: Vec<String>,
}

/// Returns the shared server, starting it on first use.
pub fn server(options: impl FnOnce() -> ServerOptions) -> &'static TestServer {
    SERVER.get_or_init(|| start_server(options()))
}

/// Starts a server of its own, which is not shared. Its name must be unique in the test binary.
pub fn start_server(options: ServerOptions) -> TestServer {
    let server = start(configure(options), run_server);
    // written last, once the admin port is open
    wait_for("the admin token", || server.admin_token_file.exists().then_some(()));
    server
}

/// As [`start_server`], but as an app that has AntTP inside it does.
pub fn start_embedded_server(options: ServerOptions) -> (TestServer, AdminServices) {
    start_embedded(configure(options), None)
}

/// Starts a server that was set up with [`configure`], on `listeners` if they are given.
pub fn start_embedded((config, mut server): (AntTpConfig, TestServer), listeners: Option<Listeners>) -> (TestServer, AdminServices) {
    if let Some(listeners) = &listeners {
        server.base_url = format!("http://{}", listeners.http.local_addr().unwrap());
    }
    let (sender, mut receiver) = tokio::sync::oneshot::channel();
    let server = start((config, server), |config| {
        install_crypto_provider();
        anttp::run_embedded_server(config, listeners, sender)
    });
    let services = wait_for("the admin services", || receiver.try_recv().ok());
    (server, services)
}

/// Waits for a server that already accepts connections to finish starting.
fn wait_for<T>(what: &str, mut get: impl FnMut() -> Option<T>) -> T {
    let started = Instant::now();
    loop {
        if let Some(value) = get() {
            return value;
        }
        assert!(started.elapsed() < STARTUP_TIMEOUT, "{} was not ready within {:?}", what, STARTUP_TIMEOUT);
        thread::sleep(Duration::from_millis(20));
    }
}

fn start<F: Future<Output = std::io::Result<()>>>((config, server): (AntTpConfig, TestServer), run: impl FnOnce(AntTpConfig) -> F + Send + 'static) -> TestServer {
    let server_thread = thread::Builder::new()
        .name(format!("anttp-{}", server.base_url))
        .spawn(move || actix_web::rt::System::new().block_on(run(config)))
        .expect("failed to spawn test server thread");

    // gRPC is left out of the build if protoc is not installed
    let urls = if cfg!(grpc_disabled) { vec![&server.base_url] } else { vec![&server.base_url, &server.grpc_url] };
    let listen_addresses: Vec<SocketAddr> = urls.iter().map(|url| url.strip_prefix("http://").unwrap().parse().unwrap()).collect();
    let started = Instant::now();
    while listen_addresses.iter().any(|address| TcpStream::connect_timeout(address, Duration::from_millis(200)).is_err()) {
        if server_thread.is_finished() {
            panic!("test server exited during startup: {:?}", server_thread.join());
        }
        if started.elapsed() > STARTUP_TIMEOUT {
            panic!("test server did not start listening on {:?} within {:?}", listen_addresses, STARTUP_TIMEOUT);
        }
        thread::sleep(Duration::from_millis(100));
    }
    server
}

/// The configuration of a server with ports and files of its own, which isn't started yet.
pub fn configure(options: ServerOptions) -> (AntTpConfig, TestServer) {
    let _ = env_logger::builder().is_test(true).try_init();

    let listen_address = free_local_address();
    let https_listen_address = free_local_address();
    let grpc_listen_address = free_local_address();
    let admin_address = free_local_address();
    let cache_dir = clean_cache_dir(options.name);
    let admin_token_file = cache_dir.join("admin-token");

    let mut args: Vec<String> = vec![
        "anttp".into(),
        "--listen-address".into(), listen_address.to_string(),
        "--https-listen-address".into(), https_listen_address.to_string(),
        // a directory inside the one that is wiped, as a devnet's cache is kept next to the one given
        "--map-cache-directory".into(), cache_dir.join("cache").to_string_lossy().into_owned(),
        "--queue-directory".into(), cache_dir.join("queue").to_string_lossy().into_owned(),
        "--grpc-listen-address".into(), grpc_listen_address.to_string(),
        "--admin-port".into(), admin_address.port().to_string(),
        "--admin-token-file".into(), admin_token_file.to_string_lossy().into_owned(),
        "--contacts-file".into(), cache_dir.join("contacts.json").to_string_lossy().into_owned(),
        "--immutable-disk-cache-size".into(), "64".into(),
        // memory-only test data is lost when evicted, so keep plenty of slots (the default is 32)
        "--immutable-memory-cache-size".into(), "4096".into(),
    ];
    if !options.extra_args.iter().any(|arg| arg == "--app-private-seed") {
        // random per run, so pointer/PNR names never clash with earlier runs
        args.extend(["--app-private-seed".into(), format!("anttp-integration-tests-{}", uuid::Uuid::new_v4())]);
    }
    args.extend(options.extra_args);
    let config = AntTpConfig::try_parse_from(args).expect("invalid test server config");

    (config, TestServer { base_url: format!("http://{}", listen_address), grpc_url: format!("http://{}", grpc_listen_address), admin_address, admin_token_file })
}

/// Runs AntTP until it stops. The MCP test client adds a second cryptography provider to the build,
/// so rustls has to be told to use the one AntTP has when it is built by itself.
pub async fn run_server(config: AntTpConfig) -> std::io::Result<()> {
    install_crypto_provider();
    anttp::run_server(config).await
}

fn install_crypto_provider() {
    // fails if it is set already, which is fine
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

/// A free port, given out once. They are below those that systems use for `:0` and for outgoing
/// connections, or one could be taken by another test before the server listens on it.
fn free_local_address() -> SocketAddr {
    static NEXT: AtomicU16 = AtomicU16::new(0);
    let offset = (std::process::id() % 25 * 400) as u16;
    (0..10_000).map(|_| 21_000 + offset.wrapping_add(NEXT.fetch_add(1, Ordering::Relaxed)) % 10_000)
        .map(|port| SocketAddr::from(([127, 0, 0, 1], port)))
        .find(|address| TcpListener::bind(address).is_ok())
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

/// HTTP client that uses AntTP as its proxy, as browsers do, so that the API's own hosts reach it.
fn proxied_client(server: &TestServer) -> Client {
    Client::builder()
        .proxy(reqwest::Proxy::http(&server.base_url).expect("invalid proxy address"))
        .build().expect("failed to build HTTP client")
}

/// MCP client, connected to AntTP's MCP host.
pub async fn mcp_client(server: &TestServer) -> RunningService<RoleClient, ()> {
    let transport = StreamableHttpClientTransport::with_client(
        proxied_client(server), StreamableHttpClientTransportConfig::with_uri("http://v1.mcp.api/"));
    ().serve(transport).await.expect("failed to connect to the MCP host")
}

/// Calls an MCP tool and returns its structured result.
pub async fn call_tool(mcp: &RunningService<RoleClient, ()>, name: &'static str, arguments: serde_json::Value) -> Result<serde_json::Value, rmcp::ServiceError> {
    let request = rmcp::model::CallToolRequestParam { name: name.into(), arguments: arguments.as_object().cloned() };
    mcp.call_tool(request).await.map(|result| result.structured_content.expect("the tool returned no structured content"))
}

/// gRPC client for the command service.
#[cfg(not(grpc_disabled))]
pub async fn grpc_command_client(server: &TestServer) -> CommandServiceClient<tonic::transport::Channel> {
    CommandServiceClient::connect(server.grpc_url.clone()).await.expect("failed to connect to the gRPC listener")
}

/// gRPC client for the crypto service.
#[cfg(not(grpc_disabled))]
pub async fn grpc_crypto_client(server: &TestServer) -> CryptoServiceClient<tonic::transport::Channel> {
    CryptoServiceClient::connect(server.grpc_url.clone()).await.expect("failed to connect to the gRPC listener")
}

/// gRPC client for the identity service.
#[cfg(not(grpc_disabled))]
pub async fn grpc_identity_client(server: &TestServer) -> IdentityServiceClient<tonic::transport::Channel> {
    IdentityServiceClient::connect(server.grpc_url.clone()).await.expect("failed to connect to the gRPC listener")
}

/// gRPC client for the pointer service.
#[cfg(not(grpc_disabled))]
pub async fn grpc_pointer_client(server: &TestServer) -> PointerServiceClient<tonic::transport::Channel> {
    PointerServiceClient::connect(server.grpc_url.clone()).await.expect("failed to connect to the gRPC listener")
}

/// gRPC client for the PNR service.
#[cfg(not(grpc_disabled))]
pub async fn grpc_pnr_client(server: &TestServer) -> PnrServiceClient<tonic::transport::Channel> {
    PnrServiceClient::connect(server.grpc_url.clone()).await.expect("failed to connect to the gRPC listener")
}

impl Api {
    pub fn new(server: &TestServer, store_type: &str) -> Self {
        Api {
            base_url: server.base_url.clone(),
            client: proxied_client(server),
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
