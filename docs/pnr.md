# Pointer Name Resolver (PNR) [EXPERIMENTAL]

The Pointer Name Resolver (PNR) is a first-come, first-served name resolution service for the Autonomi Network. It allows users to register human-readable names that resolve to network addresses (like XOR addresses for archives or files), with DNS-like sub-names.

> **Important:** The PNR system is currently experimental. Implementation details are subject to change during initial testing.

## How it Works

PNR uses a public, well-known **resolver seed** to derive a shared namespace of pointers. Anyone who knows the resolver seed and a name can derive the same pointer address for that name, so every AntTP instance resolves names to the same place.

Because the resolver seed is public, anyone can also sign for a pointer in this namespace. PNR protects ownership by making the public pointer **final** as soon as a name is registered: a final pointer can never change again. The final public pointer hands the name over to a pointer that only its owner can update.

### Mutable Zones

A mutable zone is what most names should use. It is made of three parts:

`Public Resolver Pointer (final) ⇒ Personal Pointer (mutable) ⇒ PNR Zone (chunk)`

1.  **PNR Zone:** a chunk containing the zone's records (see [Records and Sub-names](#records-and-sub-names)).
2.  **Personal Pointer:** a pointer owned by your personal (app) key, pointing to the zone. Only you can update it.
3.  **Public Resolver Pointer:** a pointer in the shared namespace, transferred to your personal pointer. It is final, so it cannot be changed or taken by anyone, including you.

Updating a zone creates a new zone chunk and updates your personal pointer to it.

### Immutable Zones

An immutable zone skips the personal pointer:

`Public Resolver Pointer (final) ⇒ PNR Zone (chunk)`

