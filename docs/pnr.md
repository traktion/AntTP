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

The public pointer is frozen on the zone chunk, so the zone can never change. All records in an immutable zone must be immutable XOR addresses (64-character hex strings).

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
    "": { "address": "<xor address>", "record_type": "X", "ttl": 60 },
    "blog": { "address": "<xor address>", "record_type": "X", "ttl": 60 }
  }
}
```

With this zone, `mysite` resolves to the first address and `blog.mysite` to the second. The `ttl` (seconds) controls how long AntTP caches the resolved pointers.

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

Other software can use this seed directly with any FIPS 204 ML-DSA-65 implementation. Changing the resolver seed creates a separate, private namespace.

## Performance and Caching

As an owner chain grows, the time to resolve a name would naturally increase. To mitigate this, AntTP aggressively caches pointers. After the initial retrieval, the impact of a long pointer chain is virtually unnoticeable. Chains are limited to 10 pointers.

---
[<< Previous](publish_website.md) | [Up](../README.md) | [Next >>](rest.md)
