use ant_core::data::{DataChunk, XorName};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use bytes::Bytes;
use hex::{FromHex, ToHex};
use log::{info, warn};
use mockall_double::double;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
#[double]
use crate::client::ChunkCachingClient;
use crate::error::{CreateError, GetError};
use crate::error::chunk_error::ChunkError;
use crate::controller::StoreType;
#[double]
use crate::service::resolver_service::ResolverService;

#[derive(Serialize, Deserialize, ToSchema, Clone, Debug)]
pub struct Chunk {
    pub content: Option<String>,
    #[schema(read_only)]
    pub address: Option<String>,
    /// IDs of the commands queued to send this write to the network, to follow it with `GET /commands`.
    /// Empty when nothing is sent to the network, and not set when reading.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    #[schema(read_only)]
    pub command_ids: Option<Vec<String>>,
}

impl Chunk {
    pub fn new(content: Option<String>, address: Option<String>) -> Self {
        Chunk { content, address, command_ids: None }
    }

    /// Adds the IDs of the commands queued to write it.
    pub fn with_command_ids(mut self, command_ids: &[u128]) -> Self {
        self.command_ids = Some(crate::service::command_ids(command_ids));
        self
    }
}

pub struct ChunkService {
    chunk_caching_client: ChunkCachingClient,
    resolver_service: ResolverService,
}

impl ChunkService {

    pub fn new(chunk_caching_client: ChunkCachingClient, resolver_service: ResolverService) -> Self {
        ChunkService { chunk_caching_client, resolver_service }
    }

    pub async fn create_chunk_binary(&self, bytes: Bytes, store_type: StoreType) -> Result<Chunk, ChunkError> {
        let chunk_data = DataChunk::from_content(bytes);
        self.create_chunk_raw(chunk_data, store_type).await
    }

    pub async fn create_chunk(&self, chunk: Chunk, store_type: StoreType) -> Result<Chunk, ChunkError> {
        let content = match chunk.content.clone() {
            Some(content) => content,
            None => return Err(ChunkError::CreateError(CreateError::InvalidData("Empty chunk payload".to_string())))
        };
        let decoded_content = BASE64_STANDARD.decode(content).unwrap_or_else(|_| Vec::new());
        let chunk_data = DataChunk::from_content(Bytes::from(decoded_content.clone()));

        self.create_chunk_raw(chunk_data, store_type).await
    }

    pub async fn create_chunk_raw(&self, chunk: DataChunk, store_type: StoreType) -> Result<Chunk, ChunkError> {
        info!("Create chunk at address [{}]", hex::encode(chunk.address));
        let written = self.chunk_caching_client.chunk_put(&chunk, store_type).await?;
        info!("Queued command to create chunk at [{}]", hex::encode(written.value));
        Ok(Chunk::new(None, Some(written.value.encode_hex())).with_command_ids(&written.command_ids))
    }

    pub async fn get_chunk_binary(&self, address: String) -> Result<DataChunk, ChunkError> {
        let resolved_address = self.resolver_service.resolve_name(&address).await.unwrap_or(address);
        match XorName::from_hex(resolved_address.as_str()) {
            Ok(chunk_address) => match self.chunk_caching_client.chunk_get_internal(&chunk_address).await {
                Ok(chunk) => {
                    info!("Retrieved chunk at address [{}]", resolved_address);
                    Ok(chunk)
                }
                Err(e) => {
                    warn!("Failed to retrieve chunk at address [{}]: [{:?}]", resolved_address, e);
                    Err(ChunkError::GetError(GetError::RecordNotFound(e.to_string())))
                }
            },
            Err(e) => Err(ChunkError::GetError(GetError::BadAddress(e.to_string())))
        }
    }

