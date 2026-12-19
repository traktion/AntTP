use actix_http::header::{HeaderMap, X_CONTENT_TYPE_OPTIONS};
use actix_web::{web, HttpRequest, HttpResponse, HttpResponseBuilder};
use actix_web::dev::ConnectionInfo;
use actix_web::web::Data;
use log::debug;
use mime::{Mime, APPLICATION_JSON, TEXT_HTML, TEXT_PLAIN_UTF_8};
use mockall_double::double;
#[double]
use crate::client::ArchiveCachingClient;
use crate::config::anttp_config::AntTpConfig;
use crate::reserved_host;
#[double]
use crate::client::ChunkCachingClient;
#[double]
use crate::client::PublicDataCachingClient;
#[double]
use crate::client::CachingClient;
#[double]
use crate::client::StreamingClient;
use crate::error::GetError;
use crate::error::chunk_error::ChunkError;
use crate::service::archive_helper::{ArchiveAction, ArchiveHelper, ArchiveInfo};
use crate::service::archive_service::ArchiveService;
#[double]
use crate::service::file_service::FileService;
use crate::service::file_service::{DataStream, RangeProps};
use crate::service::header_builder::HeaderBuilder;
#[double]
use crate::service::resolver_service::ResolverService;
use crate::service::resolver_service::ResolvedAddress;
use crate::service::crypto_service::CryptoService;
#[double]
use crate::service::public_data_service::PublicDataService;

pub async fn get_public_data(
    request: HttpRequest,
    path: web::Path<String>,
    resolver_service: Data<ResolverService>,
    caching_client_data: Data<CachingClient>,
    streaming_client_data: Data<StreamingClient>,
    conn: ConnectionInfo,
    ant_tp_config_data: Data<AntTpConfig>,
    crypto_service_data: Data<CryptoService>,
) -> Result<HttpResponse, ChunkError> {
    fetch_public_data(request, path, resolver_service, caching_client_data, streaming_client_data,
                      conn, ant_tp_config_data, crypto_service_data, true).await
}

pub async fn head_public_data(
    request: HttpRequest,
    path: web::Path<String>,
    resolver_service: Data<ResolverService>,
    caching_client_data: Data<CachingClient>,
    streaming_client_data: Data<StreamingClient>,
    conn: ConnectionInfo,
    ant_tp_config_data: Data<AntTpConfig>,
    crypto_service_data: Data<CryptoService>,
) -> Result<HttpResponse, ChunkError> {
    fetch_public_data(request, path, resolver_service, caching_client_data, streaming_client_data,
                      conn, ant_tp_config_data, crypto_service_data, false).await
}

