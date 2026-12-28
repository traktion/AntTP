//! Integration tests of the REST, MCP and gRPC endpoints: data is only stored in the local cache (memory or disk), so no
//! wallet is needed and no tokens are spent. Run with `cargo test --test integration`.
#[path = "../common/mod.rs"]
mod common;

mod admin;
mod archive;
mod chunk;
mod command;
mod cors;
mod crypto;
mod file;
mod grpc;
mod identity;
mod mcp;
mod permissions;
mod pnr;
mod pointer;
mod public_data;
mod resolver;
mod reserved_host;

use common::{Api, ServerOptions, TestServer};

pub fn server() -> &'static TestServer {
    common::server(|| ServerOptions {
        name: "integration",
        extra_args: vec!["--cors-allowed-origins".into(), cors::LISTED_ORIGIN.into()],
    })
}

/// Client that only stores to the in-memory cache.
pub fn api() -> Api {
    Api::new(server(), "memory")
}

/// Client that only stores to the on-disk cache.
pub fn disk_api() -> Api {
    Api::new(server(), "disk")
}
