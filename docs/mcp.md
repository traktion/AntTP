# MCP Tools API [EXPERIMENTAL]

AntTP provides an implementation of the **Model Context Protocol (MCP)**, allowing AI agents (LLMs) to interface directly with the Autonomi Network. Agents can use these tools to create, retrieve, and update both mutable and immutable data.

## Overview

The MCP API exposes the same underlying functionality as the REST and gRPC interfaces, including the caching layer. This allows AI agents to interact with the decentralized network with optimized performance.

## Configuration

To use AntTP as an MCP server, you need to point your MCP-enabled agent (such as Claude Code, Antigravity, or other MCP clients) to the AntTP MCP endpoint.

The MCP endpoint is `http://v1.mcp.api/`. This host only exists inside AntTP, so the MCP client must send its requests through AntTP as an HTTP proxy (by default `http://localhost:18888`). How to set a proxy depends on the client.

MCP is not served on AntTP's own address, so that pages AntTP serves there can't use it as their own origin.

### Example: Antigravity Configuration
In your `mcp_servers.json` (or equivalent configuration):
```json
{
  "mcpServers": {
    "local-anttp": {
      "serverUrl": "http://v1.mcp.api/",
      "headers": {
        "Authorization": "Bearer unknown",
        "Content-Type": "application/json"
      },
      "disabled": false
    }
  }
}
```

![Antigravity MCP Configuration](../resources/antigravity-mcp-servers.png)

## Available Tools

The MCP server provides tools for interacting with various Autonomi data types:
*   **Chunks:** Create and retrieve immutable data chunks.
*   **Files:** Upload and download files.
*   **Pointers:** Create and resolve pointers.
*   **Archives:** Create, update, list and retrieve archives.
*   **PNR:** Resolve human-readable names via the Pointer Name Resolver.

Tools that write return `command_ids`, the IDs of the commands queued to send the write to the network, which `get_command` looks up as soon as the write is accepted, with the same details as the [REST command list](rest.md#what-a-command-is-doing). The list is empty when nothing is sent to the network.

`get_commands` returns a page of commands (100 by default), with the same limits and filters as [REST](rest.md#listing-commands). Filters that take several values are arrays, e.g. `{"state": ["FAILED", "ABORTED"]}`. `get_queues` [lists the queues](rest.md#listing-queues).

`create_signatures`, `verify_signatures` and `get_public_key` sign data and check signatures, as in the [REST API](rest.md#signatures). `verify_signatures` takes the address of an identity document as `public_key` too.

`create_identity`, `rotate_identity`, `resolve_identity` and `get_app_identity` manage [identity documents](data_types/identity.md).

For more information on the Model Context Protocol, visit [modelcontextprotocol.io](https://modelcontextprotocol.io/).

### Identity Filter
`get_archive`, `list_archive`, `get_pnr_zone` and `get_pnr_record` take an optional `identity_filter`: `known`, `not-blocked` (the default) or `all`. Signed content that it leaves out is refused with an error that says why (see [Identity Filter](rest.md#identity-filter)).

### Archive Tools
- `create_archive`: Creates a new archive.
- `update_archive`: Adds files to an existing archive.
- `truncate_archive`: Removes a file or directory from an archive.
- `get_archive`: Gets a file from an archive.
- `list_archive`: Lists files and directories in an archive.
- `push_archive`: Pushes a staged archive to the network.

`create_archive` and `update_archive` accept a `files` map (filename to base64 content) and an optional `path` (directory for all files in the archive).
---
[<< Previous](grpc.md) | [Up](../README.md) | [Next >>](admin.md)
