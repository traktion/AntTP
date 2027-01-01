# Pointers

Pointers are a mutable data type on the Autonomi Network that give you a persistent address which can point to another network address: a chunk (immutable data) or another pointer.

Each pointer is signed by an owner key (ML-DSA-65). Every update is signed one past the counter the network currently holds; AntTP manages the counter for you. Each pointer state that is stored on the network is paid for.

## Named Pointers

AntTP creates pointers from a **name** and the private key of a seed (`x-data-seed`). The pointer's key pair is derived deterministically, so the same name and seed always give the same pointer address:

1.  `seed = BLAKE3::derive_key("anttp.pointer.seed.v1", owner_key_bytes || name)` gives a 32-byte ML-DSA-65 seed.
2.  `ml_dsa_65().generate_keypair_from_seed(seed)` gives the pointer's key pair.
3.  The pointer address is derived from its public key by the network.

Anywhere a pointer address is accepted, you may instead pass the pointer's name, together with the `x-data-seed` used to create it. 64 hex characters are always an address, and anything else must be a name.

### Format of Names and Seeds

Names of pointers and [PNR](../pnr.md) zones, custom seeds and `--resolver-seed` all have the same format, so that a name means the same in a browser and in the APIs:

*   1 to 63 characters
*   only `a-z`, `0-9` and `-`. Upper-case letters are made lowercase, so `My-Recipes` is `my-recipes`
*   doesn't start or end with `-`
*   no `--` as the 3rd and 4th characters, which is used for encoded names such as `xn--`
*   not a number, e.g. `123` or `0x1f`, which is an IP address in a URL
*   not [reserved](../pnr.md#reserved-names), e.g. `com` or `uk`. In `x-data-seed`, `personal` and `resolver` have a meaning of their own

Anything else is refused with a `400` that says which rule it breaks, before anything is paid for.

> **Breaking change in 0.27.39:** names and seeds could be any text before, and their case mattered. Pointers whose name or seed isn't in this format, or has upper-case letters, can't be found by name any more, nor updated.

## Targets

Pointer and chunk addresses are both 64-character hex strings, so the target type is given explicitly with `target_kind`:

*   `chunk` (default): the pointer points at immutable data.
*   `pointer`: the pointer points at another pointer.

## Final Pointers

Setting `"is_final": true` on create or update makes the pointer **final**: it is signed at the maximum counter and can never change again.

*   With a `pointer` target, the address is **transferred** to that pointer: readers are redirected there, and only that pointer's owner can change what it resolves to. The target pointer must already exist. This is how [PNR](../pnr.md) protects names.
*   With a `chunk` target, the pointer is **frozen** on that chunk.

A final pointer cannot be undone, so use it with care.

## Data Flow

### Create/Update Pointer Flow
A pointer is created using the private key of a seed (`x-data-seed`). Only someone who knows the seed can update the pointer.

An update never creates a pointer, so a mistyped name or seed doesn't pay for another one. If the pointer can't be found, `PUT` responds with 404. If it can't be looked up, e.g. because the network is offline, it responds with 502. Either way, nothing is written. This is the same for each store type: a pointer that isn't stored locally is looked up on the network.

```mermaid
sequenceDiagram
    participant Client
    participant AntTP
    participant Autonomi

    Client->>AntTP: POST/PUT v1.rest.api/pointers (JSON + x-data-seed)
    AntTP->>AntTP: Derive Pointer Key (Name + Seed)
    opt PUT
        AntTP->>AntTP: Find Current Pointer (404 if there is none)
    end
    AntTP->>Autonomi: Create/Update Pointer (async command)
    AntTP-->>Client: Pointer Address
```

### Retrieve Pointer Flow

```mermaid
sequenceDiagram
    participant Client
    participant AntTP
    participant Cache
    participant Autonomi

    Client->>AntTP: GET v1.rest.api/pointers/{address or name}
    AntTP->>Cache: Check Pointer Cache
    alt Cache Hit
        Cache-->>AntTP: Pointer
    else Cache Miss
        AntTP->>Autonomi: Retrieve Pointer
        Autonomi-->>AntTP: Pointer
        AntTP->>Cache: Cache Pointer
    end
    AntTP-->>Client: Pointer (target, counter, target_kind, is_final)
```

To browse content by name, use [PNR](../pnr.md). Browsing directly to a pointer address in a URL is not currently supported.

## Example

```json
{
  "name": "my-pointer",
  "content": "<64-character hex address>",
  "target_kind": "chunk",
  "is_final": false
}
```

## API Endpoints

### REST API
*   `POST v1.rest.api/pointers`: Create a new pointer.
*   `PUT v1.rest.api/pointers/{address or name}`: Update an existing pointer. Use `POST` to create one.
*   `GET v1.rest.api/pointers/{address or name}`: Retrieve a pointer.

### MCP Tools
*   `create_pointer`: Creates a new pointer.
*   `update_pointer`: Updates an existing pointer. It is an error if there is none.
*   `get_pointer`: Retrieves a pointer by its address or name.

### gRPC API
*   `CreatePointer`: Create a pointer.
*   `UpdatePointer`: Update an existing pointer. The status is `NOT_FOUND` if there is none, or `UNAVAILABLE` if it can't be looked up.
*   `GetPointer`: Retrieve a pointer.

## Seeds (`x-data-seed`)
The private key that owns a pointer is derived from a seed. Choose it with the `x-data-seed` header, or with `data_seed` in gRPC and MCP requests:
*   `personal` (default): Uses your personal (app) key, derived from the `--app-private-seed` passphrase provided at startup.
*   `resolver`: Uses the public PNR resolver key, derived from the resolver seed.
*   Anything else, e.g. `my-recipes`: Uses a custom seed. The key is derived exactly as it is from `--resolver-seed`, so the same text gives the same pointers on any AntTP instance. It must be in the [format of names and seeds](#format-of-names-and-seeds).

Anyone who knows or guesses a custom seed can update the pointers made with it, unless they are [final](#final-pointers). Seeds are public on purpose, so that others can look up the names made with them. To keep control of a pointer, use `personal`.

The personal key is derived from the app seed in the same way as the resolver key, but with its own context, so the same passphrase never gives the same key for both:

1.  `seed = BLAKE3::derive_key("anttp.app.seed.v1", app_private_seed)` gives a 32-byte ML-DSA-65 seed.
2.  `ml_dsa_65().generate_keypair_from_seed(seed)` gives the personal key.

Unlike the resolver seed, the app seed must stay private, and can be any text: anyone who knows it can update your pointers. Owner public keys are visible on the network, so a short or common passphrase could be guessed offline. Use a long, random seed (AntTP suggests one at startup if none is given).

---
[<< Previous](files.md) | [Up](../../README.md) | [Next >>](archives.md)
