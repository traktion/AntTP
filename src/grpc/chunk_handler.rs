use tonic::{Request, Response, Status};
use actix_web::web::Data;
use crate::service::chunk_service::{Chunk as ServiceChunk, ChunkService};
use crate::controller::StoreType;
use bytes::Bytes;

pub mod chunk_proto {
    tonic::include_proto!("chunk");
}

use chunk_proto::chunk_service_server::ChunkService as ChunkServiceTrait;
pub use chunk_proto::chunk_service_server::ChunkServiceServer;
use chunk_proto::{Chunk, ChunkResponse, CreateChunkRequest, CreateChunkBinaryRequest, GetChunkRequest, GetChunkBinaryResponse};
use crate::error::chunk_error::ChunkError;

pub struct ChunkHandler {
    chunk_service: Data<ChunkService>
}

impl ChunkHandler {
    pub fn new(chunk_service: Data<ChunkService>) -> Self {
        Self { chunk_service }
    }
}

impl From<Chunk> for ServiceChunk {
    fn from(c: Chunk) -> Self {
        // command IDs are only returned
        ServiceChunk::new(c.content, c.address)
    }
}

impl From<ServiceChunk> for Chunk {
    fn from(c: ServiceChunk) -> Self {
        Chunk {
            content: c.content,
            address: c.address,
            command_ids: c.command_ids.unwrap_or_default(),
        }
    }
}

impl From<ChunkError> for Status {
    fn from(chunk_error: ChunkError) -> Self {
        super::status_of(&chunk_error)
    }
}

#[tonic::async_trait]
impl ChunkServiceTrait for ChunkHandler {
    async fn create_chunk(
        &self,
        request: Request<CreateChunkRequest>,
    ) -> Result<Response<ChunkResponse>, Status> {
        let req = request.into_inner();
        let chunk = req.chunk.ok_or_else(|| Status::invalid_argument("Chunk is required"))?;

        let result = self.chunk_service.create_chunk(
            ServiceChunk::from(chunk),
            StoreType::from(req.store_type.unwrap_or_default()),
        ).await?;

        Ok(Response::new(ChunkResponse {
            chunk: Some(Chunk::from(result)),
        }))
    }

    async fn create_chunk_binary(
        &self,
        request: Request<CreateChunkBinaryRequest>,
    ) -> Result<Response<ChunkResponse>, Status> {
        let req = request.into_inner();
        
        let result = self.chunk_service.create_chunk_binary(
            Bytes::from(req.data),
            StoreType::from(req.store_type.unwrap_or_default()),
        ).await?;

        Ok(Response::new(ChunkResponse {
            chunk: Some(Chunk::from(result)),
        }))
    }

    async fn get_chunk(
        &self,
        request: Request<GetChunkRequest>,
    ) -> Result<Response<ChunkResponse>, Status> {
        let req = request.into_inner();
        let result = self.chunk_service.get_chunk(req.address).await?;

        Ok(Response::new(ChunkResponse {
            chunk: Some(Chunk::from(result)),
        }))
    }

    async fn get_chunk_binary(
        &self,
        request: Request<GetChunkRequest>,
    ) -> Result<Response<GetChunkBinaryResponse>, Status> {
        let req = request.into_inner();
        let result = self.chunk_service.get_chunk_binary(req.address).await?;

        Ok(Response::new(GetChunkBinaryResponse {
            data: result.content.to_vec(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_from_chunk() {
        let proto_chunk = Chunk {
            content: Some("test content".to_string()),
            address: Some("0x123".to_string()),
            command_ids: vec!["1".to_string()],
        };
        let service_chunk = ServiceChunk::from(proto_chunk.clone());
        assert_eq!(service_chunk.content, proto_chunk.content);
        assert_eq!(service_chunk.address, proto_chunk.address);
        assert_eq!(service_chunk.command_ids, None);
    }

    #[test]
    fn test_from_service_chunk() {
        let service_chunk = ServiceChunk::new(Some("test content".to_string()), Some("0x123".to_string()))
            .with_command_ids(&[7]);
        let proto_chunk = Chunk::from(service_chunk.clone());
        assert_eq!(proto_chunk.content, service_chunk.content);
        assert_eq!(proto_chunk.address, service_chunk.address);
        assert_eq!(proto_chunk.command_ids, vec!["7".to_string()]);
    }
}
