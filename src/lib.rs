#![cfg_attr(test, allow(unused_imports, unused_variables, dead_code))]
pub mod admin;
mod background;
pub mod client;
pub mod config;
pub mod cors;
pub mod reserved_host;
pub mod controller;
pub mod service;
pub mod swagger_ui;
pub mod model;
pub mod error;
pub mod tool;
pub mod grpc;

use crate::client::disk_cache_generation::{wipe_if_stale, CACHE_GENERATION};
use crate::controller::*;
use actix_files::Files;
use actix_multipart::form::MultipartFormConfig;
use actix_web::web::Data;
use actix_web::{middleware, middleware::Logger, web, App, HttpResponse, HttpServer, Scope};
/*use ant_evm::EvmNetwork::{ArbitrumOne, ArbitrumSepoliaTest};
use ant_core::data::Wallet;
use autonomi::Network;*/
use config::anttp_config::AntTpConfig;
use config::target_network::TargetNetwork;
use log::{error, info};
use once_cell::sync::Lazy;
use std::{env, io};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use actix_web::http::Method;
use evmlib::wallet::Wallet;
use foyer::{BlockEngineConfig, Compression, DeviceBuilder, FsDeviceBuilder, HybridCache, HybridCacheBuilder, HybridCachePolicy, LfuConfig, PsyncIoEngineConfig, RecoverMode};
use mockall_double::double;
use rmcp_actix_web::transport::{StreamableHttpService};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use tokio::sync::Mutex;
#[cfg(not(grpc_disabled))]
use tonic::transport::Server;
use utoipa::OpenApi;
use crate::client::stored_chunks::StoredChunks;
use crate::reserved_host::{AnyReservedGuard, HostGuard, ReservedHost};
#[double]
use crate::client::CachingClient;
#[double]
use crate::client::ChunkCachingClient;
#[double]
use crate::client::PointerCachingClient;
#[double]
use crate::client::PublicDataCachingClient;
#[double]
use crate::client::StreamingClient;
#[double]
use crate::client::ArchiveCachingClient;
use crate::client::archive_caching_client::{build_archive_cache, ARCHIVE_CACHE_BYTES_PER_SLOT};
#[cfg(not(test))]
use crate::background::Background;
#[cfg(not(any(test, grpc_disabled)))]
use crate::background::GRPC_STOP_TIMEOUT;
#[cfg(not(grpc_disabled))]
use crate::grpc::cut_off::CutOffLayer;
#[cfg(not(grpc_disabled))]
use tokio_util::sync::CancellationToken;
use crate::client::client_harness::{check_devnet, disconnect_when_idle, ClientHarness};
use crate::client::write_queue::payment_batcher::full_payment;
use crate::client::write_queue::queue_store::QueueStore;
use client::command::executor::Executor;
use client::command::resume::{saved_commands, wait_until_ready};
/*use crate::client::command::access_checker::update_access_checker_command::UpdateAccessCheckerCommand;
use crate::client::command::bookmark_resolver::update_bookmark_resolver_command::UpdateBookmarkResolverCommand;*/
use crate::client::command::registry::CommandRegistry;
/*#[double]
use crate::service::access_checker::AccessChecker;
#[double]
use crate::service::bookmark_resolver::BookmarkResolver;*/
#[double]
use crate::service::pointer_name_resolver::PointerNameResolver;
use crate::service::pnr_service::PnrService;
use crate::model::pnr::{PnrRecord, PnrRecordType, PnrSignature, PnrZone, PnrZoneRecord};
use crate::service::crypto_service::{CryptoService, Crypto, CryptoContent, PublicKey, Verified};
use crate::service::identity_filter_service::IdentityFilterService;
use crate::service::identity_service::{Identity, IdentityList, IdentityRequest, IdentityService, KeyStatus};
use crate::service::chunk_service::{Chunk, ChunkService};
use crate::service::command_service::{self, CommandService};
use crate::client::command::command_details::{CommandErrorDetails, CommandPayload, CommandProgress, CommandQueuePosition, CommandState, ErrorKind, QueueType, Stage};
#[double]
use crate::service::file_service::FileService;
use crate::service::content_hash_service::ContentHashService;
use crate::service::pointer_service::{Pointer, PointerService};
use crate::service::archive_service::{ArchiveService, ArchiveForm, Upload, ArchiveResponse};
use crate::model::resolve::Resolve;
use crate::controller::permission_controller::AppPermission;
use crate::admin::permission::{AppState, Permissions};
use crate::admin::permission::PermissionService;
use crate::admin::contact::{ContactFile, ContactService, Contacts};
use crate::admin::AdminServices;
use crate::service::public_data_service::PublicDataService;
#[double]
use crate::service::resolver_service::ResolverService;
use crate::service::resolver_service::ContentObserver;
use crate::tool::McpTool;
#[cfg(not(grpc_disabled))]
use crate::grpc::archive_handler::{ArchiveHandler, ArchiveServiceServer};
#[cfg(not(grpc_disabled))]
use crate::grpc::pointer_handler::{PointerHandler, PointerServiceServer};
#[cfg(not(grpc_disabled))]
use crate::grpc::chunk_handler::{ChunkHandler, ChunkServiceServer};
#[cfg(not(grpc_disabled))]
use crate::grpc::command_handler::{CommandHandler, CommandServiceServer};
#[cfg(not(grpc_disabled))]
use crate::grpc::pnr_handler::{PnrHandler, PnrServiceServer};
#[cfg(not(grpc_disabled))]
use crate::grpc::public_data_handler::{PublicDataHandler, PublicServiceServer};
#[cfg(not(grpc_disabled))]
use crate::grpc::resolver_handler::{ResolverHandler, ResolverServiceServer};
#[cfg(not(grpc_disabled))]
use crate::grpc::crypto_handler::{CryptoHandler, CryptoServiceServer};
#[cfg(not(grpc_disabled))]
use crate::grpc::identity_handler::{IdentityHandler, IdentityServiceServer};

/// The servers starting or running in this process, for `stop_server`. A list, as a process can run
/// more than one server, e.g. in tests.
#[cfg(not(test))]
static SERVERS: Lazy<std::sync::Mutex<Vec<Arc<Background>>>> = Lazy::new(|| std::sync::Mutex::new(Vec::new()));

/// Largest multipart form accepted (whole archive uploads), matching the file limit of `ArchiveForm`.
const MULTIPART_TOTAL_LIMIT: usize = 1_000_000_000;
/// Finished commands kept in the history, for each slot of the command buffer.
const COMMAND_HISTORY_PER_SLOT: usize = 128;