async fn fetch_public_data(
    request: HttpRequest,
    path: web::Path<String>,
    resolver_service_data: Data<ResolverService>,
    caching_client_data: Data<CachingClient>,
    streaming_client_data: Data<StreamingClient>,
    conn: ConnectionInfo,
    ant_tp_config_data: Data<AntTpConfig>,
    crypto_service_data: Data<CryptoService>,
    has_body: bool,
) -> Result<HttpResponse, ChunkError> {
    let ant_tp_config = ant_tp_config_data.get_ref().clone();
    let caching_client = caching_client_data.get_ref().clone();
    let streaming_client = streaming_client_data.get_ref().clone();
    let crypto_service = crypto_service_data.get_ref().clone();
    let resolver_service = resolver_service_data.get_ref().clone();

    // reserved hosts are routed to AntTP's services first, but must never be looked up as names
    if reserved_host::of_request(request.head()).is_some() {
        return Ok(reserved_host::not_found().await);
    }
    // a request addressed to AntTP itself (e.g. 127.0.0.1:18888) has no name in its host to
    // resolve, so skip the (network) name lookup and resolve the path only
    let host = if ant_tp_config.is_own_host(conn.host()) { "" } else { conn.host() };
    match resolver_service_data.resolve(host, &path.into_inner(), &request.headers()).await {
        Some(resolved_address) => {
            let header_builder = HeaderBuilder::new(resolved_address.ttl);
            if !resolved_address.is_allowed {
                Err(GetError::AccessNotAllowed(format!("Access forbidden: {}", hex::encode(resolved_address.xor_name))).into())
            } else if !resolved_address.is_modified {
                Ok(build_not_modified_response(&resolved_address, &header_builder))
            } else if let Some(text) = &resolved_address.text {
                debug!("Serving the text of a PNR record");
                Ok(build_text_response(text, &resolved_address, &header_builder))
            } else if resolved_address.archive.is_some() {
                debug!("Retrieving file from archive [{}]", hex::encode(resolved_address.xor_name));
                let chunk_caching_client = ChunkCachingClient::new(caching_client.clone());
                let public_data_caching_client = PublicDataCachingClient::new(caching_client.clone(), streaming_client.clone());
                let file_service = FileService::new(chunk_caching_client, ant_tp_config.download_threads);
                
                let public_data_service = PublicDataService::new(public_data_caching_client, resolver_service.clone());
                let archive_caching_client = ArchiveCachingClient::new(caching_client, streaming_client);
                let archive_service = ArchiveService::new(public_data_service, archive_caching_client, file_service.clone(), resolver_service.clone(), ant_tp_config);

                let archive_info = archive_service.get_archive_info(&resolved_address, &request).await;

                match archive_info.action {
                    ArchiveAction::Data => {
                        let signature_verified = verify_signature(&request, &resolved_address, &crypto_service);
                        get_data_archive(&request, &resolved_address, &header_builder, file_service, archive_info, signature_verified).await
                    },
                    ArchiveAction::Redirect => Ok(build_moved_permanently_response(&request.path(), &header_builder)),
                    ArchiveAction::Listing  => Ok(build_list_files_response(&request, &resolved_address, &header_builder, has_body)),
                    ArchiveAction::NotFound => Err(GetError::RecordNotFound(format!("File not found: {}", request.full_url())).into()),
                }
            } else {
                debug!("Retrieving file from XOR [{}]", hex::encode(resolved_address.xor_name));
                let chunk_caching_client = ChunkCachingClient::new(caching_client.clone());
                let file_service = FileService::new(chunk_caching_client, ant_tp_config.download_threads);
                let signature_verified = verify_signature(&request, &resolved_address, &crypto_service);
                get_data_xor(&request, &resolved_address, &header_builder, file_service, signature_verified).await
            }
        },
        None => Err(GetError::RecordNotFound(format!("File not found: {}", request.full_url())).into())
    }
}

fn verify_signature(request: &HttpRequest, resolved_address: &ResolvedAddress, crypto_service: &CryptoService) -> Option<bool> {
    let signature_hex = if let Some(data_signature_header) = request.headers().get("x-data-signature") {
        data_signature_header.to_str().ok().map(|s| s.to_string())
    } else if let Some(archive) = &resolved_address.archive {
        archive.map().get(&resolved_address.file_path).and_then(|data_address_offset| data_address_offset.signature.clone())
    } else {
        None
    };

    if let (Some(signer_public_key_header), Some(signature_hex)) = (request.headers().get("x-signer-public-key"), signature_hex) {
        if let Ok(signer_public_key_hex) = signer_public_key_header.to_str() {
            return Some(crypto_service.verify(
                signer_public_key_hex,
                &signature_hex,
                hex::encode(resolved_address.xor_name).as_str()
            ));
        }
    }
    None
}


fn build_not_modified_response(resolved_address: &ResolvedAddress, header_builder: &HeaderBuilder) -> HttpResponse {
    HttpResponse::NotModified()
        .insert_header(header_builder.build_cache_control_header(resolved_address.is_resolved_from_mutable))
        .insert_header(header_builder.build_expires_header(resolved_address.is_resolved_from_mutable))
        .insert_header(header_builder.build_etag_header(&resolved_address.xor_name))
        .insert_header(header_builder.build_server_header())
        .finish()
}

/// Always plain text, which a browser must not run as HTML. The body is left out for a HEAD request.
fn build_text_response(text: &str, resolved_address: &ResolvedAddress, header_builder: &HeaderBuilder) -> HttpResponse {
    HttpResponse::Ok()
        .insert_header(header_builder.build_cache_control_header(resolved_address.is_resolved_from_mutable))
        .insert_header(header_builder.build_expires_header(resolved_address.is_resolved_from_mutable))
        .insert_header(header_builder.build_etag_header(&resolved_address.xor_name))
        .insert_header(header_builder.build_server_header())
        .insert_header(header_builder.build_content_type_header_from_mime(&TEXT_PLAIN_UTF_8))
        .insert_header((X_CONTENT_TYPE_OPTIONS, "nosniff"))
        .body(text.to_string())
}

fn build_moved_permanently_response(request_path: &str, header_builder: &HeaderBuilder) -> HttpResponse {
    HttpResponse::MovedPermanently()
        .insert_header(header_builder.build_location_header(format!("{}/", request_path)))
        .insert_header(header_builder.build_server_header())
        .finish()
}

