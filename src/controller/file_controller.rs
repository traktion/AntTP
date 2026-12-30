use std::path::Path;
use std::time::Duration;
use actix_http::header::{HeaderMap, IF_NONE_MATCH, RANGE, X_CONTENT_TYPE_OPTIONS};
use actix_web::{web, HttpRequest, HttpResponse, HttpResponseBuilder};
use actix_web::dev::ConnectionInfo;
use actix_web::web::Data;
use ant_core::data::XorName;
use bytes::Bytes;
use futures_util::Stream;
use hex::FromHex;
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
use crate::service::file_service::RangeProps;
use crate::service::header_builder::HeaderBuilder;
#[double]
use crate::service::resolver_service::ResolverService;
use crate::service::resolver_service::ResolvedAddress;
use crate::controller::get_store_type;
use crate::service::crypto_service::{Crypto, Verified};
use crate::service::identity_service::{is_address, IdentityService, SignerCheck};
use crate::service::identity_filter_service::{DataSigner, IdentityFilter, IdentityFilterService, Refusal};
use crate::service::content_hash_service::{ArchiveFile, ContentHashService, HashWaiter, HashingBody};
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
    identity_service_data: Data<IdentityService>,
    content_hash_service_data: Data<ContentHashService>,
    identity_filter_service_data: Data<IdentityFilterService>,
) -> Result<HttpResponse, ChunkError> {
    fetch_public_data(request, path, resolver_service, caching_client_data, streaming_client_data,
                      conn, ant_tp_config_data, identity_service_data, content_hash_service_data, identity_filter_service_data, true).await
}

pub async fn head_public_data(
    request: HttpRequest,
    path: web::Path<String>,
    resolver_service: Data<ResolverService>,
    caching_client_data: Data<CachingClient>,
    streaming_client_data: Data<StreamingClient>,
    conn: ConnectionInfo,
    ant_tp_config_data: Data<AntTpConfig>,
    identity_service_data: Data<IdentityService>,
    content_hash_service_data: Data<ContentHashService>,
    identity_filter_service_data: Data<IdentityFilterService>,
) -> Result<HttpResponse, ChunkError> {
    fetch_public_data(request, path, resolver_service, caching_client_data, streaming_client_data,
                      conn, ant_tp_config_data, identity_service_data, content_hash_service_data, identity_filter_service_data, false).await
}

