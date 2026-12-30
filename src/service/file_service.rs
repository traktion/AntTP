use std::cmp::min;
use std::path::Path;
use actix_http::header;
use actix_web::HttpRequest;
use ant_core::data::{DataChunk, XorName};
use bytes::{BufMut, BytesMut};
use chunk_streamer::chunk_receiver::ChunkReceiver;
use chunk_streamer::chunk_streamer::ChunkStreamer;
use futures_util::StreamExt;
use hex::ToHex;
use log::{debug, info};
use mockall::mock;
use mockall_double::double;
#[double]
use crate::client::ChunkCachingClient;
use crate::error::GetStreamError;
use crate::client::limited_stream::LimitedStream;
use crate::error::chunk_error::ChunkError;
use crate::service::resolver_service::ResolvedAddress;

/// A single byte range from a `Range` header, relative to the start of the file.
#[derive(Debug, PartialEq)]
enum RangeSpec {
    /// Inclusive start and end of the range, within the file
    Satisfiable(u64, u64),
    /// Valid syntax, but the range does not overlap the file (416)
    Unsatisfiable,
    /// Not a single, well-formed `bytes` range, so the header is ignored (200)
    Invalid,
}

/// Stream of file data, capped at the length of the requested range.
pub type DataStream = LimitedStream<ChunkReceiver>;

#[derive(Debug, Clone)]
pub struct RangeProps {
    range_from: Option<u64>,
    range_to: Option<u64>,
    content_length: u64,
    extension: String,
}

impl RangeProps {
    pub fn new(range_from: Option<u64>, range_to: Option<u64>, content_length: u64, extension: String) -> Self {
        Self { range_from, range_to, content_length, extension }
    }

    pub fn is_range(&self) -> bool {
        self.range_from.is_some() && self.range_to.is_some()
    }


    pub fn range_from(&self) -> Option<u64> {
        self.range_from
    }

    pub fn range_to(&self) -> Option<u64> {
        self.range_to
    }

    /// Length of the whole file, as reported after the `/` in `Content-Range`.
    pub fn content_length(&self) -> u64 {
        self.content_length
    }

    /// Length of the response body: the range length for a range request, else the full length.
    pub fn response_length(&self) -> u64 {
        match (self.range_from, self.range_to) {
            (Some(range_from), Some(range_to)) => range_to.saturating_sub(range_from).saturating_add(1),
            _ => self.content_length,
        }
    }

    pub fn extension(&self) -> &str {
        &self.extension
    }
}

pub struct Range {
    pub start: u64,
    pub end: u64,
}

#[derive(Clone)]
pub struct FileService {
    chunk_caching_client: ChunkCachingClient,
    download_threads: usize,
}

mock! {
    pub FileService {
        pub fn new(chunk_caching_client: ChunkCachingClient, download_threads: usize) -> Self;
        pub async fn get_data(&self, request: &HttpRequest, resolved_address: &ResolvedAddress) -> Result<(DataStream, RangeProps), ChunkError>;
        pub fn get_range<'a>(&self, request: Option<&'a HttpRequest>, offset_modifier: u64, size_modifier: u64) -> Result<(u64, u64, u64, bool), GetStreamError>;
        pub async fn download_data_request(&self, request: &HttpRequest, path_str: String, xor_name: XorName, offset_modifier: u64, size_modifier: u64) -> Result<(DataStream, RangeProps), ChunkError>;
        pub async fn download_data_bytes(&self, xor_name: XorName, range_from: u64, size_modifier: u64) -> Result<BytesMut, ChunkError>;
        pub async fn download_data_stream(&self, xor_name: XorName, range_from: u64, size_modifier: u64) -> Result<DataStream, ChunkError>;
    }
    impl Clone for FileService {
        fn clone(&self) -> Self;
    }
}

impl FileService {
    pub fn new(chunk_caching_client: ChunkCachingClient, download_threads: usize) -> Self {
        FileService { chunk_caching_client, download_threads }
    }

    pub async fn get_data(&self, request: &HttpRequest, resolved_address: &ResolvedAddress) -> Result<(DataStream, RangeProps), ChunkError> {
        self.download_data_request(request, resolved_address.file_path.clone(), resolved_address.xor_name, 0, 0).await
    }

