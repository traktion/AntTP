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

The public pointer is frozen on the zone chunk, so the zone can never change. Each `A` record in an immutable zone must have an immutable XOR address (64-character hex string).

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

To make a personal zone public on purpose, create the public pointer yourself with `POST v1.rest.api/pointer`, and the header `x-data-seed: resolver`:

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

Names may contain 1-63 letters, digits, `-` or `.`, and must not start or end with `-`.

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

A record with a missing or wrong field for its type, or with any other type, is refused with a `400`.

#### TXT Records

A `TXT` record stores a small text in the zone itself, so there is nothing else to upload or download:

*   The zone, including names, other records and JSON escaping, must fit in a chunk (4 MiB). A larger one is refused with a `413` before anything is paid for.
*   Every update writes the whole zone again, so `TXT` records suit small texts that are read more than they are written. Upload larger content as public data.
*   The text is public, as the rest of the zone is. Encode binary data, e.g. as base64.
*   A zone has one record for each name, so a `TXT` record replaces an `A` record with the same name. DNS allows both.
*   A text has no address, so `v1.rest.api/resolve/{name}` returns a `404` for its name, as does a path under it (e.g. `http://note.mysite/page`).

Use `GET v1.rest.api/pnr/{name}/{record}` to read one record as JSON.

> **Breaking change in 0.27.28:** the `X` record type was removed, as it did the same as `A`. AntTP can't read a zone with an `X` record any more. Replace all of its records with `PUT v1.rest.api/pnr/{name}`, using `A` instead. This is not possible for an immutable zone, nor for a zone in the `personal` namespace. Versions before 0.27.28 can't read a zone with a `TXT` record.

Names ending in a common public suffix are split DNS-style, so `blog.mysite.com` is the `blog` record in the `mysite.com` zone.

### Transferring Ownership

Ownership is transferred by chaining pointers. The current owner makes their personal pointer final, transferring it to the new owner's pointer (`PUT v1.rest.api/pointer/{address}` with `"target_kind": "pointer"` and `"is_final": true`). The new owner's pointer must be a named pointer created with the zone name (e.g. `POST v1.rest.api/pointer` with `"name": "mysite"`), so that the PNR update endpoints can find and update it. From then on, only the new owner can change what the name resolves to:

`Public Resolver Pointer (final) ⇒ Old Owner Pointer (final) ⇒ New Owner Pointer (mutable) ⇒ PNR Zone`

A manager can also point their pointer at a consumer's pointer *without* making it final, retaining the ability to re-point it later (name "renting").

## Resolver Seed

The shared namespace is derived from the resolver seed (`--resolver-seed`, default `anttp.resolver.v1`):

1.  `seed = BLAKE3::derive_key("anttp.resolver.seed.v1", resolver_seed)` gives a 32-byte ML-DSA-65 seed (FIPS 204 ξ).
2.  `ml_dsa_65().generate_keypair_from_seed(seed)` gives the resolver key.
3.  Each name's pointer key is derived from the resolver key and the name, like any named pointer (see [Pointers](data_types/pointers.md#named-pointers)).

For the default resolver seed, the 32-byte ML-DSA-65 seed is:

`eefce76f971addf828ed3fd0a97a19e0119daf5968c82a2469a322f814da8eac`

Other software can use this seed directly with any FIPS 204 ML-DSA-65 implementation. Changing the resolver seed creates a separate namespace, for anyone who knows the seed. A client can use the same namespace on any AntTP instance, by sending the seed in `x-data-seed`.

## Performance and Caching

As an owner chain grows, the time to resolve a name would naturally increase. To mitigate this, AntTP aggressively caches pointers. After the initial retrieval, the impact of a long pointer chain is virtually unnoticeable. Chains are limited to 10 pointers.

---
[<< Previous](publish_website.md) | [Up](../README.md) | [Next >>](rest.md)