async fn fetch_public_data(
    request: HttpRequest,
    path: web::Path<String>,
    resolver_service_data: Data<ResolverService>,
    caching_client_data: Data<CachingClient>,
    streaming_client_data: Data<StreamingClient>,
    conn: ConnectionInfo,
    ant_tp_config_data: Data<AntTpConfig>,
    identity_service_data: Data<IdentityService>,
    content_hash_service_data: Data<ContentHashService>,
    identity_filter_service_data: Data<IdentityFilterService>,
    has_body: bool,
) -> Result<HttpResponse, ChunkError> {
    // resolving a name takes time too, so the time limit for verifying and hashing starts now
    let hash_deadline = tokio::time::Instant::now() + Duration::from_secs(ant_tp_config_data.signature_hash_timeout);
    let ant_tp_config = ant_tp_config_data.get_ref().clone();
    let caching_client = caching_client_data.get_ref().clone();
    let streaming_client = streaming_client_data.get_ref().clone();
    let identity_service = identity_service_data.get_ref().clone();
    let resolver_service = resolver_service_data.get_ref().clone();

    // reserved hosts are routed to AntTP's services first, but must never be looked up as names
    if reserved_host::of_request(request.head()).is_some() {
        return Ok(reserved_host::not_found().await);
    }
    let identity_filter = IdentityFilter::of_request(&request)?;
    let identity_filter_service = identity_filter_service_data.get_ref();
    // the signer of what the client has must be found before saying that it wasn't modified, which the
    // resolver would do without looking
    let is_filtering = identity_filter_service.is_filtering(identity_filter);
    let mut headers = request.headers().clone();
    if is_filtering {
        headers.remove(IF_NONE_MATCH);
    }
    match resolver_service_data.resolve(conn.host(), &path.into_inner(), &headers).await? {
        Some(resolved_address) => {
            for zone_signer in &resolved_address.zone_signers {
                identity_filter_service.check_zone(identity_filter, zone_signer, get_store_type(&request), hash_deadline).await?;
            }
            let is_unmodified = is_filtering && has_etag(&request, &resolved_address.xor_name);
            let header_builder = HeaderBuilder::new(resolved_address.ttl).with_signed(!resolved_address.zone_signers.is_empty());
            if !resolved_address.is_allowed {
                Err(GetError::AccessNotAllowed(format!("Access forbidden: {}", hex::encode(resolved_address.xor_name))).into())
            } else if !resolved_address.is_modified {
                Ok(build_not_modified_response(&resolved_address, None))
            } else if let Some(identity) = &resolved_address.identity {
                debug!("Serving the head of the identity of a PNR ID record");
                Ok(build_identity_response(&request, identity, &resolved_address, &identity_service, ant_tp_config.cached_mutable_ttl).await)
            } else if let Some(text) = &resolved_address.text {
                debug!("Serving the text of a PNR record");
                if is_unmodified {
                    return Ok(build_not_modified_response(&resolved_address, Some(&header_builder)));
                }
                Ok(build_text_response(text, &resolved_address, &header_builder))
            } else if resolved_address.archive.is_some() {
                debug!("Retrieving file from archive [{}]", hex::encode(resolved_address.xor_name));
                let chunk_caching_client = ChunkCachingClient::new(caching_client.clone());
                let public_data_caching_client = PublicDataCachingClient::new(caching_client.clone(), streaming_client.clone());
                let file_service = FileService::new(chunk_caching_client, ant_tp_config.download_threads);
                
                let public_data_service = PublicDataService::new(public_data_caching_client, resolver_service.clone());
                let archive_caching_client = ArchiveCachingClient::new(caching_client, streaming_client);
                let archive_service = ArchiveService::new(public_data_service, archive_caching_client, file_service.clone(), resolver_service.clone(), identity_service_data.clone(), identity_filter_service_data.clone(), ant_tp_config);
                let content_hash_service = content_hash_service_data.get_ref();

                let archive_info = archive_service.get_archive_info(&resolved_address, &request).await;

                match archive_info.action {
                    ArchiveAction::Data => {
                        let signer = data_signer(&request, archive_info.content_address.as_ref(), archive_info.signature.as_deref(), archive_info.signer_document.as_deref());
                        let header_builder = header_builder.with_signed(!resolved_address.zone_signers.is_empty() || signer.is_some());
                        if let Some(signer) = &signer {
                            identity_filter_service.check_data(identity_filter, signer, get_store_type(&request), hash_deadline).await?;
                        }
                        let mut signature = DataSignature::verify(&request, archive_info.content_address.as_ref(), archive_info.signature.clone(), archive_info.signer_document.as_deref(), &identity_service).await;
                        let file = ArchiveFile {
                            archive_address: resolved_address.xor_name,
                            path: archive_info.path_string.clone(),
                            data_address: archive_info.resolved_xor_addr,
                            offset: archive_info.offset,
                            size: archive_info.size,
                        };
                        // kept until the content is checked below, which uses the same hash
                        let _known_content = match &archive_info.content_address {
                            Some(signed_address) if identity_filter == IdentityFilter::Known && signer.is_some() =>
                                Some(check_known_content(signed_address, &file, content_hash_service, hash_deadline).await?),
                            _ => None,
                        };
                        if is_unmodified {
                            return Ok(build_not_modified_response(&resolved_address, Some(&header_builder)));
                        }
                        let hashing = signature.check_content(&request, archive_info.content_address.as_ref(), &file, content_hash_service, hash_deadline).await?;
                        // a HEAD has no body to wait for, so hashing carries on until it is done, for a later request
                        let hashing = match (hashing, has_body) {
                            (Some(hashing), false) => { hashing.finish_in_background(); None },
                            (hashing, _) => hashing,
                        };
                        get_data_archive(&request, &resolved_address, &header_builder, file_service, archive_info, signature, hashing).await
                    },
                    ArchiveAction::Redirect => Ok(build_moved_permanently_response(&request.path(), &header_builder)),
                    ArchiveAction::Listing if is_unmodified => Ok(build_not_modified_response(&resolved_address, Some(&header_builder))),
                    ArchiveAction::Listing  => Ok(build_list_files_response(&request, &resolved_address, &header_builder, has_body)),
                    ArchiveAction::NotFound => Err(GetError::RecordNotFound(format!("File not found: {}", request.full_url())).into()),
                }
            } else {
                debug!("Retrieving file from XOR [{}]", hex::encode(resolved_address.xor_name));
                let chunk_caching_client = ChunkCachingClient::new(caching_client.clone());
                let file_service = FileService::new(chunk_caching_client, ant_tp_config.download_threads);
                let signer = data_signer(&request, Some(&resolved_address.xor_name), None, None);
                let header_builder = header_builder.with_signed(!resolved_address.zone_signers.is_empty() || signer.is_some());
                if let Some(signer) = &signer {
                    identity_filter_service.check_data(identity_filter, signer, get_store_type(&request), hash_deadline).await?;
                }
                if is_unmodified {
                    return Ok(build_not_modified_response(&resolved_address, Some(&header_builder)));
                }
                let signature = DataSignature::verify(&request, Some(&resolved_address.xor_name), None, None, &identity_service).await;
                get_data_xor(&request, &resolved_address, &header_builder, file_service, signature).await
            }
        },
        None => Err(GetError::RecordNotFound(format!("File not found: {}", request.full_url())).into())
    }
}