    pub async fn download_data_request(
        &self,
        request: &HttpRequest,
        path_str: String,
        xor_name: XorName,
        offset_modifier: u64,
        size_modifier: u64,
    ) -> Result<(DataStream, RangeProps), ChunkError> {
        let data_map_chunk: DataChunk = self.chunk_caching_client.chunk_get_internal(&xor_name).await?;

        let chunk_streamer = ChunkStreamer::new(xor_name.encode_hex(), data_map_chunk.content, self.chunk_caching_client.clone(), self.download_threads);
        let content_length = self.get_content_length(&chunk_streamer, size_modifier).await?;

        let (range_from, range_to, range_length, is_range_request) = self.get_range(Some(&request), offset_modifier, content_length)?;

        let chunk_receiver = LimitedStream::for_range(chunk_streamer.open(range_from, range_to).await?, range_from, range_to);

        let extension = Path::new(&path_str).extension().unwrap_or_default().to_str().unwrap_or_default().to_string();
        let (maybe_response_range_from, maybe_response_range_to) =
            self.get_response_range(range_from, range_to, is_range_request, offset_modifier);
        let xor_name_hex: String = xor_name.encode_hex();
        info!("streaming item [{}] at addr [{}], range_from: [{}], range_to: [{}], offset_modifier: [{}], size_modifier: [{}], content_length: [{}], range_length: [{}], response_range_from: [{}], response_range_to: [{}]",
                path_str, xor_name_hex, range_from, range_to, offset_modifier, size_modifier, content_length, range_length, maybe_response_range_from.unwrap_or(0), maybe_response_range_to.unwrap_or(0));
        Ok((chunk_receiver, RangeProps::new(maybe_response_range_from, maybe_response_range_to, content_length, extension)))
    }

    async fn get_content_length(&self, chunk_streamer: &ChunkStreamer<ChunkCachingClient>, size_modifier: u64) -> Result<u64, ChunkError> {
        if size_modifier > 0 {
            // file is in an archive (so, we already have the size)
            Ok(size_modifier)
        } else {
            // file is standalone (so, need to calculate the size)
            match chunk_streamer.get_stream_size().await? {
                0 => Err(GetStreamError::BadReceiver("data is empty".to_string()).into()),
                total_size => Ok(total_size),
            }
        }
    }

    /// Works out the absolute byte range to stream, for a file of `size_modifier` bytes starting at
    /// `offset_modifier`. Returns `(range_from, range_to, range_length, is_range_request)`, where
    /// `range_from` and `range_to` are inclusive and `range_length` is the number of bytes.
    ///
    /// A `Range` header that can't be parsed (or is a multi-range request) is ignored, as RFC 9110
    /// allows, so the whole file is returned. A valid range that doesn't overlap the file is an error.
    pub fn get_range(&self, request: Option<&HttpRequest>, offset_modifier: u64, size_modifier: u64) -> Result<(u64, u64, u64, bool), GetStreamError> {
        debug!("get_range - offset_modifier [{}], size_modifier [{}]", offset_modifier, size_modifier);
        let last_index = size_modifier.saturating_sub(1); // ranges are zero indexed and inclusive
        let range_header = request.and_then(|request| request.headers().get(header::RANGE));
        match range_header.map(|value| Self::parse_range_header(value.to_str().unwrap_or(""), size_modifier)) {
            Some(RangeSpec::Satisfiable(from, to)) => Ok((offset_modifier + from, offset_modifier + to, to - from + 1, true)),
            Some(RangeSpec::Unsatisfiable) => Err(GetStreamError::RangeNotSatisfiable(size_modifier)),
            Some(RangeSpec::Invalid) | None => Ok((offset_modifier, offset_modifier + last_index, size_modifier, false)),
        }
    }