/// OpenAPI document of the REST API.
#[derive(OpenApi)]
#[openapi(
    servers((url = "//v1.rest.api", description = "AntTP REST API, reached with AntTP as the proxy")),
    paths(
        chunk_controller::get_chunk,
        chunk_controller::get_chunk_binary,
        chunk_controller::post_chunk,
        chunk_controller::post_chunk_binary,
        pointer_controller::get_pointer,
        pointer_controller::post_pointer,
        pointer_controller::put_pointer,
        archive_controller::get_archive,
        archive_controller::get_archive_root,
        archive_controller::post_archive,
        archive_controller::post_archive_root,
        archive_controller::put_archive,
        archive_controller::put_archive_root,
        archive_controller::delete_archive,
        archive_controller::push_archive,
        public_data_controller::get_public_data,
        public_data_controller::post_public_data,
        public_data_controller::push_public_data,
        command_controller::get_commands,
        command_controller::get_command,
        command_controller::get_queues,
        pnr_controller::get_pnr,
        pnr_controller::post_mutable_pnr,
        pnr_controller::post_immutable_pnr,
        pnr_controller::put_pnr,
        pnr_controller::put_pnr_record,
        pnr_controller::get_pnr_record,
        pnr_controller::patch_pnr,
        resolver_controller::resolve,
        crypto_controller::get_public_key,
        crypto_controller::post_verify,
        crypto_controller::post_sign,
        identity_controller::post_identity,
        identity_controller::put_identity,
        identity_controller::get_identity,
        identity_controller::get_identities,
        permission_controller::get_permissions,
        /*crypto_controller::post_encrypt,
        crypto_controller::post_decrypt*/
    ),
    components(
        schemas(ArchiveForm, Upload, ArchiveResponse, Chunk, Pointer, PnrZone, PnrRecord, PnrRecordType, PnrSignature, PnrZoneRecord, Resolve, Crypto, CryptoContent, PublicKey, Verified,
            Identity, IdentityList, IdentityRequest, KeyStatus, AppPermission, AppState,
            command_service::Command, CommandState, Stage, CommandQueuePosition, QueueType, CommandErrorDetails, ErrorKind, CommandPayload, CommandProgress,
            command_service::CommandList, command_service::QueueList, command_service::Queue, command_service::CurrentCommand),
    )
)]
pub struct ApiDoc;

/// Routes of the REST API. They are only served on the API's own host, with paths from its root.
pub fn rest_api_scope(is_upload_enabled: bool, has_app_permissions: bool, openapi: utoipa::openapi::OpenApi) -> Scope {
    let mut scope = web::scope("")
        .guard(HostGuard(ReservedHost::RestApi))
        .route(reserved_host::OPENAPI_PATH, web::get().to(move || {
            let openapi = openapi.clone();
            async move { HttpResponse::Ok().json(openapi) }
        }))
        .route("/chunks/{address}", web::get().to(chunk_controller::get_chunk))
        .route("/binary/chunks/{address}", web::get().to(chunk_controller::get_chunk_binary))
        .route("/pointers/{address}", web::get().to(pointer_controller::get_pointer))
        .service(pnr_scope(is_upload_enabled))
        .route("/binary/public_data/{address}", web::get().to(public_data_controller::get_public_data))
        .route("/commands", web::get().to(command_controller::get_commands))
        .route("/commands/{id}", web::get().to(command_controller::get_command))
        .route("/queues", web::get().to(command_controller::get_queues))
        .route("/archives/{address}", web::get().to(archive_controller::get_archive_root))
        .route("/archives/{address}/{path:.*}", web::get().to(archive_controller::get_archive))
        .route("/resolve/{name}", web::get().to(resolver_controller::resolve))
        .route("/crypto/public_key", web::get().to(crypto_controller::get_public_key))
        .route("/crypto/verify/{public_key}", web::post().to(crypto_controller::post_verify))
        .route("/crypto/sign", web::post().to(crypto_controller::post_sign))
        .route("/identities", web::get().to(identity_controller::get_identities))
        .route("/identities/{address}", web::get().to(identity_controller::get_identity))
        //.route("/crypto/encrypt/{public_key}", web::post().to(crypto_controller::post_encrypt))
        //.route("/crypto/decrypt", web::post().to(crypto_controller::post_decrypt))
        .default_service(web::to(reserved_host::not_found));
    if has_app_permissions {
        scope = scope.route(admin::permission::middleware::PERMISSIONS_PATH, web::get().to(permission_controller::get_permissions));
    }
    if !is_upload_enabled {
        return scope;
    }
    scope
        .route("/chunks", web::post().to(chunk_controller::post_chunk))
        .route("/binary/chunks", web::post().to(chunk_controller::post_chunk_binary))
        .route("/pointers", web::post().to(pointer_controller::post_pointer))
        .route("/pointers/{address}", web::put().to(pointer_controller::put_pointer))
        .route("/identities", web::post().to(identity_controller::post_identity))
        .route("/identities/{address}", web::put().to(identity_controller::put_identity))
        .route("/multipart/archives", web::post().to(archive_controller::post_archive_root))
        .route("/multipart/archives/{path:.*}", web::post().to(archive_controller::post_archive))
        .route("/multipart/archives/{address}", web::put().to(archive_controller::put_archive_root))
        .route("/multipart/archives/{address}/{path:.*}", web::put().to(archive_controller::put_archive))
        .route("/archives/{address}/{path:.*}", web::delete().to(archive_controller::delete_archive))
        .route("/archives/{address}", web::post().to(archive_controller::push_archive))
        .route("/public_data/{address}", web::post().to(public_data_controller::push_public_data))
        .route("/binary/public_data", web::post().to(public_data_controller::post_public_data))
}

/// Largest request for a PNR zone. It leaves room for a zone that fills a chunk (4 MiB) to be sent with
/// more whitespace or escaping than it is stored with. The size of the zone itself is checked later.
const PNR_REQUEST_LIMIT: usize = 10 * 1024 * 1024;

fn pnr_scope(is_upload_enabled: bool) -> Scope {
    let scope = web::scope("/pnr")
        .app_data(web::JsonConfig::default().limit(PNR_REQUEST_LIMIT))
        .route("/{name}", web::get().to(pnr_controller::get_pnr))
        .route("/{name}/{record}", web::get().to(pnr_controller::get_pnr_record));
    if !is_upload_enabled {
        return scope;
    }
    scope
        .route("/mutable", web::post().to(pnr_controller::post_mutable_pnr))
        .route("/immutable", web::post().to(pnr_controller::post_immutable_pnr))
        .route("/{name}", web::put().to(pnr_controller::put_pnr))
        .route("/{name}", web::patch().to(pnr_controller::patch_pnr))
        .route("/{name}/{record}", web::put().to(pnr_controller::put_pnr_record))
}