/// Who signed the data, as the index of its archive says. If that has no signature, it is as the
/// request says, if it has one. `None` if the data isn't signed.
fn data_signer(request: &HttpRequest, signed_address: Option<&XorName>, indexed: Option<&str>, document: Option<&str>) -> Option<DataSigner> {
    let signed_address = signed_address.map(hex::encode);
    if let Some(signature) = indexed {
        return Some(DataSigner { document: document.map(str::to_string), signature: signature.to_string(), signed_address });
    }
    let header = |name: &str| request.headers().get(name).and_then(|header| header.to_str().ok());
    match (header("x-data-signature"), header("x-signer-public-key").and_then(SignerCheck::parse)) {
        (Some(signature), Some(SignerCheck::Expected(signer))) =>
            Some(DataSigner { document: is_address(signer).then(|| signer.to_string()), signature: signature.to_string(), signed_address }),
        _ => None,
    }
}

/// Checks that a file has the content that was signed, before any of it is sent, for the `known`
/// filter. A range request waits too. If the time limit is reached the file is refused, but hashing
/// carries on until it is done, for a later request.
async fn check_known_content(signed_address: &XorName, file: &ArchiveFile, content_hash_service: &ContentHashService, deadline: tokio::time::Instant) -> Result<Option<HashWaiter>, ChunkError> {
    let (hash, hashing) = match content_hash_service.known_hash(file).await {
        Some(hash) => (hash, None),
        None => {
            let hashing = content_hash_service.hash(file);
            match tokio::time::timeout_at(deadline, hashing.hash()).await {
                Ok(hash) => (hash?, Some(hashing)),
                Err(_) => {
                    hashing.finish_in_background();
                    return Err(GetError::IdentityRefused(Refusal::Unresolved).into());
                }
            }
        }
    };
    if &hash == signed_address { Ok(hashing) } else { Err(GetError::IdentityRefused(Refusal::Unverified).into()) }
}

/// Whether the client already has what is at the address.
fn has_etag(request: &HttpRequest, address: &XorName) -> bool {
    request.headers().get(IF_NONE_MATCH).and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.trim_matches('"') == hex::encode(address))
}

/// Signature of the data served, for the response headers.
struct DataSignature {
    /// Signature from the index of the archive
    indexed: Option<String>,
    /// `None` if there was nothing to verify. With an identity, it has its key status too
    verified: Option<Crypto>,
    /// Whether the content is that of the signed address
    content: ContentCheck,
}

/// Whether the content served is that of the signed address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContentCheck {
    /// The signed address is the address of the content (public data), or it was not checked as
    /// the signature is not valid
    NotNeeded,
    Matched,
    Mismatched,
    /// The time limit was reached before the content was hashed
    Pending,
    /// The content of a range request was not hashed
    Unchecked,
}

impl ContentCheck {
    fn of(hash: [u8; 32], signed_address: &XorName) -> Self {
        if &hash == signed_address { ContentCheck::Matched } else { ContentCheck::Mismatched }
    }
}

