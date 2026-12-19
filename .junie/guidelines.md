### Project Overview
AntTP is an HTTP server for the Autonomi Network, built with Rust and the Actix-web framework. It acts as a gateway/proxy to retrieve and upload data (immutable and mutable) to the Autonomi Network.

### Build and Configuration

```bash
cargo build
```

#### gRPC Support
The project uses `tonic` for gRPC. Ensure `protoc` is available in your environment as `build.rs` invokes `tonic-build`.

### Testing Guidelines

#### Unit Tests
Unit tests are located within the `src` directory, inlined in modules (using `#[cfg(test)]`).
- **Run all unit tests**: `cargo test`
- **Run a specific test**: `cargo test <test_name>`

**Adding a new test example**:
To add a test in a module (e.g., `src/service/my_service.rs`):
```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_my_feature() {
        // test logic here
        assert!(true);
    }
}
```

- Ensure there are no warnings or errors when running `cargo test`
- If a mock must be created, then define it with 'mock!' macro, with '#[derive(Debug)]', and do not attempt to use '#[automock]' on a struct impl.
- If a mock must be used, use `#[double]` macro to to include the mock or real implementation, depending on context (don't use elaborate #[cfg(test)] combinations).

#[double]

#### Integration & Performance Tests
- **Integration tests**: `tests/integration` contains Rust tests for the REST, MCP and gRPC endpoints, run against AntTP started as a library (see `tests/README.md`). When controller endpoints are changed, ensure these tests are updated to reflect. Only store to the cache in these tests (`x-store-type: memory` or `disk`); tests that publish to the network belong in `tests/network`.
- **Performance**: `test/performance` contains k6 scripts (`.js`) for load testing.

### Development Information

#### Code Style
- Follow standard Rust idioms.
- The project uses `actix-web` for the HTTP layer and `tonic` for gRPC.
- Caching is a critical component; see `src/client/caching_client.rs` and the use of `foyer`.
- If a change makes existing disk cache entries wrong or unreadable, bump `CACHE_GENERATION` in `src/client/disk_cache_generation.rs`, so the disk cache is wiped on upgrade. This also deletes data only stored with `x-store-type: disk`, so say so in the PR.
- Many controllers and services use the `Command` pattern for asynchronous operations and updates (see `src/client/command/`).
- REST API endpoints uses utoipa annotations in /src/controller/*_controller.rs files, and are routed in `rest_api_scope` in lib.rs. They are served only on the reserved host `v1.rest.api`, with paths from its root (e.g. `/chunk`). Reserved hosts (`*.api`, `*.anttp`) are defined in src/reserved_host.rs
- MCP API endpoints in /src/tool/*_tool.rs files (and lib.rs), served only on the reserved host `v1.mcp.api`
- gRPC API endpoints in /src/grpc/*_handler.rs files (and lib.rs) and protobuffers in /proto/*.proto

#### Specs
- Every pull request must include a spec file for its issue in `spec/`, named `NNNNN_<issue_title_in_snake_case>.txt` (issue number zero-padded to 5 digits), with the issue body as its content.
- If the implementation differs significantly from the issue, add an `Amendments` section in the same Given/When/Then style (e.g. `spec/00219_*.txt`).
- If an issue takes several pull requests, add the spec in the first and extend its `Amendments` in the later ones.

#### Key Architectural Components
- **CachingClient**: Wraps the Autonomi network client with a caching layer.
- **AccessChecker**: Manages allow/deny lists for addresses.
- **PointerNameResolver (PNR)**: Experimental service for human-readable names on Autonomi.
- **MCP API**: Allows AI agents to interact with the server as an MCP tool.
- **REST API**: Provides a RESTful HTTP interface for interacting with the server, with controllers in *_controller.rs files.
- **gRPC API**: Provides a gRPC interface for interacting with the server using protobuffers.

#### Debugging
- Use `RUST_LOG=debug` to see detailed logs from Actix and internal services.
- Swagger UI is available at `http://swagger.anttp/` when the server is running, through AntTP as the proxy (e.g. `curl -x localhost:18888 http://swagger.anttp/`).