/// How long a devnet has to answer at startup.
const DEVNET_TIMEOUT: Duration = Duration::from_secs(30);

fn startup_error(message: String) -> io::Error {
    error!("Cannot start: {}", message);
    io::Error::other(message)
}

// Wiring instances conflicts with mockall - ignore testing for this function
#[cfg(not(test))]
pub async fn run_server(ant_tp_config: AntTpConfig) -> io::Result<()> {
    run(ant_tp_config, None).await
}

/// The HTTP and HTTPS listeners of an app that has AntTP inside it. The app can open them on random
/// ports (port 0) before AntTP starts. Clients can connect from then on, and are answered once AntTP is ready.
#[cfg(not(test))]
pub struct Listeners {
    pub http: std::net::TcpListener,
    pub https: std::net::TcpListener,
}

/// What only an app that has AntTP inside it sets.
#[cfg(not(test))]
struct Embedded {
    listeners: Option<Listeners>,
    ready: tokio::sync::oneshot::Sender<AdminServices>,
}

/// As [`run_server`], for an app that has AntTP inside it:
///
/// - It serves on `listeners` if they are given, rather than on the HTTP and HTTPS addresses in the config.
/// - Instead of opening the admin port, it sends `ready` the services to choose which apps may write and
///   to keep contacts, once AntTP listens.
/// - It leaves signals, such as Ctrl+C, to the app, which stops AntTP with [`stop_server`].
///
/// The config needs files and directories of its own, as the defaults are those of an AntTP that the user
/// runs by itself. If they shared the contacts or permissions, one could undo what was blocked in the other.
#[cfg(not(test))]
pub async fn run_embedded_server(ant_tp_config: AntTpConfig, listeners: Option<Listeners>, ready: tokio::sync::oneshot::Sender<AdminServices>) -> io::Result<()> {
    run(ant_tp_config, Some(Embedded { listeners, ready })).await
}

/// Runs a server until it is stopped or fails, then stops what it left running.
#[cfg(not(test))]
async fn run(ant_tp_config: AntTpConfig, embedded: Option<Embedded>) -> io::Result<()> {
    struct Finish(Arc<Background>);
    impl Drop for Finish {
        fn drop(&mut self) {
            // it may have ended by itself, or been dropped before finishing
            SERVERS.lock().unwrap_or_else(|e| e.into_inner()).retain(|other| !Arc::ptr_eq(other, &self.0));
            self.0.mark_done();
        }
    }

    let background = Arc::new(Background::default());
    SERVERS.lock().unwrap_or_else(|e| e.into_inner()).push(background.clone());
    let _finish = Finish(background.clone());
    let result = serve(ant_tp_config, embedded, &background).await;
    background.stop().await;
    result
}

