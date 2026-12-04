//! Free HTTP integration tests: data is only stored in the local cache (memory or disk), so no
//! wallet is needed and no tokens are spent. Run with `cargo test --test http`.
#[path = "../common/mod.rs"]
mod common;

mod archive;
mod chunk;
mod command;
mod crypto;
mod file;
mod pnr;
mod pointer;
mod public_data;
mod resolver;

use common::{Api, ServerOptions, TestServer};

pub fn server() -> &'static TestServer {
    common::server(|| ServerOptions { name: "http", extra_args: vec![] })
}

/// Client that only stores to the in-memory cache.
pub fn api() -> Api {
    Api::new(server(), "memory")
}

/// Client that only stores to the on-disk cache.
pub fn disk_api() -> Api {
    Api::new(server(), "disk")
}
