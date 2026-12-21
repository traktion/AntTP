# Pointer Name Resolver (PNR)

The Pointer Name Resolver (PNR) provides human-readable name resolution on the Autonomi Network by utilizing pointer chains. See [PNR](../pnr.md) for an overview.

## Data Flow

### Register Name Flow (Mutable Zone)
Registering a name stores the zone as a chunk, creates a personal pointer to it, then transfers the public resolver pointer for the name to the personal pointer. The public pointer is final, so it can never change again.

```mermaid
sequenceDiagram
    participant Client
    participant AntTP
    participant Autonomi

    Client->>AntTP: POST v1.rest.api/pnr/mutable
    AntTP->>AntTP: Check name is not registered
    AntTP->>Autonomi: Create Chunk (PNR Zone)
    AntTP->>Autonomi: Create Personal Pointer (Personal Key) ⇒ Zone
    AntTP->>Autonomi: Transfer Public Pointer (Resolver Seed, final) ⇒ Personal Pointer
    AntTP-->>Client: PNR Zone Info
```

An immutable zone (`POST v1.rest.api/pnr/immutable`) skips the personal pointer: the public pointer is frozen directly on the zone chunk.

With `x-data-seed: personal`, there is no public pointer: the personal pointer leads to the zone, and is final if the zone is immutable. With a custom seed, the public pointer is derived from that seed rather than the resolver seed.

A mutable name is refused if you already have a personal pointer with that name, see [PNR](../pnr.md#one-personal-pointer-for-a-name).

### Update Zone Flow
Updating a mutable zone stores the new zone as a chunk and updates the personal pointer to it. Only the owner of the personal pointer can do this; immutable zones cannot be updated.

```mermaid
sequenceDiagram
    participant Client
    participant AntTP
    participant Autonomi

    Client->>AntTP: PUT/PATCH v1.rest.api/pnr/{name}
    AntTP->>Autonomi: Follow Public Pointer ⇒ Personal Pointer
    AntTP->>Autonomi: Create Chunk (PNR Zone)
    AntTP->>Autonomi: Update Personal Pointer ⇒ Zone
    AntTP-->>Client: PNR Zone Info
```

### Resolve Name Flow
When a name is encountered (e.g., in a browser URL), AntTP always uses the public namespace of `--resolver-seed`. It follows the pointer chain to the zone and looks up the record for the sub-name.

```mermaid
sequenceDiagram
    participant Client
    participant AntTP
    participant Cache
    participant Autonomi

    Client->>AntTP: GET http://[SUB.]NAME/
    AntTP->>AntTP: Derive Public Pointer Address (Resolver Seed + Name)
    AntTP->>Cache: Check Pointer Cache
    alt Cache Miss
        AntTP->>Autonomi: Follow Pointer Chain to Zone
        AntTP->>Cache: Cache Pointers (record TTL)
    end
    AntTP->>AntTP: Look Up Record for Sub-name
    alt A Record
        AntTP->>AntTP: Serve Archive/File at Record Address
    else TXT Record
        AntTP->>AntTP: Serve Text of Record
    else ID Record (immutable zone only)
        AntTP->>Autonomi: Follow Identity Chain from D0 to Head
        AntTP->>AntTP: Serve Head Document as JSON
    end
    AntTP-->>Client: Content
```

## API Endpoints

### REST API
*   `POST v1.rest.api/pnr/mutable`: Register a name with a mutable zone.
*   `POST v1.rest.api/pnr/immutable`: Register a name with an immutable zone.
*   `PUT v1.rest.api/pnr/{name}`: Replace the records of a mutable zone.
*   `PATCH v1.rest.api/pnr/{name}`: Add or replace records in a mutable zone.
*   `PUT v1.rest.api/pnr/{name}/{record}`: Add or replace a single record in a mutable zone.
*   `GET v1.rest.api/pnr/{name}`: Retrieve the zone for a name.
*   `GET v1.rest.api/pnr/{name}/{record}`: Retrieve a single record of a zone. An `ID` record has its `identity` too, resolved to the head of its chain. `x-store-type: memory` or `disk` only looks up its pointers in the local cache.

A record is of the type `A`, with an `address`, `TXT`, with a `text` that is stored in the zone, or `ID`, with the `address` of the first document of an identity, which only immutable zones can have. See [Records and Sub-names](../pnr.md#records-and-sub-names) and [ID Records](../pnr.md#id-records). The record of the bare name has an empty key, so it can't be used in a path: get or update the zone instead, or use gRPC or MCP.

All write endpoints accept the `x-store-type` header (`memory`, `disk` or `network`).

All endpoints accept the `x-data-seed` header, which chooses the namespace of the name: `resolver` (default), `personal` or a custom seed. Use `data_seed` in gRPC and MCP requests. See [Namespaces](../pnr.md#namespaces).

`resolver_address` is the pointer that the name leads to first, and `personal_address` is the pointer that its owner updates, which isn't set for an immutable zone. They are the same for a mutable `personal` zone.

### MCP Tools
*   `create_pnr_zone`: Registers a name with a mutable zone and a default record.
*   `update_pnr_zone`: Replaces the default record of a zone.
*   `create_immutable_pnr_zone`: Registers a name with an immutable zone and any records, including `ID` records.
*   `update_pnr_record`: Adds or replaces a record in a zone.
*   `get_pnr_zone`: Retrieves the zone for a name.
*   `get_pnr_record`: Retrieves a single record of a zone, with the `identity` of an `ID` record.

### gRPC API
*   `CreatePnr`: Register a name (mutable, or immutable with `is_immutable`).
*   `UpdatePnr`: Replace the records of a mutable zone.
*   `UpdatePnrRecord`: Add or replace a record in a mutable zone.
*   `GetPnr`: Retrieve the zone for a name.
*   `GetPnrRecord`: Retrieve a single record of a zone, with the `identity` of an `ID` record.

## Ownership and Chains
PNR names can be transferred between owners. Each transfer adds a final pointer to the chain. AntTP's caching ensures that even long chains resolve quickly after the first lookup.

---
[<< Previous](archives.md) | [Up](../../README.md)