impl DataSignature {
    /// Verifies the signature in the request, or else the one in the index of the archive, if there
    /// is an `x-signer-public-key`: a public key or identity document address, or `declared` for the
    /// document that the index has for the file. The signed address is that of the content: for a
    /// file in an archive, it is not the address of the archive.
    async fn verify(request: &HttpRequest, signed_address: Option<&XorName>, indexed: Option<String>, document: Option<&str>, identity_service: &IdentityService) -> Self {
        let (signature_hex, is_indexed) = match request.headers().get("x-data-signature") {
            Some(data_signature_header) => (data_signature_header.to_str().ok(), false),
            None => (indexed.as_deref(), true),
        };
        let check = request.headers().get("x-signer-public-key").and_then(|header| header.to_str().ok()).and_then(SignerCheck::parse);
        let verified = match (check, signature_hex, signed_address) {
            (Some(check), Some(signature_hex), Some(signed_address)) => {
                let (data_hex, store_type) = (hex::encode(signed_address), get_store_type(request));
                match (check, document) {
                    (SignerCheck::Declared, Some(document)) =>
                        Some(identity_service.verify_declared(document, None, signature_hex, &data_hex, store_type).await),
                    // there is no signer to verify with
                    (SignerCheck::Declared, None) => None,
                    // the file may be signed by another document of the expected identity
                    (SignerCheck::Expected(signer), Some(document)) if is_indexed && is_address(signer) =>
                        Some(identity_service.verify_declared(document, Some(signer), signature_hex, &data_hex, store_type).await),
                    (SignerCheck::Expected(signer), _) => Some(identity_service.verify(signer, signature_hex, &data_hex, store_type).await),
                }
            }
            _ => None,
        };
        DataSignature { indexed, verified, content: ContentCheck::NotNeeded }
    }

    /// The signature of a file in an archive signs its `xorname`, so its content must be hashed
    /// too, unless the signature is not valid anyway. A hash that is known is always used, but a
    /// range request does not wait for one. Otherwise, it waits until `deadline`, after which the
    /// result is pending, and the hashing is returned to be kept going while the file is sent.
    async fn check_content(&mut self, request: &HttpRequest, signed_address: Option<&XorName>, file: &ArchiveFile,
                           content_hash_service: &ContentHashService, deadline: tokio::time::Instant) -> Result<Option<HashWaiter>, ChunkError> {
        let Some(signed_address) = signed_address else { return Ok(None) };
        if !matches!(self.verified.as_ref().and_then(|crypto| crypto.verified), Some(Verified::True | Verified::Pending)) {
            return Ok(None);
        }
        if let Some(hash) = content_hash_service.known_hash(file).await {
            self.content = ContentCheck::of(hash, signed_address);
            return Ok(None);
        }
        if request.headers().contains_key(RANGE) {
            self.content = ContentCheck::Unchecked;
            return Ok(None);
        }
        let hashing = content_hash_service.hash(file);
        match tokio::time::timeout_at(deadline, hashing.hash()).await {
            Ok(hash) => {
                self.content = ContentCheck::of(hash?, signed_address);
                Ok(None)
            }
            Err(_) => {
                debug!("time limit reached while hashing [{}]", file.path);
                self.content = ContentCheck::Pending;
                Ok(Some(hashing))
            }
        }
    }

    /// Value of `x-data-signature-verified`: `None` if nothing was checked. It is only `true` if
    /// both the signature and the content are.
    fn header_value(&self) -> Option<Verified> {
        let verified = self.verified.as_ref()?.verified.unwrap_or(Verified::False);
        match (verified, self.content) {
            (Verified::False, _) | (_, ContentCheck::Mismatched) => Some(Verified::False),
            (_, ContentCheck::Unchecked) => None,
            (_, ContentCheck::Pending) => Some(Verified::Pending),
            (verified, _) => Some(verified),
        }
    }
}


/// Without a `header_builder`, it isn't known whether the content is signed, as it wasn't looked up. How
/// long to cache it is then left out, so that the client keeps to what it was told with the content.
fn build_not_modified_response(resolved_address: &ResolvedAddress, header_builder: Option<&HeaderBuilder>) -> HttpResponse {
    let mut builder = HttpResponse::NotModified();
    if let Some(header_builder) = header_builder {
        builder
            .insert_header(header_builder.build_cache_control_header(resolved_address.is_resolved_from_mutable))
            .insert_header(header_builder.build_expires_header(resolved_address.is_resolved_from_mutable));
    }
    let header_builder = HeaderBuilder::new(resolved_address.ttl);
    builder
        .insert_header(header_builder.build_etag_header(&resolved_address.xor_name))
        .insert_header(header_builder.build_vary_header())
        .insert_header(header_builder.build_server_header())
        .finish()
}

/// Always plain text, which a browser must not run as HTML. The body is left out for a HEAD request.
fn build_text_response(text: &str, resolved_address: &ResolvedAddress, header_builder: &HeaderBuilder) -> HttpResponse {
    HttpResponse::Ok()
        .insert_header(header_builder.build_cache_control_header(resolved_address.is_resolved_from_mutable))
        .insert_header(header_builder.build_expires_header(resolved_address.is_resolved_from_mutable))
        .insert_header(header_builder.build_vary_header())
        .insert_header(header_builder.build_etag_header(&resolved_address.xor_name))
        .insert_header(header_builder.build_server_header())
        .insert_header(header_builder.build_content_type_header_from_mime(&TEXT_PLAIN_UTF_8))
        .insert_header((X_CONTENT_TYPE_OPTIONS, "nosniff"))
        .body(text.to_string())
}