fn build_list_files_response(request: &HttpRequest, resolved_address: &ResolvedAddress, header_builder: &HeaderBuilder, has_body: bool) -> HttpResponse {
    let archive_helper = ArchiveHelper::new(resolved_address.archive.clone().unwrap());
    let mime = get_accept_header_value(request.headers());
    let body = if has_body {
        archive_helper.list_files(resolved_address.file_path.clone(), request.headers())
    } else {
        "".to_string()
    };

    if mime == APPLICATION_JSON {
        HttpResponse::Ok()
            .insert_header(header_builder.build_etag_header(&resolved_address.xor_name))
            .insert_header(header_builder.build_server_header())
            .insert_header(header_builder.build_content_type_header_from_mime(&mime))
            .body(body)
    } else {
        HttpResponse::Ok()
            // can only use etag for one content-type currently. JSON can have priority as could cause app issues.
            .insert_header(header_builder.build_server_header())
            .insert_header(header_builder.build_content_type_header_from_mime(&mime))
            .body(body)
    }
}

fn update_partial_content_response(builder: &mut HttpResponseBuilder, resolved_address: &ResolvedAddress, header_builder: &HeaderBuilder, range_props: &RangeProps, modified_time: Option<u64>, signature_verified: Option<bool>) {
    builder
        .insert_header(header_builder.build_content_range_header(range_props.range_from().unwrap(), range_props.range_to().unwrap(), range_props.content_length()))
        .insert_header(header_builder.build_accept_ranges_header())
        .insert_header(header_builder.build_cache_control_header(resolved_address.is_resolved_from_mutable))
        .insert_header(header_builder.build_expires_header(resolved_address.is_resolved_from_mutable))
        .insert_header(header_builder.build_etag_header(&resolved_address.xor_name))
        .insert_header(header_builder.build_server_header())
        .insert_header(header_builder.build_content_type_header(range_props.extension()));
    if let Some(modified_time) = modified_time {
        builder.insert_header(header_builder.build_last_modified_header(modified_time));
    }
    if let Some(verified) = signature_verified {
        builder.insert_header(("x-data-signature-verified", verified.to_string()));
    }
    if let Some(archive) = &resolved_address.archive {
        if let Some(data_address_offset) = archive.map().get(&resolved_address.file_path) {
            if let Some(signature) = &data_address_offset.signature {
                builder.insert_header(("x-data-signature", signature.clone()));
            }
        }
    }
}

fn update_full_content_response(builder: &mut HttpResponseBuilder, resolved_address: &ResolvedAddress, header_builder: &HeaderBuilder, range_props: &RangeProps, modified_time: Option<u64>, signature_verified: Option<bool>) {
    builder
        .insert_header(header_builder.build_content_length_header(range_props.content_length()))
        .insert_header(header_builder.build_cache_control_header(resolved_address.is_resolved_from_mutable))
        .insert_header(header_builder.build_expires_header(resolved_address.is_resolved_from_mutable))
        .insert_header(header_builder.build_etag_header(&resolved_address.xor_name))
        .insert_header(header_builder.build_server_header())
        .insert_header(header_builder.build_content_type_header(range_props.extension()));
    if let Some(modified_time) = modified_time {
        builder.insert_header(header_builder.build_last_modified_header(modified_time));
    }
    if let Some(verified) = signature_verified {
        builder.insert_header(("x-data-signature-verified", verified.to_string()));
    }
    if let Some(archive) = &resolved_address.archive {
        if let Some(data_address_offset) = archive.map().get(&resolved_address.file_path) {
            if let Some(signature) = &data_address_offset.signature {
                builder.insert_header(("x-data-signature", signature.clone()));
            }
        }
    }
}

async fn get_data_archive(request: &HttpRequest, resolved_address: &ResolvedAddress, header_builder: &HeaderBuilder, file_service: FileService, archive_info: ArchiveInfo, signature_verified: Option<bool>) -> Result<HttpResponse, ChunkError> {
    let (chunk_receiver, range_props) = file_service.download_data_request(request, archive_info.path_string, archive_info.resolved_xor_addr, archive_info.offset, archive_info.size).await?;
    Ok(build_data_response(chunk_receiver, &range_props, resolved_address, header_builder, Some(archive_info.modified_time), signature_verified))
}

