# Identity Documents

A signature is only useful if the reader can find the signer's public key, and knows that it is still trusted. An ML-DSA-65 public key is 3,904 hex characters, so it is hard to publish, and nothing says when it should no longer be trusted.

An identity document is an immutable chunk that holds a public key. Its address is 64 hex characters, and fetching it proves the content matches, so the address is as trustworthy as the key itself. Each document also commits to the **next** key before that key is used (pre-rotation), so the identity can be moved to a new key, even if the current one is stolen.

## Documents

A document holds:

| Field | Meaning |
|---|---|
| `public_key` | The ML-DSA-65 public key of this document, as hex |
| `next_key_digest` | The pointer address of the next public key. The next document is linked from a pointer at this address |
| `previous` | The address of the previous document, or `null` for the first one |
| `compromised` | Addresses of earlier documents in the chain whose keys must no longer be trusted |
| `claims` | What the signer wants to share, by key (see [Claims](#claims)) |

It is signed by its own `public_key`, with the ML-DSA context `anttp.identity.document.v1`, so nobody can publish a document holding someone else's key with their own claims. Signatures made by `POST /crypto/sign`, which has no context, can't be used as a document's signature.

The address of the first document (D0) is the **identity**. It never changes. Each document Dn holds key Kn, and commits to K(n+1):

```mermaid
flowchart LR
    D0["D0 (the identity)<br/>public_key: K0<br/>next_key_digest: address of K1"]
    P1(["final pointer at the address of K1<br/>signed by K1"])
    D1["D1<br/>public_key: K1<br/>next_key_digest: address of K2<br/>previous: D0"]
    P2(["final pointer at the address of K2<br/>signed by K2"])
    D2["D2<br/>public_key: K2<br/>previous: D1"]
    D0 -- next_key_digest --> P1 --> D1
    D1 -- next_key_digest --> P2 --> D2
    D1 -. previous .-> D0
    D2 -. previous .-> D1
```

"The address of K1" is `pointer_address(K1)`: the address of a pointer owned by K1, which is a hash of K1's public key. It tells nobody what K1 is, so K1 can be kept offline until it is needed, but only the holder of K1 can put a pointer there.

Each key has one document, at the final pointer of its own address: creating an identity makes the one of K0, and each rotation the one of the next key, which is also the link from the document before. So AntTP finds the document of its app key from the key alone, with no setting to keep up to date.

### Claims

`claims` is an object of text values by key, so that a claim can be looked up by its key, and new kinds of claim need no change to the document format:

```json
{
  "nickname": "alice",
  "email": "alice@example.com",
  "website": "anttp://alice",
  "website2": "https://alice.example.com"
}
```

Keys are unique: a document or request that repeats a key is refused, as JSON readers would otherwise disagree about which value was signed. For a second value, use another key, e.g. `website2`. Keys are free text, so a convention for them can grow without AntTP enforcing one. There are at most 256 claims, each key is 1 to 256 bytes, and keys and values together are at most 64 KiB. Keys are stored in sorted order.

A claim is only what the signer says: nothing checks that it is true, e.g. that the email address is theirs. Each document has its own claims: a rotation can change them, and those of the requested document are returned when it is resolved. Without claims, the field is left out of the document.

### Format

The chunk is JSON, holding the exact text that was signed, and its signature as hex:

```json
{
  "content": "{\"type\":\"anttp.identity.document.v1\",\"public_key\":\"…\",\"next_key_digest\":\"…\",\"previous\":null,\"compromised\":[],\"claims\":{\"nickname\":\"alice\"}}",
  "signature": "…"
}
```

The signature covers the bytes of `content` as they are stored, so no canonical form of JSON is needed to check it. A document is about 11 KB, plus its claims, so it fits in one chunk.

## Creating an identity

`POST http://v1.rest.api/identities` stores a first document holding the app key (from `--app-private-seed`), which commits to the next key, and a final pointer at the app key's own address that leads to it. Send the next key as its public key, or as its seed:

```json
{
  "next_seed": "my long next app seed, kept offline",
  "claims": { "nickname": "alice", "website": "anttp://alice" }
}
```

```json
{ "next_public_key": "<3,904 hex characters>" }
```

A seed is derived as `--app-private-seed` derives the app key, so AntTP can later be run with it as its app seed. Only its public key is used: the seed is not stored or logged. The request is refused with `400` without a next key, or if the next key is the app key, with `409` if the app key already has a document, as a key has one identity, and with `412` if no app seed is configured.

> [!WARNING]
> **Never create an identity with a next key.** Once AntTP runs with an identity's next seed, use `PUT` to rotate, not `POST`. A key has one document, at the pointer of its own address, and that pointer is also the link the rotation needs. A new identity would take it for good: the old identity could never be rotated to that key, and its chain would be invalid from there. AntTP can't refuse this, as nothing on the network says which identity commits to a key, so it is up to you. Only use a fresh seed with `POST`.

The response is the new document, whose `document` address is the identity. Publish it somewhere that readers already trust, e.g. your website.

```mermaid
sequenceDiagram
    actor You
    participant A as AntTP<br/>(app seed S0, key K0)
    participant N as Network
    You->>A: POST /identities { next_seed: S1, claims }
    A->>A: derive K1 from S1, keep only its public key
    A->>A: D0 = { public_key: K0, next_key_digest: pointer_address(K1),<br/>previous: null, claims }
    A->>A: sign D0 with K0
    A->>N: get the pointer at pointer_address(K0)
    N-->>A: not found (409 if found: K0 already has a document)
    A->>N: store D0 as a chunk
    Note over N: a chunk's address is the hash of its content,<br/>so D0 can never be changed
    A->>N: store a final pointer at pointer_address(K0) → D0, signed by K0
    A-->>You: 201 { document: D0, identity: D0 }
    You->>You: publish D0, e.g. on your website,<br/>and keep S1 offline
```

`GET http://v1.rest.api/identities` returns the configured identities as `{ "items": [...] }` (currently at most the document of the app key, found from the pointer at its address, so that signed data can refer to it). `items` is empty until an app seed is configured and has a document, by creating an identity or rotating one to it.

## Rotating

Only the holder of the next key can rotate the identity, so a stolen current key can't rotate it, or hide a rotation. To rotate:

1.  Run AntTP with the next seed as its app seed.
2.  `PUT http://v1.rest.api/identities/{address}` (not `POST`: see the warning above) with the key after that one, and any earlier documents to mark as compromised. `{address}` is the identity, or any document of its chain.

```json
{ "next_seed": "my long app seed after this one, kept offline", "compromised": ["<address of D0>"] }
```

AntTP follows the chain to its head, and checks, before anything is paid for, that:

*   the app key is the next key of the head (`403` if not, or `409` if the identity was already rotated to it),
*   the chain is valid (`409`), and the head could be found (`503` if a pointer could not be looked up),
*   the next key was not used in the chain before, and every address in `compromised` is a document of the chain (`400`).

It then stores a document holding the app key, with `previous` set to the head, and creates a final pointer owned by the app key, at the `next_key_digest` of the head, that points to it. The pointer is owned by the app key itself, not by a key derived from a name. It is also how `GET /identities` finds the new document.

```mermaid
sequenceDiagram
    actor You
    participant A as AntTP<br/>(restarted with app seed S1, key K1)
    participant N as Network
    You->>A: PUT /identities/D0 { next_seed: S2, compromised: [D0] }
    A->>N: resolve the chain of D0 (see Resolving)
    N-->>A: chain [D0], head D0
    A->>A: check pointer_address(K1) is D0's next_key_digest<br/>(403 if not: this is not the next key)
    A->>N: get the pointer at pointer_address(K1)
    N-->>A: not found (409 if found: already rotated)
    A->>A: D1 = { public_key: K1, next_key_digest: pointer_address(K2),<br/>previous: D0, compromised: [D0], claims }
    A->>A: sign D1 with K1
    A->>N: store D1 as a chunk
    A->>N: store a final pointer at pointer_address(K1) → D1, signed by K1
    Note over N: nodes only store it if it is signed by its owner,<br/>at the address of its owner. Final: it can never change
    A-->>You: 200 { document: D1, chain: [D0, D1] }
    You->>You: destroy S0, keep S2 offline
```

## Resolving

`GET http://v1.rest.api/identities/{address}` resolves the document at `{address}`, which can be the identity or any document of its chain. The chain is followed back to D0 through `previous`, then forward from D0 to the head through the pointers at `next_key_digest`, so that only the documents linked from the identity are trusted. Every link is checked: each document is signed by its own key, the pointer address of its key is the `next_key_digest` of the document before it, it links back to that document, and the pointer is final.

```json
{
  "identity": "<D0>",
  "document": "<the requested document>",
  "head": "<the newest document>",
  "key_status": "superseded",
  "valid": true,
  "chain": ["<D0>", "<D1>"],
  "public_key": "…",
  "next_key_digest": "…",
  "previous": null,
  "compromised": [],
  "claims": { "nickname": "alice" }
}
```

Resolving D1 of the chain above:

```mermaid
sequenceDiagram
    actor R as Reader
    participant A as AntTP
    participant N as Network
    R->>A: GET /identities/D1
    A->>N: get the chunk D1
    A->>A: check its content hashes to D1,<br/>and it is signed by its own key (K1)
    Note over A: back to the identity, through previous
    A->>N: get the chunk D0 (D1's previous)
    A->>A: check D0 is signed by K0, D0's next_key_digest is<br/>pointer_address(K1), and D1's previous is D0
    Note over A: D0 has no previous, so it is the identity.<br/>Forward from it, through the pointers
    A->>N: get the pointer at D0's next_key_digest
    N-->>A: final pointer → D1, signed by K1
    A->>A: check it is final, and leads to D1:<br/>the document found on the way back
    A->>N: get the pointer at D1's next_key_digest
    N-->>A: not found, so D1 is the head
    A-->>R: { identity: D0, head: D1, chain: [D0, D1], key_status: current }
```

`key_status` is the status of the requested document's key:

| Status | Meaning |
|---|---|
| `current` | The pointer at its `next_key_digest` was not found |
| `superseded` | A later document follows it, and no document marks it as compromised |
| `compromised` | A later document lists it in `compromised` |
| `unresolved` | A pointer or document could not be looked up, so the status isn't known |

A broken link is reported with `valid` set to `false` and an `invalid_reason`, and is not followed past. A document that names an earlier one as `previous`, without being linked from it, is not part of the chain: it is `unresolved` while that document has no pointer (the link may not be published yet), and invalid if the pointer leads to another document.

The pointers are final, so once found they are cached for good. A pointer that is not found is cached for 10 times `--cached-mutable-ttl` (50 seconds by default). Elsewhere, an expired pointer is served while it is refreshed in the background, but here it is refreshed first, so that a `current` key is never older than that: an hour-old "not found" would hide a rotation. If it can't be refreshed, the key is `unresolved`. A `superseded` key can still become `compromised`, if a later rotation marks it.

With `x-store-type: disk`, pointers are only looked up in the local cache, as they are for local PNR zones. Creating or rotating with them is local to the node, but binding there: the final pointer at the app key's address is kept in its cache for good, as a final pointer can't change, so the same key can't then create or rotate on the network from that node until its cache is cleared. Try identities out with a throwaway app seed.

## Verifying signatures

Anywhere a signer's public key is taken, the address of an identity document can be sent instead. The length tells them apart: an address is 64 hex characters and a public key 3,904.

*   `POST http://v1.rest.api/crypto/verify/{public_key}` checks each signature with the `public_key` of the document, and returns `key_status`, `identity` and `head` with each `verified`.
*   `x-signer-public-key` on files does the same, and returns `x-signer-identity` and `x-signer-key-status` with `x-data-signature-verified`.

Files in archives and PNR zones hold the address of their signer's document, so `x-signer-public-key: declared` checks them with it (see [Signatures](../rest.md#signatures)). It shows which identity signed them, so compare `x-signer-identity` with one you trust.

`verified` is:

| Value | When |
|---|---|
| `true` | The signature is valid, the chain is valid back to D0, and the key is `current` or `superseded` |
| `false` | The signature is invalid, the chain is broken, or the key is `compromised` |
| `pending` | The signature is valid, and so is the chain as far as it could be followed, but the key is `unresolved`. If an identity's address was sent for a file or zone that declares its signer, it may not be known yet whether they are the same identity |

In JSON, `true` and `false` are booleans, and `pending` is a string. Over gRPC, `verified` is only `true` for `true`, and `pending` is set for `pending`.

```mermaid
sequenceDiagram
    actor R as Reader
    participant A as AntTP
    participant N as Network
    R->>A: GET /{file}, with x-signer-public-key: D0<br/>and x-data-signature: a signature of the file's address
    A->>N: resolve D0 (see Resolving)
    N-->>A: chain [D0, D1], D1 marks D0 as compromised
    A->>A: check the signature with D0's public key (K0)
    A-->>R: x-data-signature-verified: false<br/>x-signer-key-status: compromised<br/>x-signer-identity: D0
    Note over R,A: had D0 not been marked, it would be true and superseded,<br/>and the reader could look for newer data signed by D1
```

## Why a rotation can't be faked

A rotation is the final pointer at the `next_key_digest` of the head. If anyone else could put a pointer there, they could take over the identity, so it is checked in several ways, each of which would have to be broken.

**Only the next key can sign the pointer.** A pointer's address is `pointer_address(owner)`, a BLAKE3 hash of its owner's public key, and the pointer is signed by its owner with ML-DSA-65. Nodes only store a pointer at the address of its owner, and only if its signature is valid. Readers don't trust the nodes for this: ant-core checks every reply again, refusing a pointer whose signature is invalid, or whose owner doesn't hash to the address it asked for. So a pointer at `pointer_address(K1)` must be signed by K1. To fake one, an attacker would need K1's secret key, to forge an ML-DSA-65 signature, or to find another key with the same BLAKE3 hash.

**The pointer can only lead to a document of the next key.** Even with a pointer, AntTP checks the document it leads to: it must be signed by its own key, the hash of that key must be the `next_key_digest` of the document before it, and its `previous` must be that document. So a pointer can't lead to a document holding the attacker's key, and a document can't be moved to another chain.

**Documents can't be changed.** They are chunks, whose address is the hash of their content, so a node can't serve a changed document at the same address.

**There is one link per key.** The pointer is final: it can never be updated, so once a key has rotated, the rotation can't be redirected. AntTP refuses to rotate a second time (`409`). If the holder of K1 signs two different final pointers anyway, the network keeps the one that most of the nodes holding it took first, and a read that finds no majority fails, so the key is `unresolved` rather than a fork being picked.

**Only the chain linked from the identity counts.** Resolving goes back to D0, then forward from D0 through the pointers. A document that names D0 as `previous` but isn't the one the pointer leads to is not part of the chain, and is reported as invalid.

**A stolen current key can't rotate.** Its holder can sign data, which verifies until the identity is rotated, but can't rotate: that needs the next key, which has never been used, or even published. Once the owner rotates, marking the stolen key's document as `compromised`, its signatures don't verify.

```mermaid
sequenceDiagram
    actor M as Attacker<br/>(has stolen K0)
    participant N as Network
    participant A as A reader's AntTP
    M->>M: D1' = { public_key: KM, previous: D0 }, signed by KM
    M->>N: store D1' as a chunk
    M->>N: pointer at D0's next_key_digest → D1', signed by K0 or KM
    N-->>M: refused: pointer_address(K0) and pointer_address(KM)<br/>are other addresses, and only K1 can sign there
    M->>N: pointer at pointer_address(KM) → D1', signed by KM
    Note over N: stored, but it is not at D0's next_key_digest
    A->>N: resolve D1'
    N-->>A: D1' and D0
    A->>A: pointer_address(KM) is not D0's next_key_digest
    A-->>A: invalid: "the key of D1' is not the next key of D0"
```

What it can't prevent:

*   **Hiding a rotation.** Nodes can't fake a pointer, but they can fail to answer for one. ant-core asks every node of the pointer's close group, and needs most of them to answer. If any of them offers the pointer but too few agree, the read fails, so the key is `unresolved`, not `current`. To make a rotated key look `current`, every node that answers, and at least most of the group, would have to withhold the pointer.
*   **A stolen next key.** Whoever has the next seed can rotate the identity, so keep it offline until it is needed.
*   **A delay.** A reader's cache can say "not found" for up to 10 times `--cached-mutable-ttl` after a rotation.

## What a signature doesn't prove

*   A valid signature shows that the holder of the key signed the data, not who they are. The identity address must be published somewhere that readers already trust, e.g. the signer's website.
*   The network has no trusted time. Once a key is compromised, the attacker can sign data that looks older, so every signature made with that key is suspect.
*   A `superseded` key still verifies old signatures. If its seed leaks later, new signatures made with it verify too, until a later document marks it as compromised. Destroy old seeds after rotating.
*   If the next seed leaks, the attacker can rotate the identity. Keep it offline until it is needed.
*   A pointer that isn't found doesn't prove there is none. `current` means "as far as could be seen" (see [Why a rotation can't be faked](#why-a-rotation-cant-be-faked)).
*   Claims are what the signer says about themselves. Nothing checks them.
*   Documents and claims can never be deleted. Don't put personal details in claims unless they are meant to be public for good.

## Names

An identity can be given a name with an `ID` record in an immutable PNR zone, e.g. `alice`, which is easier to share than its address. `http://alice/` then serves the head of the chain, and `GET v1.rest.api/pnr/alice/{record}` resolves it. Only immutable zones can have them, so the name can never be redirected, not even by whoever holds the seed of the zone. See [ID Records](../pnr.md#id-records), and what a name doesn't prove.

## gRPC and MCP

`IdentityService` (`proto/identity.proto`) provides `CreateIdentity`, `RotateIdentity`, `ResolveIdentity` and `GetAppIdentity`. The MCP tools are `create_identity`, `rotate_identity`, `resolve_identity` and `get_app_identity`. They take `store_type`, as `x-store-type` above.