/// The head of the identity, as JSON exactly as it is stored, so that the reader can check its
/// address and signature. It changes when the identity is rotated, so it is cached for no longer
/// than a `current` key is: 10 times `--cached-mutable-ttl`. An invalid chain is an error.
async fn build_identity_response(request: &HttpRequest, identity: &str, resolved_address: &ResolvedAddress, identity_service: &IdentityService, cached_mutable_ttl: u64) -> HttpResponse {
    let (head, document) = match identity_service.get_head_document(identity.to_string(), get_store_type(request)).await {
        Ok(resolved) => resolved,
        Err(e) => return actix_web::ResponseError::error_response(&e),
    };
    let header_builder = HeaderBuilder::new(resolved_address.ttl.min(cached_mutable_ttl.saturating_mul(10))).with_signed(!resolved_address.zone_signers.is_empty());
    let head_address = XorName::from_hex(&head.document).unwrap_or(resolved_address.xor_name);
    let is_modified = request.headers().get(IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .is_none_or(|value| value.trim_matches('"') != head.document);
    let mut builder = if is_modified { HttpResponse::Ok() } else { HttpResponse::NotModified() };
    builder
        .insert_header(header_builder.build_cache_control_header(true))
        .insert_header(header_builder.build_expires_header(true))
        .insert_header(header_builder.build_vary_header())
        .insert_header(header_builder.build_etag_header(&head_address))
        .insert_header(header_builder.build_server_header())
        .insert_header(("x-identity", head.identity.clone().unwrap_or_else(|| identity.to_string())))
        .insert_header(("x-identity-head", head.document.clone()))
        .insert_header(("x-identity-key-status", head.key_status.to_string()));
    if !is_modified {
        return builder.finish();
    }
    builder
        .insert_header(header_builder.build_content_type_header_from_mime(&APPLICATION_JSON))
        .insert_header((X_CONTENT_TYPE_OPTIONS, "nosniff"))
        .body(document)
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
            .insert_header(header_builder.build_vary_header())
            .insert_header(header_builder.build_server_header())
            .insert_header(header_builder.build_content_type_header_from_mime(&mime))
            .body(body)
    } else {
        HttpResponse::Ok()
            // can only use etag for one content-type currently. JSON can have priority as could cause app issues.
            .insert_header(header_builder.build_vary_header())
            .insert_header(header_builder.build_server_header())
            .insert_header(header_builder.build_content_type_header_from_mime(&mime))
            .body(body)
    }
}

fn update_partial_content_response(builder: &mut HttpResponseBuilder, resolved_address: &ResolvedAddress, header_builder: &HeaderBuilder, range_props: &RangeProps, modified_time: Option<u64>) {
    builder
        .insert_header(header_builder.build_content_range_header(range_props.range_from().unwrap(), range_props.range_to().unwrap(), range_props.content_length()))
        .insert_header(header_builder.build_accept_ranges_header())
        .insert_header(header_builder.build_cache_control_header(resolved_address.is_resolved_from_mutable))
        .insert_header(header_builder.build_expires_header(resolved_address.is_resolved_from_mutable))
        .insert_header(header_builder.build_vary_header())
        .insert_header(header_builder.build_etag_header(&resolved_address.xor_name))
        .insert_header(header_builder.build_server_header())
        .insert_header(header_builder.build_content_type_header(range_props.extension()));
    if let Some(modified_time) = modified_time {
        builder.insert_header(header_builder.build_last_modified_header(modified_time));
    }
}

fn update_full_content_response(builder: &mut HttpResponseBuilder, resolved_address: &ResolvedAddress, header_builder: &HeaderBuilder, range_props: &RangeProps, modified_time: Option<u64>) {
    builder
        .insert_header(header_builder.build_content_length_header(range_props.content_length()))
        .insert_header(header_builder.build_cache_control_header(resolved_address.is_resolved_from_mutable))
        .insert_header(header_builder.build_expires_header(resolved_address.is_resolved_from_mutable))
        .insert_header(header_builder.build_vary_header())
        .insert_header(header_builder.build_etag_header(&resolved_address.xor_name))
        .insert_header(header_builder.build_server_header())
        .insert_header(header_builder.build_content_type_header(range_props.extension()));
    if let Some(modified_time) = modified_time {
        builder.insert_header(header_builder.build_last_modified_header(modified_time));
    }
}