/// Builds a 206 response for a range request, or a 200 response otherwise, with Content-Length set to
/// the length of the body (the range length for a 206). A HEAD request gets the same headers as GET.
fn build_data_response(chunk_receiver: DataStream, range_props: &RangeProps, resolved_address: &ResolvedAddress, header_builder: &HeaderBuilder, modified_time: Option<u64>, signature_verified: Option<bool>) -> HttpResponse {
    let mut builder = if range_props.is_range() {
        let mut builder = HttpResponse::PartialContent();
        update_partial_content_response(&mut builder, resolved_address, header_builder, range_props, modified_time, signature_verified);
        builder
    } else {
        let mut builder = HttpResponse::Ok();
        update_full_content_response(&mut builder, resolved_address, header_builder, range_props, modified_time, signature_verified);
        builder
    };
    // Content-Length is known for both GET and HEAD; the stream is capped at the same length.
    builder.no_chunking(range_props.response_length()).streaming(chunk_receiver)
}

fn get_accept_header_value(header_map: &HeaderMap) -> Mime {
    if header_map.contains_key("Accept")
        && header_map.get("Accept").unwrap().to_str().unwrap_or("").to_string().contains( "json") {
        APPLICATION_JSON
    } else {
        TEXT_HTML
    }
}

async fn get_data_xor(request: &HttpRequest, resolved_address: &ResolvedAddress, header_builder: &HeaderBuilder, file_service: FileService, signature_verified: Option<bool>) -> Result<HttpResponse, ChunkError> {
    let (chunk_receiver, range_props) = file_service.get_data(&request, &resolved_address).await?;
    Ok(build_data_response(chunk_receiver, &range_props, resolved_address, header_builder, None, signature_verified))
}

