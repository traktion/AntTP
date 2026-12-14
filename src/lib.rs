#![cfg_attr(test, allow(unused_imports, unused_variables, dead_code))]
pub mod client;
pub mod config;
pub mod controller;
pub mod service;
pub mod model;
pub mod error;
pub mod tool;
pub mod grpc;

use crate::client::disk_cache_generation::{wipe_if_stale, CACHE_GENERATION};
use crate::controller::*;
use actix_files::Files;
use actix_multipart::form::MultipartFormConfig;
use actix_web::dev::ServerHandle;
use actix_web::web::Data;
use actix_web::{middleware, middleware::Logger, web, App, HttpServer};
/*use ant_evm::EvmNetwork::{ArbitrumOne, ArbitrumSepoliaTest};
use ant_core::data::Wallet;
use autonomi::Network;*/
use config::anttp_config::AntTpConfig;
use log::{error, info};
use once_cell::sync::Lazy;
use std::{env, io};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use actix_web::http::Method;
use async_job::Runner;
use evmlib::Network::{ArbitrumOne, ArbitrumSepoliaTest};
use evmlib::wallet::Wallet;
use foyer::{BlockEngineConfig, Compression, DeviceBuilder, FsDeviceBuilder, HybridCache, HybridCacheBuilder, HybridCachePolicy, LfuConfig, PsyncIoEngineConfig, RecoverMode};
use indexmap::IndexMap;
use mockall_double::double;
use rmcp_actix_web::transport::{StreamableHttpService};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
#[cfg(not(grpc_disabled))]
use tokio::sync::oneshot;
use tokio::sync::Mutex;
#[cfg(not(grpc_disabled))]
use tonic::transport::Server;
use utoipa::OpenApi;
use utoipa_swagger_ui::SwaggerUi;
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
use crate::client::client_harness::ClientHarness;
use crate::client::write_queue::chunk_batcher::MAX_CHUNK_BATCH_SIZE;
use crate::client::write_queue::queue_store::QueueStore;
use crate::client::write_queue::waiting_writes::WaitingWrites;
use client::command::executor::Executor;
use client::command::resume::{saved_commands, wait_until_ready};
/*use crate::client::command::access_checker::update_access_checker_command::UpdateAccessCheckerCommand;
use crate::client::command::bookmark_resolver::update_bookmark_resolver_command::UpdateBookmarkResolverCommand;*/
use crate::client::command::command_details::CommandDetails;
/*#[double]
use crate::service::access_checker::AccessChecker;
#[double]
use crate::service::bookmark_resolver::BookmarkResolver;*/
#[double]
use crate::service::pointer_name_resolver::PointerNameResolver;
use crate::service::pnr_service::PnrService;
use crate::model::pnr::{PnrRecord, PnrRecordType, PnrZone};
use crate::service::crypto_service::{CryptoService, Crypto, CryptoContent};
/*use crate::service::key_value_service::KeyValueService;*/
use crate::service::chunk_service::{Chunk, ChunkService};
use crate::service::command_service::CommandService;
#[double]
use crate::service::file_service::FileService;
use crate::service::pointer_service::{Pointer, PointerService};
use crate::service::archive_service::{ArchiveService, ArchiveForm, Upload, ArchiveResponse};
use crate::model::resolve::Resolve;
use crate::service::public_data_service::PublicDataService;
#[double]
use crate::service::resolver_service::ResolverService;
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
/*#[cfg(not(grpc_disabled))]
use crate::grpc::key_value_handler::{KeyValueHandler, KeyValueServiceServer};*/
#[cfg(not(grpc_disabled))]
use crate::grpc::crypto_handler::{CryptoHandler, CryptoServiceServer};

static ACTIX_SERVER_HANDLE: Lazy<Mutex<Option<ServerHandle>>> = Lazy::new(|| Mutex::new(None));
#[cfg(not(grpc_disabled))]
static TONIC_SERVER_SHUTDOWN_TX: Lazy<Mutex<Option<oneshot::Sender<()>>>> = Lazy::new(|| Mutex::new(None));

const API_BASE: &'static str = "/anttp-0/";
/// Largest multipart form accepted (whole archive uploads), matching the file limit of `ArchiveForm`.
const MULTIPART_TOTAL_LIMIT: usize = 1_000_000_000;