/// While `hashing` is pending, it is kept going while the file is sent, and until it is done once
/// all of the file has been sent.
async fn get_data_archive(request: &HttpRequest, resolved_address: &ResolvedAddress, header_builder: &HeaderBuilder, file_service: FileService, archive_info: ArchiveInfo,
                          signature: DataSignature, hashing: Option<HashWaiter>) -> Result<HttpResponse, ChunkError> {
    if archive_info.size == 0 {
        // a size of 0 would be taken as the size of all the data, so an empty file is not downloaded. It has no ranges
        let extension = Path::new(&archive_info.path_string).extension().and_then(|extension| extension.to_str()).unwrap_or_default().to_string();
        let empty = futures_util::stream::empty::<Result<Bytes, chunk_streamer::Error>>();
        return Ok(build_data_response(HashingBody::new(empty, hashing), &RangeProps::new(None, None, 0, extension), resolved_address, header_builder, Some(archive_info.modified_time), signature));
    }
    let (chunk_receiver, range_props) = file_service.download_data_request(request, archive_info.path_string, archive_info.resolved_xor_addr, archive_info.offset, archive_info.size).await?;
    Ok(build_data_response(HashingBody::new(chunk_receiver, hashing), &range_props, resolved_address, header_builder, Some(archive_info.modified_time), signature))
}

/// Builds a 206 response for a range request, or a 200 response otherwise, with Content-Length set to
/// the length of the body (the range length for a 206). A HEAD request gets the same headers as GET.
fn build_data_response<S>(chunk_receiver: HashingBody<S>, range_props: &RangeProps, resolved_address: &ResolvedAddress, header_builder: &HeaderBuilder, modified_time: Option<u64>, signature: DataSignature) -> HttpResponse
where S: Stream<Item = Result<Bytes, chunk_streamer::Error>> + Unpin + 'static {
    let mut builder = if range_props.is_range() {
        let mut builder = HttpResponse::PartialContent();
        update_partial_content_response(&mut builder, resolved_address, header_builder, range_props, modified_time);
        builder
    } else {
        let mut builder = HttpResponse::Ok();
        update_full_content_response(&mut builder, resolved_address, header_builder, range_props, modified_time);
        builder
    };
    if let Some(verified) = signature.header_value() {
        builder.insert_header(("x-data-signature-verified", verified.to_string()));
    }
    if let Some(verified) = signature.verified {
        if let Some(identity) = verified.identity {
            builder.insert_header(("x-signer-identity", identity));
        }
        if let Some(key_status) = verified.key_status {
            builder.insert_header(("x-signer-key-status", key_status.to_string()));
        }
    }
    if let Some(indexed) = signature.indexed {
        builder.insert_header(("x-data-signature", indexed));
    }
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