#[cfg(not(test))]
async fn serve(mut ant_tp_config: AntTpConfig, embedded: Option<Embedded>, background: &Arc<Background>) -> io::Result<()> {
    let (listeners, admin_services_ready) = embedded.map(|embedded| (embedded.listeners, embedded.ready)).unzip();
    let listeners = listeners.flatten();
    if let Some(listeners) = &listeners {
        // everything else that needs an address takes it from the config, such as CONNECT
        ant_tp_config.listen_address = listeners.http.local_addr()?;
        ant_tp_config.https_listen_address = listeners.https.local_addr()?;
    }
    // before anything else, as a devnet changes the wallet and directories to use
    let target_network = TargetNetwork::select(&mut ant_tp_config).map_err(startup_error)?;
    let evm_network = target_network.evm_network.clone();
    info!("EVM network: [{}]", evm_network);
    if target_network.devnet.is_some() {
        info!("Connecting to the devnet in [{}], with its own queue directory [{}] and cache directory [{}]",
            ant_tp_config.devnet_manifest, ant_tp_config.queue_directory, ant_tp_config.map_cache_directory);
    }
    for (name, address) in ant_tp_config.exposed_listeners() {
        log::warn!("The {} listener is on [{}], so other computers may be able to use your wallet and app key. Listen on 127.0.0.1 unless that is what you want",
            name, address);
    }
    let listen_address = ant_tp_config.listen_address.clone();
    let https_listen_address = ant_tp_config.https_listen_address.clone();
    #[cfg(not(grpc_disabled))]
    let grpc_listen_address = ant_tp_config.grpc_listen_address.clone();
    let wallet_private_key = ant_tp_config.wallet_private_key.clone();

    let queue_store = Arc::new(if ant_tp_config.uploads_disabled {
        QueueStore::closed("uploads are disabled")
    } else {
        QueueStore::open(&ant_tp_config.queue_directory, ant_tp_config.queue_size.saturating_mul(1024 * 1024))
            .with_full_payment(full_payment(ant_tp_config.command_threads, ant_tp_config.chunk_batch_size))
    });
    let _ = background.queue_store.set(queue_store.clone());
    if !ant_tp_config.uploads_disabled && let Some(reason) = queue_store.closed_reason() {
        log::error!("Cannot use the queue directory [{}], so network writes will be refused: {}. Set another one with --queue-directory",
            ant_tp_config.queue_directory, reason);
    } else if !ant_tp_config.uploads_disabled && let Err(e) = queue_store.check_writable() {
        log::error!("Cannot write to the queue directory [{}], so network writes will be refused until it can be: {}",
            ant_tp_config.queue_directory, e);
    }
    let hybrid_cache_data: Data<HybridCache<String, Vec<u8>>> = Data::new(build_foyer_cache(&ant_tp_config).await);
    let _ = background.hybrid_cache.set(hybrid_cache_data.clone());
    // let the cache finish opening so it can be closed cleanly, then stop before connecting or resuming writes
    if background.is_stopping() {
        return Ok(());
    }
    let stored_chunks = StoredChunks::new(hybrid_cache_data.clone(), target_network.id(), ant_tp_config.stored_chunk_expiry);
    let client_harness = ClientHarness::new(target_network.clone(), ant_tp_config.clone(), queue_store.clone()).with_stored_chunks(stored_chunks);
    let stop_connecting = client_harness.stopping();
    let client_harness_data = Data::new(Mutex::new(client_harness));
    let _ = background.network.set((client_harness_data.clone(), stop_connecting));

    let evm_wallet_data = if !wallet_private_key.is_empty() {
        Data::new(Wallet::new_from_private_key(evm_network, wallet_private_key.as_str())
            .expect("Failed to instantiate EvmWallet."))
    } else {
        Data::new(Wallet::new_with_random_wallet(evm_network))
    };
    if target_network.devnet.is_some() {
        let Some(result) = background.stopping().run_until_cancelled(
            check_devnet(&client_harness_data, &evm_wallet_data, DEVNET_TIMEOUT)
        ).await else {
            return Ok(());
        };
        result.map_err(startup_error)?;
        info!("Connected to the devnet");
    }
    
    let command_registry = Arc::new(CommandRegistry::new(ant_tp_config.command_buffer_size.saturating_mul(COMMAND_HISTORY_PER_SLOT)));
    let mut saved_commands = saved_commands(&client_harness_data, &queue_store);
    if !saved_commands.is_empty() && wallet_private_key.is_empty() {
        // they would fail for good without a wallet
        log::warn!("[{}] network writes from an earlier run did not finish. They are kept in [{}] until AntTP is started with a wallet",
            saved_commands.len(), ant_tp_config.queue_directory);
        saved_commands.clear();
    } else if !saved_commands.is_empty() {
        info!("Resuming [{}] network writes from an earlier run once connected", saved_commands.len());
        queue_store.resuming.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    let command_queue = Executor::start_with(ant_tp_config.command_buffer_size, ant_tp_config.command_threads, command_registry.clone(),
        saved_commands, wait_until_ready(client_harness_data.clone(), queue_store.clone()), background.commands.clone());
    background.commands.spawn_to_end(disconnect_when_idle(client_harness_data.clone(), background.commands.clone()));

    let caching_client = CachingClient::new(client_harness_data, ant_tp_config.clone(), hybrid_cache_data.clone(), Data::new(command_queue), queue_store);
    let caching_client_data = Data::new(caching_client.clone());

    let chunk_caching_client = ChunkCachingClient::new(caching_client.clone());
    let streaming_client = StreamingClient::new(chunk_caching_client.clone(), ant_tp_config.clone());
    let archive_cache = build_archive_cache(archive_cache_capacity(&ant_tp_config));
    let archive_caching_client = ArchiveCachingClient::new(caching_client.clone(), streaming_client.clone(), archive_cache);
    let pointer_caching_client = PointerCachingClient::new(caching_client.clone());
    let public_data_caching_client = PublicDataCachingClient::new(caching_client.clone(), streaming_client.clone());

    let pointer_name_resolver_data = Data::new(PointerNameResolver::new(pointer_caching_client.clone(), chunk_caching_client.clone(), ant_tp_config.get_resolver_private_key().expect("invalid resolver seed"), ant_tp_config.cached_mutable_ttl));

    /*let bookmark_resolver_data = hydrate_bookmark_resolver(
        &ant_tp_config, &command_executor, &caching_client, &streaming_client, pointer_name_resolver_data.clone()).await;
    let access_checker_data = hydrate_access_checker(
        &ant_tp_config, &command_executor, &caching_client, &streaming_client, &bookmark_resolver_data, &pointer_name_resolver_data).await;*/

    // before listening, so that AntTP doesn't start if it can't be read
    let permissions_data = if ant_tp_config.app_permissions {
        Some(Data::new(Permissions::open(&ant_tp_config.permissions_file).map_err(|e| startup_error(e.to_string()))?))
    } else {
        None
    };
    let contacts = Arc::new(Contacts::open(ContactFile::new(&ant_tp_config.contacts_file)).map_err(|e| startup_error(e.to_string()))?);
    // an app allowed by name has to be allowed again once the name leads elsewhere
    let content_observer = permissions_data.clone().map(|permissions| -> ContentObserver {
        Arc::new(move |host, address| permissions.content_served(host, address))
    });

    let resolver_service_data = Data::new(
        ResolverService::new(archive_caching_client.clone(), /*pointer_caching_client.clone(), access_checker_data.clone(), bookmark_resolver_data.clone(),*/ pointer_name_resolver_data.clone(), ant_tp_config.cached_mutable_ttl)
            .with_content_observer(content_observer)
    );

    let permission_service = permissions_data.clone().map(|permissions| PermissionService::new(permissions, resolver_service_data.get_ref().clone()));

    // define services
    let file_service = FileService::new(chunk_caching_client.clone(), ant_tp_config.download_threads);
    let command_service_data = Data::new(CommandService::new(command_registry, Executor::queues(ant_tp_config.command_buffer_size, ant_tp_config.command_threads)));
    let chunk_service_data = Data::new(ChunkService::new(chunk_caching_client.clone(), resolver_service_data.get_ref().clone()));
    let pointer_service_data = Data::new(PointerService::new(pointer_caching_client.clone(), ant_tp_config.clone(), resolver_service_data.get_ref().clone()));
    let public_data_service_data = Data::new(PublicDataService::new(public_data_caching_client.clone(), resolver_service_data.get_ref().clone()));
    let crypto_service_data = Data::new(CryptoService::new(ant_tp_config.clone()));
    let identity_service_data = Data::new(IdentityService::new(chunk_caching_client.clone(), pointer_service_data.clone(), crypto_service_data.get_ref().clone(), ant_tp_config.clone()));
    let identity_filter_service_data = Data::new(IdentityFilterService::new(contacts.clone(), identity_service_data.clone(), Duration::from_secs(ant_tp_config.signature_hash_timeout)));
    let admin_services = AdminServices { permission_service, contact_service: ContactService::new(contacts, identity_service_data.get_ref().clone()) };
    let archive_service_data = Data::new(ArchiveService::new(
        public_data_service_data.get_ref().clone(),
        archive_caching_client.clone(),
        file_service.clone(),
        resolver_service_data.get_ref().clone(),
        identity_service_data.clone(),
        identity_filter_service_data.clone(),
        ant_tp_config.clone()
    ));
    let content_hash_service_data = Data::new(ContentHashService::from_file_service(hybrid_cache_data.clone(), file_service.clone()));
    let pnr_service_data = Data::new(PnrService::new(chunk_caching_client.clone(), pointer_service_data.clone(), identity_service_data.clone(), identity_filter_service_data.clone()));

    // MCP
    let mcp_tool = McpTool::new(
        command_service_data.clone(),
        chunk_service_data.clone(),
        pnr_service_data.clone(),
        public_data_service_data.clone(),
        pointer_service_data.clone(),
        archive_service_data.clone(),
        resolver_service_data.clone(),
        crypto_service_data.clone(),
        identity_service_data.clone(),
    );
    let mcp_tool_service = StreamableHttpService::builder()
        .service_factory(Arc::new(move || { Ok(mcp_tool.clone()) }))
        .session_manager(Arc::new(LocalSessionManager::default())) // Local session management
        .stateful_mode(true) // Enable stateful session management
        .sse_keep_alive(Duration::from_secs(30)) // Keep-alive pings every 30 seconds
        .build();

    // GRPC
    #[cfg(not(grpc_disabled))]
    if ant_tp_config.is_grpc_enabled() {
        let pointer_handler = PointerHandler::new(pointer_service_data.clone());
        let chunk_handler = ChunkHandler::new(chunk_service_data.clone());
        let command_handler = CommandHandler::new(command_service_data.clone());
        let pnr_handler = PnrHandler::new(pnr_service_data.clone());
        let public_data_handler = PublicDataHandler::new(public_data_service_data.clone());
        let archive_handler = ArchiveHandler::new(archive_service_data.clone());
        let resolver_handler = ResolverHandler::new(resolver_service_data.clone());
        let crypto_handler = CryptoHandler::new(crypto_service_data.clone(), identity_service_data.clone());
        let identity_handler = IdentityHandler::new(identity_service_data.clone());

        info!("Starting Tonic (gRPC) listener on port {}", grpc_listen_address);
        let listeners = background.listeners.clone();
        background.listeners.spawn_to_end(async move {
            let cut_off = CancellationToken::new();
            let server = Server::builder()
                .layer(CutOffLayer { cut_off: cut_off.clone() })
                .add_service(PointerServiceServer::new(pointer_handler))
                .add_service(ChunkServiceServer::new(chunk_handler))
                .add_service(CommandServiceServer::new(command_handler))
                .add_service(PnrServiceServer::new(pnr_handler).max_decoding_message_size(PNR_REQUEST_LIMIT))
                .add_service(PublicServiceServer::new(public_data_handler))
                .add_service(ArchiveServiceServer::new(archive_handler))
                .add_service(ResolverServiceServer::new(resolver_handler))
                .add_service(CryptoServiceServer::new(crypto_handler))
                .add_service(IdentityServiceServer::new(identity_handler))
                .serve_with_shutdown(grpc_listen_address, listeners.stopping());
            // a client can keep a call open for as long as it likes
            let end_calls = async {
                listeners.stopping().await;
                tokio::time::sleep(GRPC_STOP_TIMEOUT).await;
                log::warn!("ending gRPC calls that did not finish within {:?}", GRPC_STOP_TIMEOUT);
                cut_off.cancel();
                // for the clients to be told
                tokio::time::sleep(Duration::from_secs(1)).await;
            };
            tokio::select! {
                result = server => if let Err(e) = result {
                    log::error!("gRPC server error: {}", e);
                },
                _ = end_calls => {}
            }
        });
    } else {
        #[cfg(not(grpc_disabled))]
        info!("Tonic (gRPC) listener disabled");
    }

    #[cfg(grpc_disabled)]
    {
        info!("Tonic (gRPC) listener disabled (not built)");
    }

    let (admin_port, admin_token_file) = (ant_tp_config.admin_port, ant_tp_config.admin_token_file.clone());
    let actix_config = ant_tp_config.clone();
    let openapi = ApiDoc::openapi();
    let actix_server = HttpServer::new(move || {
        let is_upload_enabled = !actix_config.uploads_disabled;
        // the last one added runs first: preflight requests are answered by CORS, and still logged
        let mut app = App::new()
            .wrap(middleware::Compress::default()) // enable compression
            .wrap(cors::build_cors(&actix_config))
            .wrap(middleware::Condition::new(actix_config.app_permissions, middleware::from_fn(admin::permission::middleware::check)))
            .wrap(middleware::from_fn(reserved_host::add_nosniff))
            .wrap(Logger::default())
            .route(
                "",
                web::method(Method::CONNECT).to(connect_controller::forward)
            )
            // reserved hosts come before content, so that they are never resolved as names
            .service(rest_api_scope(is_upload_enabled, actix_config.app_permissions, openapi.clone()));
        if is_upload_enabled && !actix_config.mcp_tools_disabled {
            app = app.service(
                web::scope("")
                    .guard(HostGuard(ReservedHost::McpApi))
                    .service(mcp_tool_service.clone().scope_with_path("/"))
                    .default_service(web::to(reserved_host::not_found))
            );
        }
        if let Some(permissions_data) = &permissions_data {
            app = app.app_data(permissions_data.clone());
        }
        let app = app
            .service(
                web::scope("")
                    .guard(HostGuard(ReservedHost::Swagger))
                    .configure(swagger_ui::configure)
                    .default_service(web::to(reserved_host::not_found))
            )
            // any other reserved host, including the MCP host while MCP is disabled
            .service(web::scope("").guard(AnyReservedGuard).default_service(web::to(reserved_host::not_found)))
            .route(
                "/{path:.*}",
                web::get().to(file_controller::get_public_data),
            )
            .route(
                "/{path:.*}",
                web::head().to(file_controller::head_public_data),
            )
            .app_data(Data::new(actix_config.clone()))
            .app_data(caching_client_data.clone())
            .app_data(evm_wallet_data.clone())
            .app_data(hybrid_cache_data.clone())
            //.app_data(access_checker_data.clone())
            //.app_data(bookmark_resolver_data.clone())
            .app_data(pointer_name_resolver_data.clone())
            .app_data(command_service_data.clone())
            .app_data(chunk_service_data.clone())
            .app_data(pointer_service_data.clone())
            .app_data(crypto_service_data.clone())
            .app_data(identity_service_data.clone())
            .app_data(identity_filter_service_data.clone())
            .app_data(content_hash_service_data.clone())
            .app_data(archive_service_data.clone())
            .app_data(public_data_service_data.clone())
            .app_data(resolver_service_data.clone())
            .app_data(pnr_service_data.clone())
            .app_data(web::PayloadConfig::new(1024 * 1024 * 10))
            // the form-wide limit defaults to 50 MiB, which would override the 1 GB file limit of ArchiveForm
            .app_data(MultipartFormConfig::default().total_limit(MULTIPART_TOTAL_LIMIT));

        if actix_config.static_file_directory != "" {
            app.service(Files::new(
                "/static",
                actix_config.static_file_directory.clone(),
            ))
        } else {
            app
        }
    });
    let actix_server = match listeners {
        Some(listeners) => actix_server.listen(listeners.http)?.listen_rustls_0_23(listeners.https, rustls_config())?,
        None => actix_server.bind(listen_address)?.bind_rustls_0_23(https_listen_address, rustls_config())?,
    };
    let actix_server = if admin_services_ready.is_some() { actix_server.disable_signals() } else { actix_server };

    if admin_services_ready.is_none() {
        let has_app_permissions = admin_services.permission_service.is_some();
        match admin::start(admin_port, &admin_token_file, admin_services.clone()) {
            Ok(admin_server) => {
                let _ = background.admin_server.set(admin_server.handle());
                tokio::spawn(admin_server);
            }
            // without it, no app could be allowed
            Err(e) if has_app_permissions => return Err(e),
            Err(e) => error!("{}. AntTP runs without it, so contacts can't be managed. Set another port with --admin-port", e),
        }
    }
    let actix_server = actix_server.run();

    if !background.set_running(actix_server.handle()) {
        // stop_server was called while Actix was starting; poll the server while stopping it
        let _ = tokio::join!(actix_server.handle().stop(false), actix_server);
        return Ok(());
    }
    if let Some(ready) = admin_services_ready {
        // only now, as the app may stop AntTP as soon as it is ready
        let _ = ready.send(admin_services);
    }

    info!("Starting Actix listeners on [{}] (HTTP) and [{}] (HTTPS)", listen_address, https_listen_address);
    actix_server.await
}

/*async fn hydrate_access_checker(ant_tp_config: &AntTpConfig,
                                command_executor: &Sender<Box<dyn Command>>,
                                caching_client: &CachingClient,
                                streaming_client: &StreamingClient,
                                bookmark_resolver_data: &Data<Mutex<BookmarkResolver>>,
                                pointer_name_resolver_data: &Data<PointerNameResolver>,
) -> Data<Mutex<AccessChecker>> {
    let access_checker_data = Data::new(Mutex::new(AccessChecker::new()));
    let update_access_checker_command = Box::new(
        UpdateAccessCheckerCommand::new(
            Data::new(Mutex::new(caching_client.clone())),
            Data::new(Mutex::new(streaming_client.clone())),
            ant_tp_config.clone(),
            access_checker_data.clone(),
            bookmark_resolver_data.clone(),
            pointer_name_resolver_data.clone(),
        ),
    );
    command_executor.send(update_access_checker_command).await.expect("failed to send UpdateAccessCheckerCommand");
    access_checker_data
}*/

/*async fn hydrate_bookmark_resolver(ant_tp_config: &AntTpConfig,
                                   command_executor: &Sender<Box<dyn Command>>,
                                   caching_client: &CachingClient,
                                   streaming_client: &StreamingClient,
                                   pointer_name_resolver_data: Data<PointerNameResolver>,
) -> Data<Mutex<BookmarkResolver>> {
    let access_checker_data = Data::new(Mutex::new(AccessChecker::new()));
    let bookmark_resolver_data = Data::new(Mutex::new(BookmarkResolver::new()));
    let update_bookmark_resolver_command = Box::new(
        UpdateBookmarkResolverCommand::new(
            Data::new(Mutex::new(caching_client.clone())),
            Data::new(Mutex::new(streaming_client.clone())),
            ant_tp_config.clone(),
            access_checker_data.clone(),
            bookmark_resolver_data.clone(),
            pointer_name_resolver_data.clone(),
        )
    );
    command_executor.send(update_bookmark_resolver_command).await.expect("failed to send UpdateBookmarkResolverCommand");
    bookmark_resolver_data
}*/

/// Minimum memory cache slots per foyer shard.
const MIN_SLOTS_PER_SHARD: usize = 8;

/// foyer splits the memory cache evenly between shards, so with one shard per download thread a
/// small cache leaves each shard only a slot or two (e.g. 32 slots / 16 threads), and a file's
/// chunks evict each other when they hash to the same shard. Use up to one shard per download
/// thread, but keep at least MIN_SLOTS_PER_SHARD slots in each.
fn memory_cache_shards(memory_cache_size: usize, download_threads: usize) -> usize {
    (memory_cache_size / MIN_SLOTS_PER_SHARD).clamp(1, download_threads.max(1))
}

/// Memory budget in bytes for the decoded archive index cache, derived from
/// `--immutable-memory-cache-size`. `0` disables it.
fn archive_cache_capacity(app_config: &AntTpConfig) -> usize {
    app_config.immutable_memory_cache_size.saturating_mul(ARCHIVE_CACHE_BYTES_PER_SLOT)
}

async fn build_foyer_cache(app_config: &AntTpConfig) -> HybridCache<String, Vec<u8>> {
    let cache_dir = if app_config.map_cache_directory.is_empty() {
        env::temp_dir().to_str().unwrap().to_owned() + "/anttp/cache/"
    } else {
        app_config.map_cache_directory.clone()
    };

    // foyer always keeps the newest entry, even at capacity 0, so a memory cache size of 0
    // uses an admission filter that rejects every entry instead. Entries are still returned
    // to the caller and written to the disk cache (if any), but are not kept in memory.
    let memory_cache_disabled = app_config.immutable_memory_cache_size == 0;
    let memory_cache_size = app_config.immutable_memory_cache_size.max(1);
    let mut memory_builder = HybridCacheBuilder::new()
        .with_name("anttp-hybrid-cache")
        .with_flush_on_close(true)
        .with_policy(HybridCachePolicy::WriteOnInsertion)
        .memory(memory_cache_size)
        .with_shards(memory_cache_shards(memory_cache_size, app_config.download_threads))
        .with_eviction_config(LfuConfig::default());
    if memory_cache_disabled {
        memory_builder = memory_builder.with_filter(|_: &String, _: &Vec<u8>| false);
    }
    let builder = memory_builder.storage();

    // if the check fails, the disk cache may hold bad entries, so run without it
    let use_disk_cache = app_config.immutable_disk_cache_size > 0
        && match wipe_if_stale(Path::new(cache_dir.as_str()), CACHE_GENERATION) {
            Ok(_) => true,
            Err(e) => {
                error!("Starting without the disk cache, so data stored with x-store-type 'disk' is only kept in memory. \
                    Check that AntTP can create, read and delete files in [{}], then restart: {}", cache_dir, e);
                false
            }
        };

    if use_disk_cache {
        let device = FsDeviceBuilder::new(Path::new(cache_dir.as_str()))
            .with_capacity(app_config.immutable_disk_cache_size * 1024 * 1024)
            .build().expect("Failed to build FsDevice");

        builder
            .with_io_engine_config(PsyncIoEngineConfig::new())
            .with_engine_config(BlockEngineConfig::new(device))
            .with_recover_mode(RecoverMode::Quiet)
            .with_compression(Compression::None) // as chunks are already compressed
            .with_spawner(tokio::runtime::Builder::new_multi_thread()
                              .enable_all()
                              .worker_threads(4)
                              .max_blocking_threads(8)
                              .build()
                              .unwrap()
                              .into()
            )
            .build().await.expect("Failed to build hybrid in-memory/on-disk cache")
    } else {
        builder.build().await.expect("Failed to build in-memory cache")
    }
}

/// Stops every server starting or running in this process, along with its background tasks.
/// Requests that are being answered may take up to 30 seconds to finish.
///
/// Once this returns, nothing is still starting, being paid for or uploaded, all ports are closed,
/// and the queue and cache directories can be used again, so a server can be started again in the
/// same process. Network writes that have not finished stay in the queue directory, and the next
/// server that uses it resumes them.
#[cfg(not(test))]
pub async fn stop_server() -> Result<(), String> {
    let servers: Vec<_> = SERVERS.lock().unwrap_or_else(|e| e.into_inner()).drain(..).collect();
    if servers.is_empty() {
        return Err("Actix server handle not found or already stopped".to_string());
    }
    futures_util::future::join_all(servers.into_iter().map(|background| async move {
        background.request_stop().await;
    })).await;
    Ok(())
}

fn rustls_config() -> rustls::ServerConfig {
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(["*".to_owned()]).unwrap();
    let cert_file = cert.pem();
    let key_file = signing_key.serialize_pem();

    let cert_file = &mut io::BufReader::new(cert_file.as_bytes());
    let key_file = &mut io::BufReader::new(key_file.as_bytes());

    let cert_chain = rustls_pemfile::certs(cert_file)
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let mut keys = rustls_pemfile::pkcs8_private_keys(key_file)
        .collect::<Result<Vec<_>, _>>()
        .unwrap();


    let mut config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(
            cert_chain,
            rustls::pki_types::PrivateKeyDer::Pkcs8(keys.remove(0)),
        )
        .unwrap();

    const H1_ALPN: &[u8] = b"http/1.1";
    const H2_ALPN: &[u8] = b"h2";

    config.alpn_protocols.push(H2_ALPN.to_vec());
    config.alpn_protocols.push(H1_ALPN.to_vec());

    config
}

#[cfg(test)]
mod tests {
    use super::{build_foyer_cache, memory_cache_shards};

    #[test]
    fn test_openapi_describes_each_command_field() {
        use utoipa::OpenApi;
        let openapi = serde_json::to_value(super::ApiDoc::openapi()).unwrap();
        let schemas = &openapi["components"]["schemas"];
        for schema in ["Command", "CommandState", "Stage", "CommandQueuePosition", "QueueType", "CommandErrorDetails", "ErrorKind", "CommandPayload", "CommandProgress",
            "CommandList", "QueueList", "Queue", "CurrentCommand"] {
            assert!(schemas.get(schema).is_some(), "[{}] is not in the OpenAPI schemas", schema);
        }
        let stages = &schemas["Stage"];
        assert!(stages.to_string().contains("CHECKING_PAYMENT"), "{}", stages);
    }

    #[test]
    fn test_openapi_describes_the_command_filters() {
        use utoipa::OpenApi;
        let openapi = serde_json::to_value(super::ApiDoc::openapi()).unwrap();
        let parameters = openapi["paths"]["/commands"]["get"]["parameters"].as_array().unwrap();
        assert_eq!(parameters.len(), 12);
        for parameter in parameters {
            assert_eq!((&parameter["in"], &parameter["required"]), (&"query".into(), &false.into()), "{}", parameter);
        }
        let state = parameters.iter().find(|parameter| parameter["name"] == "state").unwrap();
        assert_eq!((&state["style"], &state["explode"]), (&"form".into(), &true.into()), "{}", state);
        assert!(openapi["paths"]["/commands/{id}"]["get"].is_object() && openapi["paths"]["/queues"]["get"].is_object());
        assert!(openapi["paths"]["/identities"]["get"].is_object() && openapi["components"]["schemas"]["IdentityList"].is_object());
    }
    use crate::client::hybrid_cache_ext::HybridCacheExt;
    use crate::config::anttp_config::AntTpConfig;
    use clap::Parser;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct RepeatedReads {
        /// how many reads had to fetch (i.e. missed the cache)
        fetches: usize,
        /// bytes of disk actually allocated in the cache directory, which grows as foyer writes
        /// entries, as its cache files are sparse
        disk_bytes_written: u64,
    }

    /// Reads the same key `reads` times through a cache built from `args`.
    async fn repeated_reads(args: &[&str], reads: usize) -> RepeatedReads {
        repeated_reads_of(args, &["chunk"], reads).await
    }

    /// Reads `keys` in turn, `reads` times in total, through a cache built from `args`.
    async fn repeated_reads_of(args: &[&str], keys: &[&str], reads: usize) -> RepeatedReads {
        let cache_dir = tempfile::tempdir().unwrap();
        let cache_dir_arg = cache_dir.path().to_str().unwrap().to_string();
        let mut all_args = vec!["anttp", "--map-cache-directory", cache_dir_arg.as_str()];
        all_args.extend_from_slice(args);
        let cache = build_foyer_cache(&AntTpConfig::try_parse_from(all_args).unwrap()).await;

        let fetches = Arc::new(AtomicUsize::new(0));
        for read in 0..reads {
            let fetches = fetches.clone();
            let entry = cache.get_or_fetch_once(keys[read % keys.len()], || async move {
                fetches.fetch_add(1, Ordering::SeqCst);
                Ok(vec![1u8; 4 * 1024 * 1024])
            }).await.unwrap();
            assert_eq!(entry.value().len(), 4 * 1024 * 1024);
            // let the disk cache flush the entry before the next read
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        RepeatedReads { fetches: fetches.load(Ordering::SeqCst), disk_bytes_written: allocated_bytes(cache_dir.path()) }
    }

    fn allocated_bytes(dir: &std::path::Path) -> u64 {
        use std::os::unix::fs::MetadataExt;
        std::fs::read_dir(dir).unwrap()
            .map(|entry| entry.unwrap().metadata().unwrap())
            .filter(|metadata| metadata.is_file())
            .map(|metadata| metadata.blocks() * 512)
            .sum()
    }

    async fn fetches_for_repeated_reads(args: &[&str], reads: usize) -> usize {
        repeated_reads(args, reads).await.fetches
    }

    #[tokio::test]
    async fn test_foyer_cache_with_memory_and_disk_disabled_caches_nothing() {
        let fetches = fetches_for_repeated_reads(&["--immutable-memory-cache-size", "0", "--immutable-disk-cache-size", "0"], 3).await;
        assert_eq!(fetches, 3);
    }

    #[tokio::test]
    async fn test_foyer_cache_with_memory_disabled_caches_on_disk() {
        let fetches = fetches_for_repeated_reads(&["--immutable-memory-cache-size", "0", "--immutable-disk-cache-size", "64"], 3).await;
        assert_eq!(fetches, 1);
    }

    #[tokio::test]
    async fn test_foyer_cache_with_memory_enabled_caches_in_memory() {
        let fetches = fetches_for_repeated_reads(&["--immutable-memory-cache-size", "1", "--immutable-disk-cache-size", "0"], 3).await;
        assert_eq!(fetches, 1);
    }

    #[tokio::test]
    async fn test_foyer_cache_does_not_rewrite_memory_hits_to_disk() {
        let reads = repeated_reads(&["--immutable-memory-cache-size", "4", "--immutable-disk-cache-size", "256"], 20).await;
        assert_eq!(reads.fetches, 1);
        // one 4 MB entry, plus block and metadata overhead; rewriting every hit would write ~80 MB
        assert!(reads.disk_bytes_written < 12 * 1024 * 1024, "wrote {} bytes to disk", reads.disk_bytes_written);
    }

    #[tokio::test]
    async fn test_foyer_cache_does_not_rewrite_disk_hits_to_disk() {
        // with one memory slot, alternating two keys evicts each one, so later reads hit disk.
        // foyer's get_or_fetch doesn't rewrite these, but disk hits must stay write-free too
        let reads = repeated_reads_of(&["--immutable-memory-cache-size", "1", "--immutable-disk-cache-size", "256"], &["a", "b"], 20).await;
        assert_eq!(reads.fetches, 2);
        // two 4 MB entries, plus block and metadata overhead
        assert!(reads.disk_bytes_written < 16 * 1024 * 1024, "wrote {} bytes to disk", reads.disk_bytes_written);
    }

    /// Opens a cache in `cache_dir`, stores "chunk" if it isn't cached, and closes the cache
    /// again. Returns whether "chunk" was already cached.
    async fn cached_across_restart(cache_dir: &std::path::Path, disk_cache_size: &str) -> bool {
        let cache = build_foyer_cache(&AntTpConfig::try_parse_from([
            "anttp", "--map-cache-directory", cache_dir.to_str().unwrap(), "--immutable-disk-cache-size", disk_cache_size,
        ]).unwrap()).await;
        let cached = cache.get("chunk").await.unwrap().is_some();
        if !cached {
            cache.insert("chunk".to_string(), vec![1u8; 1024]);
        }
        cache.close().await.unwrap();
        cached
    }

    #[tokio::test]
    async fn test_foyer_cache_is_wiped_when_generation_changes() {
        let cache_dir = tempfile::tempdir().unwrap();
        let marker = cache_dir.path().join(".anttp-cache-generation");

        assert!(!cached_across_restart(cache_dir.path(), "64").await);
        assert!(cached_across_restart(cache_dir.path(), "64").await);

        std::fs::write(&marker, "0").unwrap();
        assert!(!cached_across_restart(cache_dir.path(), "64").await);
        assert!(cached_across_restart(cache_dir.path(), "64").await);

        // a cache from before the marker existed
        std::fs::remove_file(&marker).unwrap();
        assert!(!cached_across_restart(cache_dir.path(), "64").await);
    }

    #[tokio::test]
    async fn test_foyer_cache_runs_in_memory_when_generation_check_fails() {
        let cache_dir = tempfile::tempdir().unwrap();
        let foyer_file = cache_dir.path().join("foyer-storage-direct-fs-00000000");
        std::fs::write(&foyer_file, "cached").unwrap();
        // a directory in place of the marker can't be read
        std::fs::create_dir(cache_dir.path().join(".anttp-cache-generation")).unwrap();

        let cache = build_foyer_cache(&AntTpConfig::try_parse_from([
            "anttp", "--map-cache-directory", cache_dir.path().to_str().unwrap(), "--immutable-disk-cache-size", "64",
        ]).unwrap()).await;
        cache.insert("chunk".to_string(), vec![1u8; 1024]);
        assert!(cache.get("chunk").await.unwrap().is_some());
        cache.close().await.unwrap();

        // foyer didn't open the directory
        assert_eq!(std::fs::read_to_string(&foyer_file).unwrap(), "cached");
        assert_eq!(std::fs::read_dir(cache_dir.path()).unwrap().count(), 2);
    }

    #[tokio::test]
    async fn test_foyer_cache_is_not_wiped_when_disk_cache_is_disabled() {
        let cache_dir = tempfile::tempdir().unwrap();
        let foyer_file = cache_dir.path().join("foyer-storage-direct-fs-00000000");
        std::fs::write(&foyer_file, "cached").unwrap();

        cached_across_restart(cache_dir.path(), "0").await;
        assert!(foyer_file.exists());
        assert!(!cache_dir.path().join(".anttp-cache-generation").exists());
    }

    #[test]
    fn test_memory_cache_shards_keeps_min_slots_per_shard() {
        assert_eq!(memory_cache_shards(32, 16), 4);
        assert_eq!(memory_cache_shards(16, 16), 2);
        assert_eq!(memory_cache_shards(1, 16), 1);
    }

    #[test]
    fn test_memory_cache_shards_limited_by_download_threads() {
        assert_eq!(memory_cache_shards(4096, 16), 16);
        assert_eq!(memory_cache_shards(4096, 8), 8);
        assert_eq!(memory_cache_shards(4096, 0), 1);
    }

    #[test]
    fn test_archive_cache_capacity_scales_with_memory_cache_size() {
        let default = AntTpConfig::try_parse_from(["anttp"]).unwrap();
        assert_eq!(super::archive_cache_capacity(&default), 64 * 1024 * 1024);

        let disabled = AntTpConfig::try_parse_from(["anttp", "--immutable-memory-cache-size", "0"]).unwrap();
        assert_eq!(super::archive_cache_capacity(&disabled), 0);

        let small = AntTpConfig::try_parse_from(["anttp", "--immutable-memory-cache-size", "4"]).unwrap();
        assert_eq!(super::archive_cache_capacity(&small), 8 * 1024 * 1024);
    }
}