    /// Parses a single `bytes` range (`bytes=from-to`, `bytes=from-` or `bytes=-suffix_length`)
    /// against a file of `size` bytes, giving a range relative to the start of the file.
    fn parse_range_header(value: &str, size: u64) -> RangeSpec {
        let Some((unit, range)) = value.split_once('=') else {
            return RangeSpec::Invalid;
        };
        // todo: support multi-range requests (comma separated): https://github.com/traktion/AntTP/issues/263
        if !unit.trim().eq_ignore_ascii_case("bytes") || range.contains(',') {
            return RangeSpec::Invalid;
        }
        let Some((from_str, to_str)) = range.trim().split_once('-') else {
            return RangeSpec::Invalid;
        };
        let to = if to_str.is_empty() {
            None
        } else {
            match Self::parse_digits(to_str) {
                Some(to) => Some(to),
                None => return RangeSpec::Invalid,
            }
        };
        if from_str.is_empty() {
            // suffix range: the last `suffix_length` bytes
            match to {
                None => RangeSpec::Invalid,
                Some(0) => RangeSpec::Unsatisfiable,
                Some(_) if size == 0 => RangeSpec::Unsatisfiable,
                Some(suffix_length) => RangeSpec::Satisfiable(size - min(suffix_length, size), size - 1),
            }
        } else {
            let Some(from) = Self::parse_digits(from_str) else {
                return RangeSpec::Invalid;
            };
            if to.is_some_and(|to| to < from) {
                RangeSpec::Invalid
            } else if from >= size {
                RangeSpec::Unsatisfiable
            } else {
                // range_to must not exceed the last byte of the file
                RangeSpec::Satisfiable(from, min(to.unwrap_or(size - 1), size - 1))
            }
        }
    }