The public pointer is frozen on the zone chunk, so the zone can never change. Each `A` or `ID` record in an immutable zone must have an immutable XOR address (64-character hex string). Only an immutable zone can have `ID` records (see [ID Records](#id-records)).

### Namespaces

A name belongs to a namespace, which is chosen with the `x-data-seed` header, or with `data_seed` in gRPC and MCP requests:

| `x-data-seed` | Namespace | Who can claim a name | Who can change its zone |
|---|---|---|---|
| `resolver` (default) | The public one, from `--resolver-seed` | Anyone, first come, first served | Only the creator |
| `personal` | Your own, from `--app-private-seed` | Only you | Only you |
| Anything else, e.g. `my-recipes` | From that seed, derived as `--resolver-seed` is | Anyone who knows the seed, first come, first served | Only the creator |

**Browsers only use the public namespace.** The main benefit of PNR is as a public resolver, where a name leads everyone to the same place, so a host is always looked up in the namespace of `--resolver-seed`. Names in other namespaces can be used through the API, but don't open as sites. If someone else has registered the same name publicly, the browser shows their site.

**Zones are public data in every namespace.** They are not encrypted, so anyone who has the address of a zone, or of a pointer to it, can read it. A `personal` name is only hard to find. Anyone who knows or guesses a custom seed can look up the names made with it, and claim ones that are not taken, but not change existing zones.

Only you can claim a `personal` name, so it has no public pointer, and is quicker to look up:

*   **Mutable:** `Personal Pointer (mutable) ⇒ PNR Zone (chunk)`
*   **Immutable:** `Personal Pointer (final) ⇒ PNR Zone (chunk)`

### One Personal Pointer for a Name

Your personal pointer is derived from your app seed and the name only, so it is easy to find, but you have one for each name. You can have any number of names, but each mutable name in one namespace only. AntTP refuses to create a mutable zone if you already have a personal pointer with its name, from another zone or from the [pointer API](data_types/pointers.md). Otherwise, registering a public `mycat` would make the records of your personal `mycat` public. Immutable names in `resolver` or a custom namespace don't use your personal pointer, so they aren't limited.

### Making a Personal Zone Public

To make a personal zone public on purpose, create the public pointer yourself with `POST v1.rest.api/pointers`, and the header `x-data-seed: resolver`:

```json
{
  "name": "mycat",
  "content": "<personal_address of the zone>",
  "target_kind": "pointer",
  "is_final": true
}
```

> **Warning:** This is permanent. Everyone can then look up the zone by its name, with every later update, and the name can't be made personal again.

The zone can still be updated, in either namespace.

Do the same to finish registering a mutable name if only its personal pointer was created, e.g. as the write queue was full. Trying again is refused, as AntTP can't tell it from a personal zone that should stay personal. Use the seed of the namespace in `x-data-seed`.

### Registering a Name

*   **Mutable:** `POST v1.rest.api/pnr/mutable`
*   **Immutable:** `POST v1.rest.api/pnr/immutable`

Names are first-come, first-served. AntTP checks the name is free before paying for anything, and the network refuses a second final state for the same public pointer. As with any shared namespace, two people racing for the same new name may compete until the first registration settles.

### Zones and Names

A zone is always the last label of a name, and owns every name beneath it. `blog.mysite` is the `blog` record of the zone `mysite`, and `a.b.mysite` is its `a.b` record. Nobody else can take them, even by registering a zone called `blog`, and a name without a record is not found.

*   **Only zones can be registered.** Registering `blog.mysite` is refused with a `400`: add a `blog` record to the zone `mysite` instead.
*   **Format:** the zone has the [format of names and seeds](data_types/pointers.md#format-of-names-and-seeds): 1-63 letters, digits or `-`, and not a number. Each label of a record has the same format, but can be a number or a reserved name, e.g. `2026.mysite`. A whole name has 247 characters at most.
*   **Lowercase:** names and the keys of records are made lowercase, as browsers do with hosts, so `MySite` and `mysite` are the same name.

**You don't need a TLD.** DNS needs top level domains so that each can be managed separately, but a PNR zone is managed by its owner, so prefer `mysite` to a longer name. Use records to divide it, e.g. `uk.mysite` and `us.mysite`.

#### Reserved Names

These can't be zones, so registering them, or any name that ends with them, is refused before anything is paid for, and they are never found or looked up on the network:

*   `api` and `anttp`, which AntTP uses for its own services, e.g. `v1.rest.api`.
*   `localhost`, see [Hosts](#hosts).
*   `local`, `test`, `internal` and `onion`, which are set aside for devices on the local network (mDNS), testing, private networks and Tor. Hosts such as `mypc.local` are not found.
*   `personal` and `resolver`, which have a meaning of their own in `x-data-seed`.
*   DNS top level domains, so that PNR names can't imitate DNS names such as `example.com`: every name of two letters, and a fixed copy of the IANA list, e.g. `com`, `app` and `google`. Domains that are added to DNS later are not reserved, unless they have two letters.

They can be used as records, e.g. `uk.mysite` or `api.mysite`.

#### Hosts

| Host | What is served |
|---|---|
| An address, e.g. `http://<address>/file.txt` | What is at the address |
| A name, e.g. `http://blog.mysite/file.txt` | What the record of the name leads to |
| AntTP itself: an IP address or `localhost`, e.g. `http://localhost:18888/blog.mysite/file.txt` | The address or name at the start of the path |

`.localhost` and the port are removed first, so `http://blog.mysite.localhost:18888/` reaches `blog.mysite` without a proxy.

Any other host is a `404`, whatever its path is. Otherwise anyone's content could be served as if it was from that host.

> **Breaking change in 0.27.38:** the path was used before if the host wasn't found, so AntTP could be reached by a host name of its own, e.g. `http://gateway.example.com/<address>`. Use its IP address or `localhost` instead. `<address>.example.com` no longer leads to the address either.

### Records and Sub-names

A zone holds a map of records, keyed by sub-name. The empty key (`""`) is the record for the bare name:

```json
{
  "name": "mysite",
  "records": {
    "": { "address": "<xor address>", "record_type": "A", "ttl": 60 },
    "blog": { "address": "<xor address>", "record_type": "A", "ttl": 60 },
    "note": { "text": "Back on Monday", "record_type": "TXT", "ttl": 60 }
  }
}
```

With this zone, `mysite` resolves to the first address and `blog.mysite` to the second, while `note.mysite` is a text. The `ttl` (seconds) controls how long AntTP caches the resolved pointers.

| `record_type` | Holds | `http://` request for its name |
|---|---|---|
| `A` | `address`: an archive, file or chunk, or another name | Serves what is at the address |
| `TXT` | `text`: UTF-8 text, which can be empty | Serves the text, always as `text/plain` |
| `ID` | `address`: the first document of an [identity](data_types/identity.md). Only in immutable zones | Serves the latest document of the identity, as JSON |

A record with a missing or wrong field for its type, or with any other type, is refused with a `400`.

#### TXT Records

A `TXT` record stores a small text in the zone itself, so there is nothing else to upload or download:

*   The zone, including names, other records and JSON escaping, must fit in a chunk (4 MiB). A larger one is refused with a `413` before anything is paid for.
*   Every update writes the whole zone again, so `TXT` records suit small texts that are read more than they are written. Upload larger content as public data.
*   The text is public, as the rest of the zone is. Encode binary data, e.g. as base64.
*   A zone has one record for each name, so a `TXT` record replaces an `A` record with the same name. DNS allows both.
*   A text has no address, so `v1.rest.api/resolve/{name}` returns a `404` for its name, as does a path under it (e.g. `http://note.mysite/page`).

Use `GET v1.rest.api/pnr/{name}/{record}` to read one record as JSON.

#### Names in the API

`{name}` is usually a zone. For a name beneath one, the API uses the same record as a host does:

| Request | With `blog.mysite` as the name |
|---|---|
| `GET /pnr/{name}` | The zone `mysite`, with only its `blog` record, or a `404` if it has none |
| `GET` or `PUT /pnr/{name}/{record}` | The record `{record}.blog` of the zone `mysite` |
| `PUT` or `PATCH /pnr/{name}` | Refused with a `400`, as the other records of the zone could be lost |

The `{name}` in the path chooses the zone to update. The `name` in the body is ignored. The same applies to gRPC and MCP.

> **Breaking change in 0.27.28:** the `X` record type was removed, as it did the same as `A`. AntTP can't read a zone with an `X` record any more. Replace all of its records with `PUT v1.rest.api/pnr/{name}`, using `A` instead. This is not possible for an immutable zone, nor for a zone in the `personal` namespace. Versions before 0.27.28 can't read a zone with a `TXT` record.

#### ID Records

An `ID` record gives an [identity](data_types/identity.md) a name, which is easier to share than its address. It holds the address of the identity's first document (D0), which never changes, and leads to the latest key, as it is resolved through the chain:

```json
{
  "name": "alice",
  "records": {
    "": { "address": "<D0 address>", "record_type": "ID", "ttl": 60 },
    "www": { "address": "<xor address>", "record_type": "A", "ttl": 60 }
  }
}
```

*   **Only in immutable zones.** A mutable zone is changed with the app seed, so whoever stole the seed could point the name to their own identity, and nothing in the chain could detect it. An `ID` record in an immutable zone can never change, not even by its owner. Creating, replacing or adding to a mutable zone with an `ID` record is refused with a `400`, and an `ID` record in a mutable zone, e.g. written by another client, is removed when the zone is read, and is not served.
*   **Only the first document.** The address must be that of a first document (D0), so that the name leads to the whole chain. Anything else, e.g. a later document of the chain, a chunk that isn't an identity document, or an address that isn't found, is refused with a `400` before anything is paid for.
*   **`GET v1.rest.api/pnr/{name}/{record}`** returns the record with its `identity`, resolved to the head of its chain, as `GET v1.rest.api/identities/{address}` does: `document`, `public_key` and `key_status` are those of the head. If a link of the chain is invalid, it has `"valid": false`, with the reason. If the first document can't be read, the record is returned without it. Getting a zone returns its `ID` records as they are stored, without following every chain.
*   **`http://alice/`** serves the head of the chain, as JSON exactly as it is stored, so that the reader can check its address and signature themselves. It has the `claims` of the head, which may hold anything the signer wants to share publicly, e.g. a nickname, a website or contact details. The headers `x-identity`, `x-identity-head` and `x-identity-key-status` have the identity, the address of the head, and its key status, and the ETag is the address of the head. If a pointer can't be looked up while following the chain, the last document that could be reached is served, with `x-identity-key-status: unresolved`. If a link is invalid, a `409` is returned instead of a document.
*   **Cached briefly.** The head changes when the identity is rotated, so it is never cached as immutable: it is cached for the `ttl` of the record, but for no longer than a `current` key is (10 times `--cached-mutable-ttl`, 50 seconds by default).
*   An identity has no files, so a path under its name (e.g. `http://alice/page`) and `v1.rest.api/resolve/{name}` return a `404`. A name can have a site in another record, e.g. `www.alice`.
*   Only the head is served through a name. Anyone checking an old signature already has the address of the document that made it.

**What a name doesn't prove:**

*   Names are first-come, first-served. Whoever registered the name first chose the identity, so a name is only as trustworthy as whatever told you it belongs to the signer.
*   The record can never be changed. If the identity is abandoned, e.g. both of its seeds are lost, the name leads to it for good.

Zones and archives refer to a signer by the address of a document, which needs no name: a name is for people to share and remember. Verifying a signature with a name (`x-signer-public-key`, or `POST v1.rest.api/crypto/verify/{public_key}`) is not supported: use the address of a document.

### Transferring Ownership

Ownership is transferred by chaining pointers. The current owner makes their personal pointer final, transferring it to the new owner's pointer (`PUT v1.rest.api/pointers/{address}` with `"target_kind": "pointer"` and `"is_final": true`). The new owner's pointer must be a named pointer created with the zone name (e.g. `POST v1.rest.api/pointers` with `"name": "mysite"`), so that the PNR update endpoints can find and update it. From then on, only the new owner can change what the name resolves to:

`Public Resolver Pointer (final) ⇒ Old Owner Pointer (final) ⇒ New Owner Pointer (mutable) ⇒ PNR Zone`

A manager can also point their pointer at a consumer's pointer *without* making it final, retaining the ability to re-point it later (name "renting").

## Resolver Seed

The shared namespace is derived from the resolver seed (`--resolver-seed`, default `anttp-resolver-v1`):

1.  `seed = BLAKE3::derive_key("anttp.resolver.seed.v1", resolver_seed)` gives a 32-byte ML-DSA-65 seed (FIPS 204 ξ).
2.  `ml_dsa_65().generate_keypair_from_seed(seed)` gives the resolver key.
3.  Each name's pointer key is derived from the resolver key and the name, like any named pointer (see [Pointers](data_types/pointers.md#named-pointers)).

For the default resolver seed, the 32-byte ML-DSA-65 seed is:

`978ce0bfad653dfed4e76c16240f14cc1b1aafa8938dcdc062b75658a62cbca4`

Other software can use this seed directly with any FIPS 204 ML-DSA-65 implementation. Changing the resolver seed creates a separate namespace, for anyone who knows the seed. A client can use the same namespace on any AntTP instance, by sending the seed in `x-data-seed`.

The resolver seed must be in the [format of names and seeds](data_types/pointers.md#format-of-names-and-seeds), or AntTP doesn't start.

> **Breaking change in 0.27.39:** the default was `anttp.resolver.v1` before. Names registered with it must be registered again.

## Performance and Caching

As an owner chain grows, the time to resolve a name would naturally increase. To mitigate this, AntTP aggressively caches pointers. After the initial retrieval, the impact of a long pointer chain is virtually unnoticeable. Chains are limited to 10 pointers.

---
[<< Previous](publish_website.md) | [Up](../README.md) | [Next >>](rest.md)
