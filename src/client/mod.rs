#![cfg_attr(test, warn(unused_imports, unused_variables, dead_code))]
const ARCHIVE_CACHE_KEY: &'static str = "ar";
const POINTER_CACHE_KEY: &'static str = "pg";
const ARCHIVE_INDEX_CACHE_KEY: &'static str = "tar";

pub mod caching_client;
pub mod cache_item;
pub mod client_harness;
pub mod write_queue;
pub mod chunk_caching_client;
pub mod pointer_caching_client;
pub mod archive_caching_client;
pub mod public_data_caching_client;
pub mod command;
pub mod streaming_client;
pub mod limited_stream;
pub mod hybrid_cache_ext;
pub mod stored_chunks;
pub mod disk_cache_generation;
pub mod task_group;

pub use caching_client::{CachingClient, MockCachingClient};

/// Something written, with the IDs of the commands queued to send it to the network. There are
/// none when it is only kept locally (memory or disk).
#[derive(Clone, Debug, PartialEq)]
pub struct Written<T> {
    pub value: T,
    pub command_ids: Vec<u128>,
}

impl<T> Written<T> {
    pub fn new(value: T, command_id: Option<u128>) -> Self {
        Self { value, command_ids: command_id.into_iter().collect() }
    }
}
pub use chunk_caching_client::{ChunkCachingClient, MockChunkCachingClient};
pub use pointer_caching_client::{PointerCachingClient, MockPointerCachingClient};
pub use archive_caching_client::{ArchiveCachingClient, MockArchiveCachingClient};
pub use public_data_caching_client::{PublicDataCachingClient, MockPublicDataCachingClient};
pub use streaming_client::{StreamingClient, MockStreamingClient};
