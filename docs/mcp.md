# MCP Tools API [EXPERIMENTAL]

AntTP provides an implementation of the **Model Context Protocol (MCP)**, allowing AI agents (LLMs) to interface directly with the Autonomi Network. Agents can use these tools to create, retrieve, and update both mutable and immutable data.

## Overview

The MCP API exposes the same underlying functionality as the REST and gRPC interfaces, including the caching layer. This allows AI agents to interact with the decentralized network with optimized performance.

## Configuration

To use AntTP as an MCP server, you need to point your MCP-enabled agent (such as Claude Code, Antigravity, or other MCP clients) to the AntTP MCP endpoint.

By default, the MCP endpoint is: `http://localhost:18888/mcp-0`

### Example: Antigravity Configuration
In your `mcp_servers.json` (or equivalent configuration):
```json
{
  "mcpServers": {
    "local-anttp": {
      "serverUrl": "http://localhost:18888/mcp-0",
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

For more information on the Model Context Protocol, visit [modelcontextprotocol.io](https://modelcontextprotocol.io/).

### Archive Tools
- `create_archive`: Creates a new archive.
- `update_archive`: Adds files to an existing archive.
- `truncate_archive`: Removes a file or directory from an archive.
- `get_archive`: Gets a file from an archive.
- `list_archive`: Lists files and directories in an archive.
- `push_archive`: Pushes a staged archive to the network.

`create_archive` and `update_archive` accept a `files` map (filename to base64 content) and an optional `path` (directory for all files in the archive).

### Command Tools
Network writes [wait for a batch to fill](rest.md#waiting-for-a-full-batch), for up to 5 minutes by default.
- `get_commands`: Lists network writes and their states.
- `flush_commands`: Sends those that are waiting now.
- `clear_commands`: Drops those that have not started, for good.

---
[<< Previous](grpc.md) | [Up](../README.md) | [Next >>](roadmap.md)