    pub async fn get_chunk(&self, address: String) -> Result<Chunk, ChunkError> {
        let resolved_address = self.resolver_service.resolve_name(&address).await.unwrap_or(address);
        match XorName::from_hex(resolved_address.as_str()) {
            Ok(chunk_address) => match self.chunk_caching_client.chunk_get_internal(&chunk_address).await {
                Ok(chunk) => {
                    info!("Retrieved chunk at address [{}]", resolved_address);
                    Ok(Chunk::new(Some(BASE64_STANDARD.encode(chunk.content)), Some(resolved_address)))
                }
                Err(e) => {
                    warn!("Failed to retrieve chunk at address [{}]: [{:?}]", resolved_address, e);
                    Err(ChunkError::GetError(GetError::RecordNotFound(e.to_string())))
                }
            },
            Err(e) => Err(ChunkError::GetError(GetError::BadAddress(e.to_string()))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mockall::predicate::*;
    use crate::client::MockChunkCachingClient;
    use crate::client::Written;
    use crate::service::resolver_service::MockResolverService;

    fn create_test_service(mock_client: MockChunkCachingClient, mock_resolver: MockResolverService) -> ChunkService {
        ChunkService::new(mock_client, mock_resolver)
    }

    #[tokio::test]
    async fn test_create_chunk_binary_success() {
        let mut mock_client = MockChunkCachingClient::default();
        let mock_resolver = MockResolverService::default();
        let bytes = Bytes::from("test content");
        let store_type = StoreType::Network;

        mock_client
            .expect_chunk_put()
            .with(always(), eq(store_type.clone()))
            .times(1)
            .returning(|_, _| Ok(Written::new(XorName::from_hex("0000000000000000000000000000000000000000000000000000000000000000").unwrap(), Some(5))));

        let service = create_test_service(mock_client, mock_resolver);
        let result = service.create_chunk_binary(bytes, store_type).await;

        assert!(result.is_ok());
        let chunk = result.unwrap();
        assert_eq!(chunk.address, Some("0000000000000000000000000000000000000000000000000000000000000000".to_string()));
        assert_eq!(chunk.command_ids, Some(vec!["5".to_string()]));
    }

    #[tokio::test]
    async fn test_create_chunk_success() {
        let mut mock_client = MockChunkCachingClient::default();
        let mock_resolver = MockResolverService::default();
        let content = BASE64_STANDARD.encode("test content");
        let chunk_input = Chunk::new(Some(content), None);
        let store_type = StoreType::Network;

        mock_client
            .expect_chunk_put()
            .with(always(), eq(store_type.clone()))
            .times(1)
            .returning(|_, _| Ok(Written::new(XorName::from_hex("0000000000000000000000000000000000000000000000000000000000000000").unwrap(), Some(5))));

        let service = create_test_service(mock_client, mock_resolver);
        let result = service.create_chunk(chunk_input, store_type).await;

        assert!(result.is_ok());
        let chunk = result.unwrap();
        assert_eq!(chunk.address, Some("0000000000000000000000000000000000000000000000000000000000000000".to_string()));
        assert_eq!(chunk.command_ids, Some(vec!["5".to_string()]));
    }

    #[tokio::test]
    async fn test_create_chunk_empty_payload_error() {
        let mock_client = MockChunkCachingClient::default();
        let mock_resolver = MockResolverService::default();
        let chunk_input = Chunk::new(None, None);
        let store_type = StoreType::Network;

        let service = create_test_service(mock_client, mock_resolver);
        let result = service.create_chunk(chunk_input, store_type).await;

        assert!(result.is_err());
        match result.unwrap_err() {
            ChunkError::CreateError(CreateError::InvalidData(msg)) => assert_eq!(msg, "Empty chunk payload"),
            _ => panic!("Expected InvalidData error"),
        }
    }

    #[tokio::test]
    async fn test_get_chunk_binary_success() {
        let mut mock_client = MockChunkCachingClient::default();
        let mut mock_resolver = MockResolverService::default();
        let address_hex = "0000000000000000000000000000000000000000000000000000000000000000";
        let chunk_address = XorName::from_hex(address_hex).unwrap();
        let expected_bytes = Bytes::from("test content");

        mock_resolver
            .expect_resolve_name()
            .with(eq(address_hex.to_string()))
            .times(1)
            .returning(|_| None);

        mock_client
            .expect_chunk_get_internal()
            .with(eq(chunk_address))
            .times(1)
            .returning(move |_| Ok(DataChunk::from_content(expected_bytes.clone())));

        let service = create_test_service(mock_client, mock_resolver);
        let result = service.get_chunk_binary(address_hex.to_string()).await;

        assert!(result.is_ok());
        assert_eq!(result.unwrap().content, Bytes::from("test content"));
    }

    #[tokio::test]
    async fn test_get_chunk_binary_resolved_success() {
        let mut mock_client = MockChunkCachingClient::default();
        let mut mock_resolver = MockResolverService::default();
        let name = "test.name";
        let address_hex = "0000000000000000000000000000000000000000000000000000000000000000";
        let chunk_address = XorName::from_hex(address_hex).unwrap();
        let expected_bytes = Bytes::from("test content");

        mock_resolver
            .expect_resolve_name()
            .with(eq(name.to_string()))
            .times(1)
            .returning(move |_| Some(address_hex.to_string()));

        mock_client
            .expect_chunk_get_internal()
            .with(eq(chunk_address))
            .times(1)
            .returning(move |_| Ok(DataChunk::from_content(expected_bytes.clone())));

        let service = create_test_service(mock_client, mock_resolver);
        let result = service.get_chunk_binary(name.to_string()).await;

        assert!(result.is_ok());
        assert_eq!(result.unwrap().content, Bytes::from("test content"));
    }

    #[tokio::test]
    async fn test_get_chunk_binary_not_found_error() {
        let mut mock_client = MockChunkCachingClient::default();
        let mut mock_resolver = MockResolverService::default();
        let address_hex = "0000000000000000000000000000000000000000000000000000000000000000";
        let chunk_address = XorName::from_hex(address_hex).unwrap();

        mock_resolver
            .expect_resolve_name()
            .with(eq(address_hex.to_string()))
            .times(1)
            .returning(|_| None);

        mock_client
            .expect_chunk_get_internal()
            .with(eq(chunk_address))
            .times(1)
            .returning(|_| Err(ChunkError::GetError(GetError::RecordNotFound("Not found".to_string()))));

        let service = create_test_service(mock_client, mock_resolver);
        let result = service.get_chunk_binary(address_hex.to_string()).await;

        assert!(result.is_err());
        match result.unwrap_err() {
            ChunkError::GetError(GetError::RecordNotFound(_)) => (),
            _ => panic!("Expected RecordNotFound error"),
        }
    }

    #[tokio::test]
    async fn test_get_chunk_success() {
        let mut mock_client = MockChunkCachingClient::default();
        let mut mock_resolver = MockResolverService::default();
        let address_hex = "0000000000000000000000000000000000000000000000000000000000000000";
        let chunk_address = XorName::from_hex(address_hex).unwrap();
        let expected_bytes = Bytes::from("test content");

        mock_resolver
            .expect_resolve_name()
            .with(eq(address_hex.to_string()))
            .times(1)
            .returning(|_| None);

        mock_client
            .expect_chunk_get_internal()
            .with(eq(chunk_address))
            .times(1)
            .returning(move |_| Ok(DataChunk::from_content(expected_bytes.clone())));

        let service = create_test_service(mock_client, mock_resolver);
        let result = service.get_chunk(address_hex.to_string()).await;

        assert!(result.is_ok());
        let chunk = result.unwrap();
        assert_eq!(chunk.content, Some(BASE64_STANDARD.encode("test content")));
        assert_eq!(chunk.address, Some(address_hex.to_string()));
    }

    #[tokio::test]
    async fn test_get_chunk_resolved_success() {
        let mut mock_client = MockChunkCachingClient::default();
        let mut mock_resolver = MockResolverService::default();
        let name = "test.name";
        let address_hex = "0000000000000000000000000000000000000000000000000000000000000000";
        let chunk_address = XorName::from_hex(address_hex).unwrap();
        let expected_bytes = Bytes::from("test content");

        mock_resolver
            .expect_resolve_name()
            .with(eq(name.to_string()))
            .times(1)
            .returning(move |_| Some(address_hex.to_string()));

        mock_client
            .expect_chunk_get_internal()
            .with(eq(chunk_address))
            .times(1)
            .returning(move |_| Ok(DataChunk::from_content(expected_bytes.clone())));

        let service = create_test_service(mock_client, mock_resolver);
        let result = service.get_chunk(name.to_string()).await;

        assert!(result.is_ok());
        let chunk = result.unwrap();
        assert_eq!(chunk.content, Some(BASE64_STANDARD.encode("test content")));
        assert_eq!(chunk.address, Some(address_hex.to_string()));
    }

    #[tokio::test]
    async fn test_get_chunk_bad_address_error() {
        let mock_client = MockChunkCachingClient::default();
        let mut mock_resolver = MockResolverService::default();
        let address_hex = "invalid_address";

        mock_resolver
            .expect_resolve_name()
            .with(eq(address_hex.to_string()))
            .times(1)
            .returning(|_| None);

        let service = create_test_service(mock_client, mock_resolver);
        let result = service.get_chunk(address_hex.to_string()).await;

        assert!(result.is_err());
        match result.unwrap_err() {
            ChunkError::GetError(GetError::BadAddress(_)) => (),
            _ => panic!("Expected BadAddress error"),
        }
    }

    #[test]
    fn test_command_ids_are_only_returned_by_writes() {
        // reads have none
        let read = serde_json::to_value(Chunk::new(None, Some("ab".to_string()))).unwrap();
        assert!(read.get("command_ids").is_none());
        // writes kept locally have an empty list
        let local = serde_json::to_value(Chunk::new(None, Some("ab".to_string())).with_command_ids(&[])).unwrap();
        assert_eq!(local["command_ids"], serde_json::json!([]));
        // IDs are strings, as they do not fit in a JavaScript number
        let queued = serde_json::to_value(Chunk::new(None, Some("ab".to_string())).with_command_ids(&[u128::MAX])).unwrap();
        assert_eq!(queued["command_ids"], serde_json::json!([u128::MAX.to_string()]));
        // clients cannot send them
        let request: Chunk = serde_json::from_str(r#"{"content": "YQ==", "command_ids": ["1"]}"#).unwrap();
        assert_eq!(request.command_ids, None);
    }
}