/*#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::test::{TestRequest};
    use crate::client::client_harness::ClientHarness;
    use ant_evm::EvmNetwork;
    use foyer::HybridCacheBuilder;
    use tokio::sync::mpsc;
    use crate::client::command::Command;
    use crate::service::pointer_name_resolver::PointerNameResolver;
    use crate::client::MockPointerCachingClient;
    use crate::client::MockChunkCachingClient;
    use crate::client::MockStreamingClient;
    use crate::client::MockCachingClient;
    use autonomi::SecretKey;
    use clap::Parser;

    use crate::error::pointer_error::PointerError;
    use crate::error::GetError;
    use crate::service::resolver_service::MockResolverService;

    async fn create_test_data() -> (Data<ResolverService>, Data<CachingClient>, Data<MockStreamingClient>, Data<AntTpConfig>) {
        let config = AntTpConfig::parse_from(vec!["anttp"]);
        let evm_network = EvmNetwork::ArbitrumOne;
        let client_harness = Data::new(tokio::sync::Mutex::new(ClientHarness::new(evm_network, config.clone())));
        let hybrid_cache = Data::new(HybridCacheBuilder::new().memory(10).storage().build().await.unwrap());
        let (tx, _rx) = mpsc::channel::<Box<dyn Command>>(100);
        let command_executor = Data::new(tx);
        let mut mock_caching_client = MockCachingClient::default();
        mock_caching_client.expect_clone().returning(MockCachingClient::default);

        let hc = hybrid_cache.clone();
        let ctx = MockCachingClient::new_context();
        ctx.expect()
            .returning(move |_client_harness, _config, _hybrid_cache, _command_executor| {
                let mut mock = MockCachingClient::default();
                mock.expect_get_hybrid_cache().return_const(hc.clone());
                let hc_for_clone = hc.clone();
                mock.expect_clone().returning(move || {
                    let mut m = MockCachingClient::default();
                    m.expect_get_hybrid_cache().return_const(hc_for_clone.clone());
                    m.expect_clone().returning(MockCachingClient::default);
                    m
                });
                mock
            });

        let caching_client = Data::new(CachingClient::new(client_harness, config.clone(), hybrid_cache, command_executor));

        let mut mock_pointer_caching_client = MockPointerCachingClient::default();
        mock_pointer_caching_client
            .expect_clone()
            .returning(|| {
                let mut m = MockPointerCachingClient::default();
                m.expect_pointer_get()
                    .returning(|_| Err(PointerError::GetError(GetError::RecordNotFound("Not found".to_string()))));
                m
            });
        mock_pointer_caching_client
            .expect_pointer_get()
            .returning(|_| Err(PointerError::GetError(GetError::RecordNotFound("Not found".to_string()))));

        let mock_chunk_caching_client = MockChunkCachingClient::default();

        let _pointer_name_resolver = Data::new(PointerNameResolver::new(
            mock_pointer_caching_client.clone(),
            mock_chunk_caching_client,
            SecretKey::default(),
            1,
        ));

        let mut mock_streaming_client = MockStreamingClient::default();
        mock_streaming_client.expect_clone().returning(MockStreamingClient::default);

        let mut mock_resolver = MockResolverService::default();
        mock_resolver.expect_resolve().returning(|_, _, _| None);

        (Data::new(mock_resolver), caching_client, Data::new(mock_streaming_client), Data::new(config))
    }

    #[actix_web::test]
    async fn test_get_public_data_not_found() {
        let (resolver_service, caching_client, streaming_client, config) = create_test_data().await;
        let req = TestRequest::get().uri("/nonexistent").to_http_request();
        let path = web::Path::from("nonexistent".to_string());
        let conn = req.connection_info().clone();
        let crypto_service = Data::new(CryptoService::new(config.get_ref().clone()));
        
        let result = get_public_data(req, path, resolver_service, caching_client, streaming_client, conn, config, crypto_service).await;
        assert!(result.is_err());
    }

    #[actix_web::test]
    async fn test_head_public_data_not_found() {
        let (resolver_service, caching_client, streaming_client, config) = create_test_data().await;
        let req = TestRequest::default().method(actix_web::http::Method::HEAD).uri("/nonexistent").to_http_request();
        let path = web::Path::from("nonexistent".to_string());
        let conn = req.connection_info().clone();
        let crypto_service = Data::new(CryptoService::new(config.get_ref().clone()));
        
        let result = head_public_data(req, path, resolver_service, caching_client, streaming_client, conn, config, crypto_service).await;
        assert!(result.is_err());
    }

    #[test]
    fn test_signature_verification_logic() {
        use blsttc::SecretKey;
        use xor_name::XorName;
        use crate::service::crypto_service::CryptoService;
        use clap::Parser;

        let xor_name = XorName([1; 32]);
        let data_hex = format!("{:x}", xor_name);
        let data_bytes = hex::decode(&data_hex).unwrap();
        let secret_key = SecretKey::random();
        let public_key = secret_key.public_key();
        let signature = secret_key.sign(&data_bytes);

        let public_key_hex = hex::encode(public_key.to_bytes());
        let signature_hex = hex::encode(signature.to_bytes());

        let ant_tp_config = AntTpConfig::parse_from(&["anttp"]);
        let crypto_service = CryptoService::new(ant_tp_config);
        let verified = crypto_service.verify(
            &public_key_hex,
            &signature_hex,
            &data_hex
        );
        assert!(verified);

        let other_secret_key = SecretKey::random();
        let other_signature = other_secret_key.sign(&data_bytes);
        let other_signature_hex = hex::encode(other_signature.to_bytes());
        let verified_wrong = crypto_service.verify(
            &public_key_hex,
            &other_signature_hex,
            &data_hex
        );
        assert!(!verified_wrong);
    }

    #[test]
    fn test_verify_signature_non_archive() {
        use actix_web::test::TestRequest;
        use blsttc::SecretKey;
        use xor_name::XorName;
        use crate::service::resolver_service::ResolvedAddress;
        use clap::Parser;

        let xor_name = XorName([1; 32]);
        let data_hex = format!("{:x}", xor_name);
        let data_bytes = hex::decode(&data_hex).unwrap();
        let secret_key = SecretKey::random();
        let public_key = secret_key.public_key();
        let signature = secret_key.sign(&data_bytes);

        let public_key_hex = hex::encode(public_key.to_bytes());
        let signature_hex = hex::encode(signature.to_bytes());

        let resolved_address = ResolvedAddress {
            is_found: true,
            xor_name,
            file_path: "".to_string(),
            ttl: 0,
            is_allowed: true,
            is_modified: true,
            is_resolved_from_mutable: false,
            archive: None,
        };

        let req = TestRequest::get()
            .insert_header(("x-signer-public-key", public_key_hex))
            .insert_header(("x-data-signature", signature_hex))
            .to_http_request();

        let ant_tp_config = AntTpConfig::parse_from(&["anttp"]);
        let crypto_service = CryptoService::new(ant_tp_config);
        let verified = verify_signature(&req, &resolved_address, &crypto_service);
        assert_eq!(verified, Some(true));

        let req_no_headers = TestRequest::get().to_http_request();
        let verified_none = verify_signature(&req_no_headers, &resolved_address, &crypto_service);
        assert_eq!(verified_none, None);
    }
}
*/