# Chunks

Chunks are the most basic unit of immutable data on the Autonomi Network. Large files are broken down into multiple chunks (typically up to 1MB each) before being uploaded.

## Data Flow

The following diagram illustrates the flow of creating and retrieving a chunk through AntTP.

### Create Chunk Flow
```mermaid
sequenceDiagram
    participant Client
    participant AntTP
    participant Cache
    participant Autonomi

    Client->>AntTP: POST v1.rest.api/chunk (Data)
    AntTP->>AntTP: Chunk Data
    AntTP->>Autonomi: Store Chunk
    Autonomi-->>AntTP: Chunk Address
    AntTP->>Cache: Cache Chunk
    AntTP-->>Client: Chunk Address
```

### Get Chunk Flow
```mermaid
sequenceDiagram
    participant Client
    participant AntTP
    participant Cache
    participant Autonomi

    Client->>AntTP: GET v1.rest.api/chunk/{address}
    AntTP->>Cache: Check Cache
    alt In Cache
        Cache-->>AntTP: Data
    else Not In Cache
        AntTP->>Autonomi: Retrieve Chunk
        Autonomi-->>AntTP: Data
        AntTP->>Cache: Cache Chunk
    end
    AntTP-->>Client: Data
```

## API Endpoints

### REST API
*   `POST v1.rest.api/chunk`: Upload a JSON-wrapped chunk.
*   `POST v1.rest.api/binary/chunk`: Upload raw binary data to be chunked.
*   `GET v1.rest.api/chunk/{address}`: Retrieve a JSON-wrapped chunk.
*   `GET v1.rest.api/binary/chunk/{address}`: Retrieve raw binary data.

### MCP Tools
*   `create_chunk`: Creates a new chunk on the network.
*   `get_chunk`: Retrieves a chunk by its address.

### gRPC API
*   `PutChunk`: Uploads a chunk.
*   `GetChunk`: Retrieves a chunk.

## Storage Options (`x-store-type`)
When uploading chunks, you can use the `x-store-type` header (`memory`, `disk` or `network`) to control persistence:
*   `network`: (Default) Upload to the Autonomi Network.
*   `disk`: Store only in the local AntTP disk cache. This is not permanent storage: entries can be evicted, and some AntTP upgrades [wipe the cache](../performance.md#disk-cache-wipes-on-upgrade). `507` is returned if the chunk can't be written to disk.
*   `memory`: Store only in the local AntTP memory cache. As above, but resets on restart.

---
[Up](../../README.md) | [Next >>](files.md)