    /// Parses a range position, which RFC 9110 allows to be ASCII digits only (`u64::from_str`
    /// would also accept a leading `+`).
    fn parse_digits(value: &str) -> Option<u64> {
        if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
            value.parse::<u64>().ok()
        } else {
            None
        }
    }

    fn get_response_range(&self, range_from: u64, range_to: u64, is_range_request: bool, offset_modifier: u64) -> (Option<u64>, Option<u64>) {
        if is_range_request {
            (Some(range_from - offset_modifier), Some(range_to - offset_modifier))
        } else {
            (None, None)
        }
    }
    
    pub async fn download_data_bytes(&self, xor_name: XorName, range_from: u64, size_modifier: u64) -> Result<BytesMut, ChunkError> {
        match self.download_data(xor_name, range_from, size_modifier).await {
            Ok(mut chunk_receiver) => {
                let mut buf = BytesMut::with_capacity(usize::try_from(chunk_receiver.remaining()).unwrap_or(0));
                let mut has_data = true;
                while has_data {
                    match chunk_receiver.next().await {
                        Some(item) => match item {
                            Ok(bytes) => buf.put(bytes),
                            Err(e) => return Err(e.into()),
                        },
                        None => has_data = false
                    };
                }
                Ok(buf)
            }
            Err(e) => Err(e)
        }
    }

    /// Streams `size_modifier` bytes of the data at `xor_name`, starting at `range_from`.
    pub async fn download_data_stream(&self, xor_name: XorName, range_from: u64, size_modifier: u64) -> Result<DataStream, ChunkError> {
        self.download_data(xor_name, range_from, size_modifier).await
    }

    // todo: refactor/merge with download_data_request above
    async fn download_data(&self, xor_name: XorName, range_from: u64, size_modifier: u64) -> Result<DataStream, ChunkError> {
        let xor_name_hex: String = xor_name.encode_hex();
        debug!("download data xor_name: [{}], offset: [{}], size: [{}]", xor_name_hex, range_from, size_modifier);
        let data_map_chunk: DataChunk = match self.chunk_caching_client.chunk_get_internal(&xor_name).await {
            Ok(chunk) => chunk,
            Err(e) => return Err(e),
        };

        let chunk_streamer = ChunkStreamer::new(xor_name_hex, data_map_chunk.content, self.chunk_caching_client.clone(), self.download_threads);
        let content_length = self.get_content_length(&chunk_streamer, size_modifier).await?;
        let (range_from, range_to, _, _) = self.get_range(None, range_from, content_length)?;

        Ok(LimitedStream::for_range(chunk_streamer.open(range_from, range_to).await?, range_from, range_to))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::test::TestRequest;
    use ant_core::data::DataChunk;
    use crate::client::MockChunkCachingClient;
    use crate::error::GetError;

    fn create_test_service(mock_chunk_caching_client: MockChunkCachingClient) -> FileService {
        let mut mock_chunk_caching_client = mock_chunk_caching_client;
        mock_chunk_caching_client.expect_clone()
            .returning(|| {
                let mut m = MockChunkCachingClient::default();
                m.expect_clone().returning(MockChunkCachingClient::default);
                m
            });
        FileService {
            chunk_caching_client: mock_chunk_caching_client,
            download_threads: 8,
        }
    }

    #[test]
    fn test_range_props() {
        let props = RangeProps::new(Some(0), Some(100), 200, "txt".to_string());
        assert!(props.is_range());
        assert_eq!(props.range_from(), Some(0));
        assert_eq!(props.range_to(), Some(100));
        assert_eq!(props.content_length(), 200);
        assert_eq!(props.extension(), "txt");

        let props_no_range = RangeProps::new(None, None, 200, "txt".to_string());
        assert!(!props_no_range.is_range());
    }

    #[test]
    fn test_range_props_response_length() {
        assert_eq!(RangeProps::new(Some(0), Some(99), 1000, "txt".to_string()).response_length(), 100);
        assert_eq!(RangeProps::new(Some(5), Some(5), 1000, "txt".to_string()).response_length(), 1);
        assert_eq!(RangeProps::new(Some(994), Some(999), 1000, "txt".to_string()).response_length(), 6);
        assert_eq!(RangeProps::new(None, None, 1000, "txt".to_string()).response_length(), 1000);
    }

    fn get_range_for(range_header: Option<&str>, offset_modifier: u64, size_modifier: u64) -> Result<(u64, u64, u64, bool), GetStreamError> {
        let service = create_test_service(MockChunkCachingClient::default());
        let mut req = TestRequest::default();
        if let Some(range_header) = range_header {
            req = req.insert_header((header::RANGE, range_header));
        }
        service.get_range(Some(&req.to_http_request()), offset_modifier, size_modifier)
    }

    #[actix_web::test]
    async fn test_get_range_no_header() {
        let service = create_test_service(MockChunkCachingClient::default());
        assert_eq!(service.get_range(None, 0, 100).unwrap(), (0, 99, 100, false));
        assert_eq!(get_range_for(None, 0, 100).unwrap(), (0, 99, 100, false));
    }

    #[actix_web::test]
    async fn test_get_range_with_header() {
        assert_eq!(get_range_for(Some("bytes=10-50"), 0, 100).unwrap(), (10, 50, 41, true));
    }

    #[actix_web::test]
    async fn test_get_range_with_header_open_end() {
        assert_eq!(get_range_for(Some("bytes=10-"), 0, 100).unwrap(), (10, 99, 90, true));
    }

    #[actix_web::test]
    async fn test_get_range_with_header_end_over_length() {
        assert_eq!(get_range_for(Some("bytes=10-120"), 0, 100).unwrap(), (10, 99, 90, true));
    }

    #[actix_web::test]
    async fn test_get_range_single_byte() {
        assert_eq!(get_range_for(Some("bytes=0-0"), 0, 100).unwrap(), (0, 0, 1, true));
        assert_eq!(get_range_for(Some("bytes=50-50"), 0, 100).unwrap(), (50, 50, 1, true));
        assert_eq!(get_range_for(Some("bytes=99-99"), 0, 100).unwrap(), (99, 99, 1, true));
        assert_eq!(get_range_for(Some("bytes=0-0"), 0, 1).unwrap(), (0, 0, 1, true));
    }

    #[actix_web::test]
    async fn test_get_range_single_byte_in_archive() {
        assert_eq!(get_range_for(Some("bytes=0-0"), 1000, 100).unwrap(), (1000, 1000, 1, true));
        assert_eq!(get_range_for(Some("bytes=50-50"), 1000, 100).unwrap(), (1050, 1050, 1, true));
    }

    #[actix_web::test]
    async fn test_get_range_suffix() {
        assert_eq!(get_range_for(Some("bytes=-10"), 0, 100).unwrap(), (90, 99, 10, true));
        assert_eq!(get_range_for(Some("bytes=-1"), 0, 100).unwrap(), (99, 99, 1, true));
        assert_eq!(get_range_for(Some("bytes=-10"), 1000, 100).unwrap(), (1090, 1099, 10, true));
    }

    #[actix_web::test]
    async fn test_get_range_suffix_over_length() {
        assert_eq!(get_range_for(Some("bytes=-500"), 0, 100).unwrap(), (0, 99, 100, true));
    }

    #[actix_web::test]
    async fn test_get_range_unsatisfiable() {
        for range_header in ["bytes=100-", "bytes=100-200", "bytes=500-500", "bytes=-0"] {
            assert!(matches!(get_range_for(Some(range_header), 0, 100), Err(GetStreamError::RangeNotSatisfiable(100))), "{}", range_header);
        }
        // nothing is satisfiable in an empty file
        for range_header in ["bytes=0-0", "bytes=0-", "bytes=-10"] {
            assert!(matches!(get_range_for(Some(range_header), 0, 0), Err(GetStreamError::RangeNotSatisfiable(0))), "{}", range_header);
        }
    }

    #[actix_web::test]
    async fn test_get_range_invalid_header_is_ignored() {
        for range_header in ["bytes=50-10", "bytes=-", "bytes=a-b", "bytes=10", "items=0-10", "0-10", "bytes=0-9,20-29",
                             "bytes=+0-+0", "bytes=-+10", "bytes=10 - 50", "bytes=10-5O", "bytes=99999999999999999999-"] {
            assert_eq!(get_range_for(Some(range_header), 0, 100).unwrap(), (0, 99, 100, false), "{}", range_header);
        }
    }

    #[actix_web::test]
    async fn test_get_range_header_whitespace_and_case() {
        assert_eq!(get_range_for(Some("Bytes= 10-50"), 0, 100).unwrap(), (10, 50, 41, true));
    }

    #[actix_web::test]
    async fn test_get_response_range() {
        let service = create_test_service(MockChunkCachingClient::default());
        
        let (start, end) = service.get_response_range(10, 50, true, 0);
        assert_eq!(start, Some(10));
        assert_eq!(end, Some(50));

        let (start, end) = service.get_response_range(10, 50, false, 0);
        assert_eq!(start, None);
        assert_eq!(end, None);

        // With offset modifier
        let (start, end) = service.get_response_range(15, 55, true, 5);
        assert_eq!(start, Some(10));
        assert_eq!(end, Some(50));
    }

    #[actix_web::test]
    async fn test_download_data_bytes_success() {
        let xor_name = XorName::default();
        let data = vec![1, 2, 3, 4, 5];
        let chunk = DataChunk::from_content(data.clone().into());

        let mut mock_chunk_client_for_service = MockChunkCachingClient::default();
        mock_chunk_client_for_service.expect_chunk_get_internal()
            .with(mockall::predicate::eq(xor_name))
            .times(1)
            .returning(move |_| Ok(chunk.clone()));
        
        let data_for_clone_2 = data.clone();
        mock_chunk_client_for_service.expect_clone()
            .times(1..)
            .returning(move || {
                let mut mock = MockChunkCachingClient::default();
                let data_cloned = data_for_clone_2.clone();
                mock.expect_chunk_get()
                    .returning(move |_| Ok(Some(DataChunk::from_content(data_cloned.clone().into()))));
                mock.expect_clone()
                    .returning(|| MockChunkCachingClient::default());
                mock
            });

        let service = FileService {
            chunk_caching_client: mock_chunk_client_for_service,
            download_threads: 8,
        };
        let result = service.download_data_bytes(xor_name, 0, 5).await;
        
        assert!(result.is_ok());
        let bytes = result.unwrap();
        assert_eq!(bytes.as_ref(), &data);
    }
    
    #[actix_web::test]
    async fn test_get_data_success() {
        let data = test_blob(5);
        let xor_name = XorName::from([5u8; 32]);
        let service = encrypted_service(&data, xor_name).await;
        let req = TestRequest::default().to_http_request();
        let resolved_address = ResolvedAddress {
            is_found: true,
            xor_name,
            file_path: "test.txt".to_string(),
            is_resolved_from_mutable: false,
            is_modified: false,
            is_allowed: true,
            archive: None,
            ttl: 0,
            text: None,
            identity: None,
            zone_signers: vec![],
        };

        let result = service.get_data(&req, &resolved_address).await;
        assert!(result.is_ok());
        let (receiver, props) = result.unwrap();
        assert_eq!(props.extension(), "txt");
        assert_eq!(props.content_length(), 5);
        assert_eq!(collect_stream(receiver).await, data.to_vec());
    }

    #[actix_web::test]
    async fn test_get_data_range_success() {
        let xor_name = XorName::default();
        let data = vec![1, 2, 3, 4, 5];
        let chunk = DataChunk::from_content(data.clone().into());

        let mut mock_chunk_client = MockChunkCachingClient::default();
        mock_chunk_client.expect_chunk_get_internal()
            .with(mockall::predicate::eq(xor_name))
            .times(1)
            .returning(move |_| Ok(chunk.clone()));

        let data_for_clone = data.clone();
        mock_chunk_client.expect_clone()
            .times(1..)
            .returning(move || {
                let mut mock = MockChunkCachingClient::default();
                let data_cloned = data_for_clone.clone();
                mock.expect_chunk_get()
                    .returning(move |_| Ok(Some(DataChunk::from_content(data_cloned.clone().into()))));
                mock.expect_clone()
                    .returning(|| MockChunkCachingClient::default());
                mock
            });

        let service = FileService {
            chunk_caching_client: mock_chunk_client,
            download_threads: 8,
        };
        let req = TestRequest::default()
            .insert_header((header::RANGE, "bytes=1-3"))
            .to_http_request();
        
        let result = service.download_data_request(&req, "test.txt".to_string(), xor_name, 0, 5).await;
        assert!(result.is_ok());
        let (mut receiver, props) = result.unwrap();
        assert_eq!(props.range_from(), Some(1));
        assert_eq!(props.range_to(), Some(3));
        assert_eq!(props.content_length(), 5);
        
        let mut received_data = Vec::new();
        while let Some(res) = receiver.next().await {
            received_data.extend_from_slice(&res.unwrap());
        }
        assert!(!received_data.is_empty());
    }

    // Self-encrypted blob, served via mocks, so the real ChunkStreamer is exercised.
    const MIB: usize = 1024 * 1024;

    fn chunk_client_for(chunks: std::sync::Arc<std::collections::HashMap<XorName, bytes::Bytes>>) -> MockChunkCachingClient {
        let mut mock = MockChunkCachingClient::default();
        let lookup = chunks.clone();
        mock.expect_chunk_get()
            .returning(move |addr| Ok(lookup.get(addr).map(|content| DataChunk::new(*addr, content.clone()))));
        mock.expect_clone().returning(move || chunk_client_for(chunks.clone()));
        mock
    }

    async fn encrypted_service(data: &bytes::Bytes, data_map_xor: XorName) -> FileService {
        let (encrypted, data_map) = chunk_streamer::chunk_encrypter::ChunkEncrypter::new()
            .encrypt(true, data.clone()).await.expect("encrypt");
        // includes the chunks of any shrunk (child) data map, so key by content address
        let chunks: std::collections::HashMap<XorName, bytes::Bytes> = encrypted.into_iter()
            .map(|chunk| (ant_core::data::compute_address(&chunk.content), chunk.content))
            .collect();
        let data_map_chunk = DataChunk::new(data_map_xor, bytes::Bytes::from(rmp_serde::to_vec(&data_map).unwrap()));

        let mut mock = chunk_client_for(std::sync::Arc::new(chunks));
        mock.expect_chunk_get_internal()
            .with(mockall::predicate::eq(data_map_xor))
            .returning(move |_| Ok(data_map_chunk.clone()));
        FileService { chunk_caching_client: mock, download_threads: 8 }
    }

    fn test_blob(size: usize) -> bytes::Bytes {
        bytes::Bytes::from((0..size).map(|i| (i * 31 % 251) as u8).collect::<Vec<u8>>())
    }

    async fn collect_stream(mut stream: DataStream) -> Vec<u8> {
        let mut out = Vec::new();
        while let Some(item) = stream.next().await {
            out.extend_from_slice(&item.unwrap());
        }
        out
    }

    // A file over 4 MiB, at an offset inside a larger (tarchive-like) blob, ending before the blob ends.
    const FILE_OFFSET: usize = 1_000_000;
    const FILE_SIZE: usize = 9 * MIB + 123;
    const BLOB_SIZE: usize = 13 * MIB;

    #[actix_web::test]
    async fn test_download_data_request_large_archive_file_full() {
        let blob = test_blob(BLOB_SIZE);
        let xor_name = XorName::from([7u8; 32]);
        let service = encrypted_service(&blob, xor_name).await;
        let req = TestRequest::default().to_http_request();

        let (stream, props) = service.download_data_request(&req, "big.bin".to_string(), xor_name, FILE_OFFSET as u64, FILE_SIZE as u64).await.unwrap();
        assert!(!props.is_range());
        assert_eq!(props.content_length(), FILE_SIZE as u64);
        let received = collect_stream(stream).await;
        assert_eq!(received.len(), FILE_SIZE);
        assert!(received == blob[FILE_OFFSET..FILE_OFFSET + FILE_SIZE]);
    }

    #[actix_web::test]
    async fn test_download_data_request_large_archive_file_range() {
        let blob = test_blob(BLOB_SIZE);
        let xor_name = XorName::from([7u8; 32]);
        let service = encrypted_service(&blob, xor_name).await;
        // spans more than one 4 MiB window and ends before the end of the file
        let (from, to) = (100usize, 5 * MIB + 7);
        let req = TestRequest::default()
            .insert_header((header::RANGE, format!("bytes={}-{}", from, to)))
            .to_http_request();

        let (stream, props) = service.download_data_request(&req, "big.bin".to_string(), xor_name, FILE_OFFSET as u64, FILE_SIZE as u64).await.unwrap();
        assert_eq!(props.range_from(), Some(from as u64));
        assert_eq!(props.range_to(), Some(to as u64));
        let received = collect_stream(stream).await;
        assert_eq!(received.len(), to - from + 1);
        assert!(received == blob[FILE_OFFSET + from..=FILE_OFFSET + to]);
    }

    #[actix_web::test]
    async fn test_download_data_bytes_large_archive_file() {
        let blob = test_blob(BLOB_SIZE);
        let xor_name = XorName::from([7u8; 32]);
        let service = encrypted_service(&blob, xor_name).await;

        let bytes = service.download_data_bytes(xor_name, FILE_OFFSET as u64, FILE_SIZE as u64).await.unwrap();
        assert_eq!(bytes.len(), FILE_SIZE);
        assert!(bytes.as_ref() == &blob[FILE_OFFSET..FILE_OFFSET + FILE_SIZE]);
    }

    const SMALL_FILE_SIZE: usize = 1000;

    async fn download_range(service: &FileService, xor_name: XorName, range_header: &str, offset: u64, size: u64) -> Result<(Vec<u8>, RangeProps), ChunkError> {
        let req = TestRequest::default().insert_header((header::RANGE, range_header)).to_http_request();
        let (stream, props) = service.download_data_request(&req, "file.bin".to_string(), xor_name, offset, size).await?;
        Ok((collect_stream(stream).await, props))
    }

    #[actix_web::test]
    async fn test_download_data_request_single_byte_range() {
        let blob = test_blob(SMALL_FILE_SIZE);
        let xor_name = XorName::from([8u8; 32]);
        let service = encrypted_service(&blob, xor_name).await;

        for (range_header, from) in [("bytes=0-0", 0usize), ("bytes=500-500", 500), ("bytes=999-999", 999)] {
            let (received, props) = download_range(&service, xor_name, range_header, 0, 0).await.unwrap();
            assert_eq!((props.range_from(), props.range_to()), (Some(from as u64), Some(from as u64)), "{}", range_header);
            assert_eq!(props.content_length(), SMALL_FILE_SIZE as u64);
            assert_eq!(received, vec![blob[from]], "{}", range_header);
        }
    }

    #[actix_web::test]
    async fn test_download_data_request_single_byte_range_in_archive() {
        let blob = test_blob(BLOB_SIZE);
        let xor_name = XorName::from([7u8; 32]);
        let service = encrypted_service(&blob, xor_name).await;

        for from in [0usize, 500, FILE_SIZE - 1] {
            let (received, props) = download_range(&service, xor_name, &format!("bytes={}-{}", from, from), FILE_OFFSET as u64, FILE_SIZE as u64).await.unwrap();
            assert_eq!((props.range_from(), props.range_to()), (Some(from as u64), Some(from as u64)));
            assert_eq!(props.content_length(), FILE_SIZE as u64);
            assert_eq!(received, vec![blob[FILE_OFFSET + from]]);
        }
    }

    #[actix_web::test]
    async fn test_download_data_request_suffix_range() {
        let blob = test_blob(SMALL_FILE_SIZE);
        let xor_name = XorName::from([8u8; 32]);
        let service = encrypted_service(&blob, xor_name).await;

        let (received, props) = download_range(&service, xor_name, "bytes=-100", 0, 0).await.unwrap();
        assert_eq!((props.range_from(), props.range_to()), (Some(900), Some(999)));
        assert!(received == blob[900..]);
    }

    #[actix_web::test]
    async fn test_download_data_request_suffix_range_in_archive() {
        let blob = test_blob(BLOB_SIZE);
        let xor_name = XorName::from([7u8; 32]);
        let service = encrypted_service(&blob, xor_name).await;

        let (received, props) = download_range(&service, xor_name, "bytes=-100", FILE_OFFSET as u64, FILE_SIZE as u64).await.unwrap();
        assert_eq!((props.range_from(), props.range_to()), (Some(FILE_SIZE as u64 - 100), Some(FILE_SIZE as u64 - 1)));
        assert!(received == blob[FILE_OFFSET + FILE_SIZE - 100..FILE_OFFSET + FILE_SIZE]);
    }

    #[actix_web::test]
    async fn test_download_data_request_unsatisfiable_range() {
        let blob = test_blob(SMALL_FILE_SIZE);
        let xor_name = XorName::from([8u8; 32]);
        let service = encrypted_service(&blob, xor_name).await;

        let error = download_range(&service, xor_name, "bytes=1000-", 0, 0).await.err().expect("range should not be satisfiable");
        let response = actix_web::ResponseError::error_response(&error);
        assert_eq!(response.status(), actix_http::StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(response.headers().get(header::CONTENT_RANGE).unwrap(), "bytes */1000");
        assert_eq!(response.headers().get(header::ACCEPT_RANGES).unwrap(), "bytes");
    }

    // multi_thread, as resolving a child data map blocks in place
    #[tokio::test(flavor = "multi_thread")]
    async fn test_download_data_request_unknown_size_is_not_unsatisfiable() {
        // a child (shrunk) data map whose chunks are missing, so the stream size can't be found
        let (_, data_map) = chunk_streamer::chunk_encrypter::ChunkEncrypter::new()
            .encrypt(true, test_blob(BLOB_SIZE)).await.expect("encrypt");
        assert!(data_map.is_child());
        let xor_name = XorName::from([9u8; 32]);
        let data_map_chunk = DataChunk::new(xor_name, bytes::Bytes::from(rmp_serde::to_vec(&data_map).unwrap()));
        let mut mock = chunk_client_for(std::sync::Arc::new(std::collections::HashMap::new()));
        mock.expect_chunk_get_internal().returning(move |_| Ok(data_map_chunk.clone()));
        let service = FileService { chunk_caching_client: mock, download_threads: 8 };

        let error = download_range(&service, xor_name, "bytes=0-", 0, 0).await.err().expect("size should be unknown");
        assert!(matches!(error, ChunkError::GetError(GetError::RecordNotFound(_))), "{:?}", error);
        assert_eq!(actix_web::ResponseError::status_code(&error), actix_http::StatusCode::NOT_FOUND);
    }

    #[actix_web::test]
    async fn test_download_data_request_raw_chunk_is_served_in_full() {
        // a chunk that isn't a data map is raw data
        let raw = bytes::Bytes::from_static(b"not a data map");
        let xor_name = XorName::from([9u8; 32]);
        let mut mock = chunk_client_for(std::sync::Arc::new(std::collections::HashMap::new()));
        let raw_chunk = DataChunk::new(xor_name, raw.clone());
        mock.expect_chunk_get_internal().returning(move |_| Ok(raw_chunk.clone()));
        let service = FileService { chunk_caching_client: mock, download_threads: 8 };

        let (bytes, range_props) = download_range(&service, xor_name, "bytes=0-", 0, 0).await.unwrap();

        assert_eq!(bytes, raw.to_vec());
        assert_eq!(range_props.content_length(), raw.len() as u64);
    }
}
