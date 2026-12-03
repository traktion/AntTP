#![cfg_attr(test, warn(unused_imports, unused_variables, dead_code))]
const ARCHIVE_CACHE_KEY: &'static str = "ar";
const POINTER_CACHE_KEY: &'static str = "pg";
/*const PUBLIC_ARCHIVE_CACHE_KEY: &'static str = "pa";*/
const TARCHIVE_CACHE_KEY: &'static str = "tar";

pub mod caching_client;
pub mod cache_item;
pub mod client_harness;
pub mod chunk_caching_client;
pub mod pointer_caching_client;
pub mod public_archive_caching_client;
pub mod tarchive_caching_client;
pub mod archive_caching_client;
pub mod public_data_caching_client;
pub mod command;
pub mod streaming_client;

pub use caching_client::{CachingClient, MockCachingClient};
pub use chunk_caching_client::{ChunkCachingClient, MockChunkCachingClient};
pub use pointer_caching_client::{PointerCachingClient, MockPointerCachingClient};
/*pub use public_archive_caching_client::{PublicArchiveCachingClient, MockPublicArchiveCachingClient};*/
pub use tarchive_caching_client::{TArchiveCachingClient, MockTArchiveCachingClient};
pub use archive_caching_client::{ArchiveCachingClient, MockArchiveCachingClient};
pub use public_data_caching_client::{PublicDataCachingClient, MockPublicDataCachingClient};
pub use streaming_client::{StreamingClient, MockStreamingClient};