async fn get_data_xor(request: &HttpRequest, resolved_address: &ResolvedAddress, header_builder: &HeaderBuilder, file_service: FileService, signature: DataSignature) -> Result<HttpResponse, ChunkError> {
    let (chunk_receiver, range_props) = file_service.get_data(&request, &resolved_address).await?;
    Ok(build_data_response(HashingBody::new(chunk_receiver, None), &range_props, resolved_address, header_builder, None, signature))
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::test::TestRequest;
    use clap::Parser;
    use saorsa_pqc::ml_dsa_65;

    const ADDRESS: [u8; 32] = [1; 32];

    /// A public key, and its signature of the data.
    fn sign_with_new_key(data: &[u8]) -> (String, String) {
        let dsa = ml_dsa_65();
        let (public_key, secret_key) = dsa.generate_keypair().unwrap();
        let signature = dsa.sign(&secret_key, data).unwrap();
        (hex::encode(public_key.to_bytes()), hex::encode(signature.to_bytes()))
    }

    fn signed_request(public_key: &str, signature: Option<&str>) -> HttpRequest {
        let request = TestRequest::get().insert_header(("x-signer-public-key", public_key));
        match signature {
            Some(signature) => request.insert_header(("x-data-signature", signature)),
            None => request,
        }.to_http_request()
    }

    fn verify(request: HttpRequest, signed_address: Option<&XorName>, indexed: Option<&str>) -> Option<bool> {
        let identity_service = IdentityService::without_lookups(AntTpConfig::parse_from(&["anttp"]));
        let signature = futures_util::FutureExt::now_or_never(
            DataSignature::verify(&request, signed_address, indexed.map(|signature| signature.to_string()), None, &identity_service)).unwrap();
        signature.verified.map(|crypto| crypto.verified == Some(Verified::True))
    }

    #[test]
    fn test_verify_signature_non_archive() {
        let (public_key, signature) = sign_with_new_key(&ADDRESS);

        assert_eq!(verify(signed_request(&public_key, Some(&signature)), Some(&ADDRESS), None), Some(true));
        assert_eq!(verify(signed_request(&public_key, None), Some(&ADDRESS), None), None);
        assert_eq!(verify(TestRequest::get().to_http_request(), Some(&ADDRESS), None), None);
    }

    #[test]
    fn test_verify_signature_with_different_key() {
        let (public_key, _) = sign_with_new_key(&ADDRESS);
        let (_, other_signature) = sign_with_new_key(&ADDRESS);

        assert_eq!(verify(signed_request(&public_key, Some(&other_signature)), Some(&ADDRESS), None), Some(false));
        assert_eq!(verify(signed_request(&public_key, None), Some(&ADDRESS), Some(&other_signature)), Some(false));
    }

    #[test]
    fn test_verify_signature_from_index() {
        let (public_key, signature) = sign_with_new_key(&ADDRESS);
        let (_, other_signature) = sign_with_new_key(&ADDRESS);

        assert_eq!(verify(signed_request(&public_key, None), Some(&ADDRESS), Some(&signature)), Some(true));
        // a signature in the request is used instead of the one in the index
        assert_eq!(verify(signed_request(&public_key, Some(&other_signature)), Some(&ADDRESS), Some(&signature)), Some(false));
        assert_eq!(verify(signed_request(&public_key, Some(&signature)), Some(&ADDRESS), Some(&other_signature)), Some(true));
    }

    #[test]
    fn test_nothing_is_verified_without_a_declared_signer() {
        let (_, signature) = sign_with_new_key(&ADDRESS);

        assert_eq!(verify(signed_request("declared", None), Some(&ADDRESS), Some(&signature)), None);
        assert_eq!(verify(signed_request("declared", Some(&signature)), Some(&ADDRESS), None), None);
        assert_eq!(verify(signed_request("", None), Some(&ADDRESS), Some(&signature)), None);
    }

    #[test]
    fn test_verify_signature_without_content_address() {
        let (public_key, signature) = sign_with_new_key(&ADDRESS);

        assert_eq!(verify(signed_request(&public_key, Some(&signature)), None, Some(&signature)), None);
    }

    fn signature(verified: Option<Verified>, content: ContentCheck) -> DataSignature {
        DataSignature { indexed: None, verified: verified.map(|verified| Crypto { verified: Some(verified), ..Default::default() }), content }
    }

    #[test]
    fn test_header_value_is_only_true_if_the_content_is_too() {
        use ContentCheck::*;
        for (verified, content, expected) in [
            (Some(Verified::True), NotNeeded, Some(Verified::True)),
            (Some(Verified::True), Matched, Some(Verified::True)),
            (Some(Verified::True), Mismatched, Some(Verified::False)),
            (Some(Verified::True), Pending, Some(Verified::Pending)),
            (Some(Verified::True), Unchecked, None),
            (Some(Verified::Pending), Matched, Some(Verified::Pending)),
            (Some(Verified::Pending), Mismatched, Some(Verified::False)),
            (Some(Verified::False), NotNeeded, Some(Verified::False)),
            (None, NotNeeded, None),
        ] {
            assert_eq!(signature(verified, content).header_value(), expected, "{:?} {:?}", verified, content);
        }
    }

    mod check_content {
        use super::*;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use bytes::Bytes;
        use foyer::{HybridCache, HybridCacheBuilder};
        use futures_util::stream;
        use crate::service::content_hash_service::{ContentSource, ContentStream};

        const CONTENT: &[u8] = b"signed content";

        fn content_address() -> XorName {
            xor_name::XorName::from_content(CONTENT).0
        }

        fn file() -> ArchiveFile {
            ArchiveFile { archive_address: [1; 32], path: "data.txt".to_string(), data_address: [2; 32], offset: 512, size: CONTENT.len() as u64 }
        }

        /// Serves `content` after `delay`, or fails, counting the downloads.
        fn service(content: &'static [u8], delay: Duration, fail: bool, downloads: Arc<AtomicUsize>, hybrid_cache: Data<HybridCache<String, Vec<u8>>>) -> ContentHashService {
            let source: ContentSource = Arc::new(move |_, _, _| {
                downloads.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    tokio::time::sleep(delay).await;
                    if fail {
                        return Err(GetError::NetworkOffline("offline".to_string()).into());
                    }
                    Ok(Box::pin(stream::iter(vec![Ok(Bytes::from_static(content))])) as ContentStream)
                })
            });
            ContentHashService::new(hybrid_cache, source)
        }

        async fn memory_cache() -> Data<HybridCache<String, Vec<u8>>> {
            Data::new(HybridCacheBuilder::new().memory(16).storage().build().await.unwrap())
        }

        fn deadline() -> tokio::time::Instant {
            tokio::time::Instant::now() + Duration::from_secs(25)
        }

        fn request(range: bool) -> HttpRequest {
            let request = TestRequest::get();
            if range { request.insert_header((RANGE, "bytes=0-3")) } else { request }.to_http_request()
        }

        async fn check(service: &ContentHashService, verified: Verified, range: bool) -> (Result<Option<HashWaiter>, ChunkError>, DataSignature) {
            let mut signature = signature(Some(verified), ContentCheck::NotNeeded);
            let result = signature.check_content(&request(range), Some(&content_address()), &file(), service, deadline()).await;
            (result, signature)
        }

        #[tokio::test]
        async fn test_content_that_matches_is_true() {
            let downloads = Arc::new(AtomicUsize::new(0));
            let service = service(CONTENT, Duration::ZERO, false, downloads.clone(), memory_cache().await);

            let (result, signature) = check(&service, Verified::True, false).await;
            assert!(result.unwrap().is_none());
            assert_eq!(signature.header_value(), Some(Verified::True));

            // and the known hash is used for a range, without downloading it again
            let (_, signature) = check(&service, Verified::True, true).await;
            assert_eq!(signature.header_value(), Some(Verified::True));
            assert_eq!(downloads.load(Ordering::SeqCst), 1);
        }

        #[tokio::test]
        async fn test_other_content_is_false() {
            let downloads = Arc::new(AtomicUsize::new(0));
            let service = service(b"other content!", Duration::ZERO, false, downloads, memory_cache().await);

            let (_, signature) = check(&service, Verified::True, false).await;
            assert_eq!(signature.header_value(), Some(Verified::False));
        }

        #[tokio::test]
        async fn test_content_is_not_hashed_if_the_signature_is_not_valid() {
            let downloads = Arc::new(AtomicUsize::new(0));
            let service = service(CONTENT, Duration::ZERO, false, downloads.clone(), memory_cache().await);

            let (_, signature) = check(&service, Verified::False, false).await;
            assert_eq!(signature.header_value(), Some(Verified::False));
            assert_eq!(downloads.load(Ordering::SeqCst), 0);
        }

        #[tokio::test]
        async fn test_range_does_not_wait_for_hashing() {
            let downloads = Arc::new(AtomicUsize::new(0));
            let service = service(CONTENT, Duration::ZERO, false, downloads.clone(), memory_cache().await);

            let (result, signature) = check(&service, Verified::True, true).await;
            assert!(result.unwrap().is_none());
            assert_eq!(signature.header_value(), None);
            assert_eq!(downloads.load(Ordering::SeqCst), 0);
        }

        #[tokio::test(start_paused = true)]
        async fn test_time_limit_gives_pending_and_keeps_hashing() {
            let downloads = Arc::new(AtomicUsize::new(0));
            let service = service(CONTENT, Duration::from_secs(30), false, downloads.clone(), memory_cache().await);

            let (result, signature) = check(&service, Verified::True, false).await;
            assert_eq!(signature.header_value(), Some(Verified::Pending));
            let hashing = result.unwrap().expect("hashing is kept going");
            assert_eq!(hashing.hash().await.unwrap(), content_address());

            let (_, signature) = check(&service, Verified::True, false).await;
            assert_eq!(signature.header_value(), Some(Verified::True));
            assert_eq!(downloads.load(Ordering::SeqCst), 1);
        }

        #[tokio::test]
        async fn test_download_error_is_returned() {
            let downloads = Arc::new(AtomicUsize::new(0));
            let service = service(CONTENT, Duration::ZERO, true, downloads, memory_cache().await);

            let (result, _) = check(&service, Verified::True, false).await;
            assert!(matches!(result, Err(ChunkError::GetError(GetError::NetworkOffline(_)))));
        }
    }
}