// Wiring instances conflicts with mockall - ignore testing for this function
#[cfg(not(test))]
pub async fn run_server(ant_tp_config: AntTpConfig) -> io::Result<()> {
    #[derive(OpenApi)]
    #[openapi(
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
            command_controller::flush_commands,
            command_controller::clear_commands,
            pnr_controller::get_pnr,
            pnr_controller::post_mutable_pnr,
            pnr_controller::post_immutable_pnr,
            pnr_controller::put_pnr,
            pnr_controller::put_pnr_record,
            pnr_controller::patch_pnr,
            /*key_value_controller::post_key_value,
            key_value_controller::post_key_value_binary,
            key_value_controller::get_key_value,
            key_value_controller::get_key_value_binary,*/
            resolver_controller::resolve,
            crypto_controller::post_verify,
            crypto_controller::post_sign,
            /*crypto_controller::post_encrypt,
            crypto_controller::post_decrypt*/
        ),
        components(
            schemas(ArchiveForm, Upload, ArchiveResponse, Chunk, Pointer, PnrZone, PnrRecord, PnrRecordType, Resolve, Crypto, CryptoContent)
        )
    )]
    struct ApiDoc;

    let listen_address = ant_tp_config.listen_address.clone();
    let https_listen_address = ant_tp_config.https_listen_address.clone();
    #[cfg(not(grpc_disabled))]
    let grpc_listen_address = ant_tp_config.grpc_listen_address.clone();
    let wallet_private_key = ant_tp_config.wallet_private_key.clone();

    // initialise safe network connection
    // todo: enable local with autonomi 2.0
    let evm_network = match ant_tp_config.evm_network.to_lowercase().as_str() {
        //"local" => Network::new(true).unwrap(),
        "arbitrumsepoliatest" => ArbitrumSepoliaTest,
        _ => ArbitrumOne
    };

    let queue_store = Arc::new(if ant_tp_config.uploads_disabled {
        QueueStore::closed("uploads are disabled")
    } else {
        QueueStore::open(&ant_tp_config.queue_directory, ant_tp_config.queue_size.saturating_mul(1024 * 1024))
    });
    if !ant_tp_config.uploads_disabled && let Some(reason) = queue_store.closed_reason() {
        log::error!("Cannot use the queue directory [{}], so network writes will be refused: {}. Set another one with --queue-directory",
            ant_tp_config.queue_directory, reason);
    } else if !ant_tp_config.uploads_disabled && let Err(e) = queue_store.check_writable() {
        log::error!("Cannot write to the queue directory [{}], so network writes will be refused until it can be: {}",
            ant_tp_config.queue_directory, e);
    }
    let client_harness_data = Data::new(Mutex::new(ClientHarness::new(evm_network.clone(), ant_tp_config.clone(), queue_store.clone())));

    let evm_wallet_data = if !wallet_private_key.is_empty() {
        Data::new(Wallet::new_from_private_key(evm_network, wallet_private_key.as_str())
            .expect("Failed to instantiate EvmWallet."))
    } else {
        Data::new(Wallet::new_with_random_wallet(evm_network))
    };
    
    let hybrid_cache_data: Data<HybridCache<String, Vec<u8>>> = Data::new(build_foyer_cache(&ant_tp_config).await);

    let command_status_data = Data::new(Mutex::new(IndexMap::<u128, CommandDetails>::with_capacity(ant_tp_config.command_buffer_size * 2)));
    let mut saved_commands = saved_commands(&client_harness_data, &queue_store);
    if !saved_commands.is_empty() && wallet_private_key.is_empty() {
        // they would fail for good without a wallet
        log::warn!("[{}] network writes from an earlier run did not finish. They are kept in [{}] until AntTP is started with a wallet",
            saved_commands.len(), ant_tp_config.queue_directory);
        saved_commands.clear();
    } else if !saved_commands.is_empty() {
        info!("Resuming [{}] network writes from an earlier run once connected", saved_commands.len());
    }
    let waiting_writes = WaitingWrites::new(ant_tp_config.get_chunk_batch_window(), ant_tp_config.chunk_batch_size.clamp(1, MAX_CHUNK_BATCH_SIZE));
    let command_executor = Executor::start(ant_tp_config.command_buffer_size, ant_tp_config.command_threads, command_status_data.clone(),
        waiting_writes.clone(), saved_commands, wait_until_ready(client_harness_data.clone(), queue_store.clone())).await;
    let command_executor_data = Data::new(command_executor.clone());

    let caching_client = CachingClient::new(client_harness_data, ant_tp_config.clone(), hybrid_cache_data.clone(), command_executor_data.clone(), queue_store);
    let caching_client_data = Data::new(caching_client.clone());

    let chunk_caching_client = ChunkCachingClient::new(caching_client.clone());
    let streaming_client = StreamingClient::new(chunk_caching_client.clone(), ant_tp_config.clone());
    let streaming_client_data = Data::new(streaming_client.clone());
    let archive_caching_client = ArchiveCachingClient::new(caching_client.clone(), streaming_client.clone());
    let pointer_caching_client = PointerCachingClient::new(caching_client.clone());
    let public_data_caching_client = PublicDataCachingClient::new(caching_client.clone(), streaming_client.clone());

    let pointer_name_resolver_data = Data::new(PointerNameResolver::new(pointer_caching_client.clone(), chunk_caching_client.clone(), ant_tp_config.get_resolver_private_key().expect("invalid resolver seed"), ant_tp_config.cached_mutable_ttl));

    /*let bookmark_resolver_data = hydrate_bookmark_resolver(
        &ant_tp_config, &command_executor, &caching_client, &streaming_client, pointer_name_resolver_data.clone()).await;
    let access_checker_data = hydrate_access_checker(
        &ant_tp_config, &command_executor, &caching_client, &streaming_client, &bookmark_resolver_data, &pointer_name_resolver_data).await;*/

    let resolver_service_data = Data::new(
        ResolverService::new(archive_caching_client.clone(), /*pointer_caching_client.clone(), access_checker_data.clone(), bookmark_resolver_data.clone(),*/ pointer_name_resolver_data.clone(), ant_tp_config.cached_mutable_ttl)
    );

    // schedule idle disconnects for client_harness
    Runner::new().add(Box::new(caching_client_data.get_ref().clone())).run().await;

    // define services
    let file_service = FileService::new(chunk_caching_client.clone(), ant_tp_config.download_threads);
    let command_service_data = Data::new(CommandService::new(command_status_data.clone(), waiting_writes));
    let chunk_service_data = Data::new(ChunkService::new(chunk_caching_client.clone(), resolver_service_data.get_ref().clone()));
    let pointer_service_data = Data::new(PointerService::new(pointer_caching_client.clone(), ant_tp_config.clone(), resolver_service_data.get_ref().clone()));
    let public_data_service_data = Data::new(PublicDataService::new(public_data_caching_client.clone(), resolver_service_data.get_ref().clone()));
    let archive_service_data = Data::new(ArchiveService::new(
        public_data_service_data.get_ref().clone(),
        archive_caching_client.clone(),
        file_service.clone(),
        resolver_service_data.get_ref().clone(),
        ant_tp_config.clone()
    ));
    let pnr_service_data = Data::new(PnrService::new(chunk_caching_client.clone(), pointer_service_data.clone()));
    //let key_value_service_data = Data::new(KeyValueService::new(public_data_service_data.clone(), pnr_service_data.clone()));
    let crypto_service_data = Data::new(CryptoService::new(ant_tp_config.clone()));

    // MCP
    let mcp_tool = McpTool::new(
        command_service_data.clone(),
        chunk_service_data.clone(),
        pnr_service_data.clone(),
        public_data_service_data.clone(),
        pointer_service_data.clone(),
        archive_service_data.clone(),
        resolver_service_data.clone(),
        /*key_value_service_data.clone(),*/
        crypto_service_data.clone()
    );
    let mcp_tool_service = StreamableHttpService::builder()
        .service_factory(Arc::new(move || { Ok(mcp_tool.clone()) }))
        .session_manager(Arc::new(LocalSessionManager::default())) // Local session management
        .stateful_mode(true) // Enable stateful session management
        .sse_keep_alive(Duration::from_secs(30)) // Keep-alive pings every 30 seconds
        .build();

    // GRPC
    #[cfg(not(grpc_disabled))]
    if !ant_tp_config.grpc_disabled && !ant_tp_config.uploads_disabled {
        let pointer_handler = PointerHandler::new(pointer_service_data.clone());
        let chunk_handler = ChunkHandler::new(chunk_service_data.clone());
        let command_handler = CommandHandler::new(command_service_data.clone());
        let pnr_handler = PnrHandler::new(pnr_service_data.clone());
        let public_data_handler = PublicDataHandler::new(public_data_service_data.clone());
        let archive_handler = ArchiveHandler::new(archive_service_data.clone());
        let resolver_handler = ResolverHandler::new(resolver_service_data.clone());
        //let key_value_handler = KeyValueHandler::new(key_value_service_data.clone(), evm_wallet_data.clone());
        let crypto_handler = CryptoHandler::new(crypto_service_data.clone());

        let (tx, rx) = oneshot::channel::<()>();
        {
            let mut guard = TONIC_SERVER_SHUTDOWN_TX.lock().await;
            *guard = Some(tx);
        }

        info!("Starting Tonic (gRPC) listener on port {}", grpc_listen_address);
        tokio::task::spawn(async move {
            let result = Server::builder()
                .add_service(PointerServiceServer::new(pointer_handler))
                .add_service(ChunkServiceServer::new(chunk_handler))
                .add_service(CommandServiceServer::new(command_handler))
                .add_service(PnrServiceServer::new(pnr_handler))
                .add_service(PublicServiceServer::new(public_data_handler))
                .add_service(ArchiveServiceServer::new(archive_handler))
                .add_service(ResolverServiceServer::new(resolver_handler))
                //.add_service(KeyValueServiceServer::new(key_value_handler))
                .add_service(CryptoServiceServer::new(crypto_handler))
                .serve_with_shutdown(grpc_listen_address, async {
                    rx.await.ok();
                })
                .await;

            if let Err(e) = result {
                log::error!("gRPC server error: {}", e);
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

    let actix_config = ant_tp_config.clone();
    let actix_server = HttpServer::new(move || {
        let logger = Logger::default();

        let mut app = App::new()
            .wrap(logger)
            .wrap(middleware::Compress::default()) // enable compression
            .service(
                SwaggerUi::new("/swagger-ui/{_:.*}")
                    .url("/api-docs/openapi.json", ApiDoc::openapi()),
            )
            .route(
                "",
                web::method(Method::CONNECT).to(connect_controller::forward)
            )
            .route(
                format!("{}chunk/{{address}}", API_BASE).as_str(),
                web::get().to(chunk_controller::get_chunk),
            )
            .route(
                format!("{}binary/chunk/{{address}}", API_BASE).as_str(),
                web::get().to(chunk_controller::get_chunk_binary),
            )
            .route(
                format!("{}pointer/{{address}}", API_BASE).as_str(),
                web::get().to(pointer_controller::get_pointer),
            )
            .route(
                format!("{}pnr/{{name}}", API_BASE).as_str(),
                web::get().to(pnr_controller::get_pnr)
            )
            .route(
                format!("{}binary/public_data/{{address}}", API_BASE).as_str(),
                web::get().to(public_data_controller::get_public_data)
            )
            .route(
                format!("{}command", API_BASE).as_str(),
                web::get().to(command_controller::get_commands)
            )
            /*.route(
                format!("{}key_value/{{bucket}}/{{object}}", API_BASE).as_str(),
                web::get().to(key_value_controller::get_key_value)
            )*/
            /*.route(
                format!("{}binary/key_value/{{bucket}}/{{object}}", API_BASE).as_str(),
                web::get().to(key_value_controller::get_key_value_binary)
            )*/
            .route(
                format!("{}archive/{{address}}", API_BASE).as_str(),
                web::get().to(archive_controller::get_archive_root),
            )
            .route(
                format!("{}archive/{{address}}/{{path:.*}}", API_BASE).as_str(),
                web::get().to(archive_controller::get_archive),
            )
            .route(
                format!("{}resolve/{{name}}", API_BASE).as_str(),
                web::get().to(resolver_controller::resolve)
            )
            .route(
                format!("{}crypto/verify/{{public_key}}", API_BASE).as_str(),
                web::post().to(crypto_controller::post_verify)
            )
            .route(
                format!("{}crypto/sign", API_BASE).as_str(),
                web::post().to(crypto_controller::post_sign)
            )
            /*.route(
                format!("{}crypto/encrypt/{{public_key}}", API_BASE).as_str(),
                web::post().to(crypto_controller::post_encrypt)
            )
            .route(
                format!("{}crypto/decrypt", API_BASE).as_str(),
                web::post().to(crypto_controller::post_decrypt)
            )*/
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
            .app_data(streaming_client_data.clone())
            .app_data(evm_wallet_data.clone())
            .app_data(hybrid_cache_data.clone())
            .app_data(command_status_data.clone())
            //.app_data(access_checker_data.clone())
            //.app_data(bookmark_resolver_data.clone())
            .app_data(pointer_name_resolver_data.clone())
            .app_data(command_service_data.clone())
            .app_data(chunk_service_data.clone())
            .app_data(pointer_service_data.clone())
            .app_data(crypto_service_data.clone())
            .app_data(archive_service_data.clone())
            .app_data(public_data_service_data.clone())
            .app_data(resolver_service_data.clone())
            .app_data(pnr_service_data.clone())
            //.app_data(key_value_service_data.clone())
            .app_data(web::PayloadConfig::new(1024 * 1024 * 10))
            // the form-wide limit defaults to 50 MiB, which would override the 1 GB file limit of ArchiveForm
            .app_data(MultipartFormConfig::default().total_limit(MULTIPART_TOTAL_LIMIT));

        if !actix_config.uploads_disabled {
            if !actix_config.mcp_tools_disabled {
                app = app
                    .service(
                        web::scope("/mcp-0")
                            .service(mcp_tool_service.clone().scope())
                    );
            }
            app = app
                .route(
                    format!("{}command/flush", API_BASE).as_str(),
                    web::post().to(command_controller::flush_commands)
                )
                .route(
                    format!("{}command/clear", API_BASE).as_str(),
                    web::post().to(command_controller::clear_commands)
                )
                /*.route(
                    format!("{}key_value/{{bucket}}/{{object}}", API_BASE).as_str(),
                    web::post().to(key_value_controller::post_key_value)
                )*/
                /*.route(
                    format!("{}binary/key_value/{{bucket}}/{{object}}", API_BASE).as_str(),
                    web::post().to(key_value_controller::post_key_value_binary)
                )*/
                .route(
                    format!("{}chunk", API_BASE).as_str(),
                    web::post().to(chunk_controller::post_chunk),
                )
                .route(
                    format!("{}binary/chunk", API_BASE).as_str(),
                    web::post().to(chunk_controller::post_chunk_binary),
                )
                .route(
                    format!("{}pointer", API_BASE).as_str(),
                    web::post().to(pointer_controller::post_pointer),
                )
                .route(
                    format!("{}pointer/{{address}}", API_BASE).as_str(),
                    web::put().to(pointer_controller::put_pointer),
                )
                .route(
                    format!("{}multipart/archive", API_BASE).as_str(),
                    web::post().to(archive_controller::post_archive_root),
                )
                .route(
                    format!("{}multipart/archive/{{path:.*}}", API_BASE).as_str(),
                    web::post().to(archive_controller::post_archive),
                )
                .route(
                    format!("{}multipart/archive/{{address}}", API_BASE).as_str(),
                    web::put().to(archive_controller::put_archive_root),
                )
                .route(
                    format!("{}multipart/archive/{{address}}/{{path:.*}}", API_BASE).as_str(),
                    web::put().to(archive_controller::put_archive),
                )
                .route(
                    format!("{}archive/{{address}}/{{path:.*}}", API_BASE).as_str(),
                    web::delete().to(archive_controller::delete_archive),
                )
                .route(
                    format!("{}archive/{{address}}", API_BASE).as_str(),
                    web::post().to(archive_controller::push_archive),
                )
                .route(
                    format!("{}public_data/{{address}}", API_BASE).as_str(),
                    web::post().to(public_data_controller::push_public_data),
                )
                .route(
                    format!("{}binary/public_data", API_BASE).as_str(),
                    web::post().to(public_data_controller::post_public_data)
                )
                .route(
                    format!("{}pnr/mutable", API_BASE).as_str(),
                    web::post().to(pnr_controller::post_mutable_pnr)
                )
                .route(
                    format!("{}pnr/immutable", API_BASE).as_str(),
                    web::post().to(pnr_controller::post_immutable_pnr)
                )
                .route(
                    format!("{}pnr/{{name}}", API_BASE).as_str(),
                    web::put().to(pnr_controller::put_pnr)
                )
                .route(
                    format!("{}pnr/{{name}}", API_BASE).as_str(),
                    web::patch().to(pnr_controller::patch_pnr)
                )
                .route(
                    format!("{}pnr/{{name}}/{{record}}", API_BASE).as_str(),
                    web::put().to(pnr_controller::put_pnr_record)
                )
        };

        if actix_config.static_file_directory != "" {
            app.service(Files::new(
                "/static",
                actix_config.static_file_directory.clone(),
            ))
        } else {
            app
        }
    })
        .bind(listen_address)?
        .bind_rustls_0_23(https_listen_address, rustls_config())?
        .run();

    let mut guard = ACTIX_SERVER_HANDLE.lock().await;
    *guard = Some(actix_server.handle());

    info!("Starting Actix (HTTP) listener");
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

pub async fn stop_server() -> Result<(), String> {
    let actix_handle_opt = {
        let mut guard = ACTIX_SERVER_HANDLE.lock().await;
        guard.take()
    };

    #[cfg(not(grpc_disabled))]
    {
        let mut guard = TONIC_SERVER_SHUTDOWN_TX.lock().await;
        if let Some(tx) = guard.take() {
            info!("Stopping gRPC server...");
            let _ = tx.send(());
        }
    }

    if let Some(handle) = actix_handle_opt {
        info!("Stopping Actix server gracefully...");
        handle.stop(true).await;
        info!("Actix server stopped");
        Ok(())
    } else {
        Err("Actix server handle not found or already stopped".to_string())
    }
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
}
