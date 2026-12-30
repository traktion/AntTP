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
    AntTP->>AntTP: Derive Public Pointer Address (Resolver Seed + Zone Name)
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
*   `GET v1.rest.api/pnr/{name}`: Retrieve the zone for a name, verifying its signature if it is signed.
*   `GET v1.rest.api/pnr/{name}/{record}`: Retrieve a single record of a zone, with the version and signature of the zone. An `ID` record has its `identity` too, resolved to the head of its chain. `x-store-type: disk` only looks up its pointers in the local cache.

Only a zone name, without dots, can be registered. For what the endpoints do with a name beneath a zone, e.g. `blog.mysite`, see [Names in the API](../pnr.md#names-in-the-api).

A record is of the type `A`, with an `address`, `TXT`, with a `text` that is stored in the zone, or `ID`, with the `address` of the first document of an identity, which only immutable zones can have. See [Records and Sub-names](../pnr.md#records-and-sub-names) and [ID Records](../pnr.md#id-records). The record of the bare name has an empty key, so it can't be used in a path: get or update the zone instead, or use gRPC or MCP.

All write endpoints accept the `x-store-type` header (`disk` or `network`), and the zone's `is_signed`, see [Signed Zones](#signed-zones).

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

## Signed Zones

Owning a name doesn't show who the owner is: each name has a pointer key of its own, which can't be linked to a person, or to their other names. An immutable zone isn't signed by its author at all. A zone can be signed with the app key, referring to its [identity document](identity.md), so that anyone can check which identity wrote it, link the zones of one author, and trust its TXT records, e.g. the hash of a release.

Signing publicly links the names that you sign, so a zone is only signed if you ask for it: set `"is_signed": true` when creating or updating it. The app key needs an identity, which is current: signing is refused before anything is paid for if it has none, if its identity was rotated to another key, or if it is marked as compromised. An update keeps a signed zone signed, including one that only changes a record, unless `is_signed` is `false`.

```json
{
  "name": "my-site",
  "records": { "": { "address": "…", "record_type": "A", "ttl": 60 } },
  "is_signed": true
}
```

### What is signed

Every zone chunk, signed or not, holds its content as text, and the signature of that exact text, as identity documents do, so no canonical form of JSON is needed to check it. A zone that isn't signed has no `signer` and a `null` signature:

```json
{"content":"{\"type\":\"anttp.pnr.zone.v1\",\"name\":\"my-site\",\"resolver_address\":\"…\",\"signer\":\"…\",\"records\":{…}}","signature":"…"}
{"content":"{\"type\":\"anttp.pnr.zone.v1\",\"name\":\"my-site\",\"resolver_address\":\"…\",\"signer\":null,\"records\":{…}}","signature":null}
```

| Field | What it is |
|---|---|
| `type` | `anttp.pnr.zone.v1`, also the ML-DSA context of the signature, so a signature from `/crypto/sign`, or of an identity document, can't be used for a zone |
| `name` | The name of the zone |
| `resolver_address` | The pointer that the name is derived to in its namespace, so a signed zone can't be copied to another name, or to the same name in another namespace |
| `signer` | The address of the identity document holding the key, so a signature can't be moved to another identity that holds the same key. `null` if the zone isn't signed; a zone with a signer and no signature, or a signature and no signer, is refused |
| `records` | The records. Their keys are unique: a zone that repeats one is refused |

The signature and the document address add about 6.7 KB to the zone, which counts towards its 4 MiB limit.

The version of a zone is not signed: it is the counter of the pointer that leads to the zone, which its owner signs already. The zone chunk is written before that pointer, so the counter isn't known when the zone is signed. A copy of a zone on its own has no version.

### Verifying

`GET v1.rest.api/pnr/{name}` and `GET v1.rest.api/pnr/{name}/{record}` report every zone's `is_signed` and `version`. A signed zone also has a `signature`, with the `document` that it says it was signed by. It is only verified if `x-signer-public-key` is sent, as [identity signatures](identity.md#verifying-signatures) are. With `x-signer-public-key: declared`, it is verified with the key of that document:

```json
{
  "name": "my-site",
  "records": { … },
  "is_signed": true,
  "version": 3,
  "signature": {
    "document": "…",
    "identity": "…",
    "head": "…",
    "verified": true,
    "key_status": "current"
  }
}
```

`verified` is `true`, `false` or `pending`, and `key_status` is `current`, `superseded`, `compromised` or `unresolved`, as in [identity documents](identity.md). A zone signed before its identity was rotated still verifies, with its key `superseded`, unless the key is marked as compromised. `invalid_reason` says why a zone is not verified, e.g. because its records were changed without signing it again, or it was copied to another name. A zone that isn't signed is returned as before, with `is_signed: false`, rather than as invalid.

To verify that a zone is from a signer you expect, send them in `x-signer-public-key` instead: a public key, which must be the key that signed the zone, or the address of an identity document, which matches a zone signed by any document of the same identity. The zone is not verified if it was signed by anyone else, and is `pending` if a failed lookup means that can't be told yet. `x-store-type: disk` only looks up the pointers of the signer's identity in the local cache. Use `signer_public_key` and `store_type` in gRPC and MCP requests.

Hosts are resolved from signed zones as from any other, without checking the signature: whether to refuse a host whose zone isn't verified is left for later. A zone whose signer you have blocked is refused, and so is what it leads to (see [Identity Filter](../rest.md#identity-filter)).

### What a signature doesn't prove

A valid signature shows that the holder of a key signed the zone, not who they are. With `declared`, a zone is verified with the identity it names itself, so an impostor's zone verifies with their own identity. Check the identity against one published somewhere that you already trust, e.g. the author's website or GitHub profile, and don't describe a zone as being from a named person because its signature is valid. The limits of [key status](identity.md#what-a-signature-doesnt-prove) apply too.

## Ownership and Chains
PNR names can be transferred between owners. Each transfer adds a final pointer to the chain. AntTP's caching ensures that even long chains resolve quickly after the first lookup.

---
[<< Previous](archives.md) | [Up](../../README.md)
