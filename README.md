# AntTP

AntTP is an HTTP gateway and proxy for the [Autonomi Network](https://autonomi.com/). It allows users to browse decentralized data using traditional web browsers and enables developers to integrate with Autonomi via familiar REST, gRPC, and MCP interfaces.

__IMPORTANT: AntTP has been ported to Autonomi 2.0 and mutable types are not currently supported! Only file and chunk operations are currently available.__

## Quick Links

*   **[Background & Overview](docs/background.md)** - What is AntTP and how it works.
*   **[Build & Run](docs/build_run.md)** - How to compile and start the server.
*   **[Configuration](docs/configuration.md)** - CLI arguments and browser proxy setup.
*   **[Performance & Caching](docs/performance.md)** - How caching works, tuning, and benchmark results.
*   **[Roadmap](docs/roadmap.md)** - Current status and future plans.

## User Guides

*   **[Archives](docs/archive.md)** - Hosting collections of files.
*   **[Web App Customisation](docs/web_app.md)** - Routing for SPAs (Angular, React, etc.).
*   **[Publish Your Website](docs/publish_website.md)** - How to get your site onto Autonomi.
*   **[Pointer Name Resolver (PNR)](docs/pnr.md)** - Human-readable names on Autonomi.

## Developer Resources

*   **[REST API & Swagger UI](docs/rest.md)** - Interactive API documentation.
*   **[gRPC API](docs/grpc.md)** - High-performance service interface.
*   **[MCP Tools API](docs/mcp.md)** - Interface for AI agents.
*   **[Admin API](docs/admin.md)** - Private API to choose which apps may write, and to keep your contacts.
*   **[Data Types](docs/data_types/)** - Detailed technical documentation for network data types.
    *   [Chunks](docs/data_types/chunks.md)
    *   [Files](docs/data_types/files.md)
    *   [Pointers](docs/data_types/pointers.md)
    *   [Archives](docs/data_types/archives.md)
    *   [PNR](docs/data_types/pnr.md)
    *   [Identity Documents](docs/data_types/identity.md)

## Testing

*   [Integration Testing](tests/README.md) - Rust tests for the REST, MCP and gRPC endpoints, run against AntTP started as a library (`cargo test --test integration`).
*   [Performance Testing](test/performance/README.md) - k6 scripts for load testing.
*   [Performance & Caching](docs/performance.md) - Cache benchmark results and how they were measured.

## License

AntTP is dual-licensed under either of

* Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or http://www.apache.org/licenses/LICENSE-2.0)
* MIT license ([LICENSE-MIT](LICENSE-MIT) or http://opensource.org/licenses/MIT)

at your option.

## Contributing

We welcome contributions! Please see the [Roadmap](docs/roadmap.md) for areas where you can help.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.

---
*AntTP was formerly known as `sn_httpd`.*
