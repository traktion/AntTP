# gRPC API

AntTP provides a high-performance gRPC interface for interacting with the Autonomi Network. This interface is ideal for service-to-service communication and applications requiring low-latency data operations.

## Service Definition

The gRPC API is defined using Protocol Buffers. You can find the `.proto` files in the `proto/` directory of the repository.

By default, the gRPC server listens on `127.0.0.1:18887`, so only your own computer can connect. This can be configured using the `--grpc-listen-address` argument. See [Access from Other Computers](configuration.md#access-from-other-computers) before you change it.

## Supported Operations

The gRPC API supports CRUD operations for all primary Autonomi data types:

*   **Pointers:** Create, retrieve, and update pointers.
*   **Chunks:** Upload and download data chunks.
*   **Files:** Handle file uploads and downloads.
*   **Archives:** Create, update, list and retrieve archives.
*   **Pointer Name Resolver (PNR):** Resolve human-readable names to network addresses.

## Usage

To use the gRPC API, you can generate client libraries in your preferred language using the provided `.proto` files.

For Rust developers, AntTP uses `tonic` for its gRPC implementation.

### Following writes
Write responses carry `command_ids`, the IDs of the commands queued to send the write to the network, as in the [REST API](rest.md#async-operations). They can be looked up with `CommandService.GetCommand` (`proto/command.proto`) as soon as the write is accepted, with the same details as the [REST command list](rest.md#what-a-command-is-doing). The list is empty when nothing is sent to the network.

`GetCommands` returns a page of commands, with the same limits and filters as [REST](rest.md#listing-commands), and `GetQueues` [lists the queues](rest.md#listing-queues). A filter for an unspecified value returns `INVALID_ARGUMENT`.

### Signatures
`CryptoService` (`proto/crypto.proto`) provides `Sign`, `Verify` and `GetPublicKey`, as in the [REST API](rest.md#signatures). `GetPublicKey` returns `NOT_FOUND` if no app private seed is configured. `Verify` takes the address of an identity document as `public_key` too, and then returns `pending`, `key_status`, `identity` and `head` with each item.

`IdentityService` (`proto/identity.proto`) provides `CreateIdentity`, `RotateIdentity`, `ResolveIdentity` and `GetAppIdentity`, as in [Identity Documents](data_types/identity.md).

### Identity Filter
`GetArchive`, `ListArchive`, `GetPnr` and `GetPnrRecord` take an optional `identity_filter`: `known`, `not-blocked` (the default) or `all`. Signed content that it leaves out is refused with `PERMISSION_DENIED` (see [Identity Filter](rest.md#identity-filter)).

### Disabling gRPC
If you do not require gRPC functionality, it can be disabled using the `--grpc-disabled` flag when starting AntTP.

### Archive
`ArchiveService` (`proto/archive.proto`) provides `CreateArchive`, `UpdateArchive`, `TruncateArchive`, `GetArchive`, `ListArchive` and `PushArchive`. Files are sent as `File` messages:
- `name`: Filename.
- `content`: File bytes.

Create and update requests take an optional `path`, which places all files under that directory in the archive.
---
[<< Previous](rest.md) | [Up](../README.md) | [Next >>](mcp.md)
