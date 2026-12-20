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
| `claims` | Text the signer wants to share, e.g. a nickname (at most 64 KiB) |

It is signed by its own `public_key`, with the ML-DSA context `anttp.identity.document.v1`, so nobody can publish a document holding someone else's key with their own claims. Signatures made by `POST /crypto/sign`, which has no context, can't be used as a document's signature.

The address of the first document (D0) is the **identity**. It never changes.

```
D0 --next_key_digest--> pointer owned by K1 (final) --> D1 --next_key_digest--> pointer owned by K2 (final) --> D2 ...
D0 <--previous-- D1 <--previous-- D2 ...
```

### Format

The chunk is JSON, holding the exact text that was signed, and its signature as hex:

```json
{
  "content": "{\"type\":\"anttp.identity.document.v1\",\"public_key\":\"…\",\"next_key_digest\":\"…\",\"previous\":null,\"compromised\":[],\"claims\":\"nick\"}",
  "signature": "…"
}
```

The signature covers the bytes of `content` as they are stored, so no canonical form of JSON is needed to check it. A document is about 11 KB, plus its claims, so it fits in one chunk.

## Creating an identity

`POST http://v1.rest.api/identity` stores a first document holding the app key (from `--app-private-seed`), which commits to the next key. Send the next key as its public key, or as its seed:

```json
{ "next_seed": "my long next app seed, kept offline", "claims": "nickname: alice" }
```

```json
{ "next_public_key": "<3,904 hex characters>" }
```

A seed is derived as `--app-private-seed` derives the app key, so AntTP can later be run with it as its app seed. Only its public key is used: the seed is not stored or logged. The request is refused with `400` without a next key, or if the next key is the app key, and with `412` if no app seed is configured.

The response is the new document, whose `document` address is the identity. Publish it somewhere that readers already trust, e.g. your website.

Set `--app-identity` to the address of the document that holds the app key, so that signed data can refer to it. AntTP checks at startup, and whenever the identity is used, that the document holds the app key. `GET http://v1.rest.api/identity` returns it.

## Rotating

Only the holder of the next key can rotate the identity, so a stolen current key can't rotate it, or hide a rotation. To rotate:

1.  Run AntTP with the next seed as its app seed.
2.  `PUT http://v1.rest.api/identity/{address}` with the key after that one, and any earlier documents to mark as compromised. `{address}` is the identity, or any document of its chain.

```json
{ "next_seed": "my long app seed after this one, kept offline", "compromised": ["<address of D0>"] }
```

AntTP follows the chain to its head, and checks, before anything is paid for, that:

*   the app key is the next key of the head (`403` if not, or `409` if the identity was already rotated to it),
*   the chain is valid (`409`), and the head could be found (`503` if a pointer could not be looked up),
*   the next key was not used in the chain before, and every address in `compromised` is a document of the chain (`400`).

It then stores a document holding the app key, with `previous` set to the head, and creates a final pointer owned by the app key, at the `next_key_digest` of the head, that points to it. The pointer is owned by the app key itself, not by a key derived from a name. Update `--app-identity` to the new document.

## Resolving

`GET http://v1.rest.api/identity/{address}` resolves the document at `{address}`, which can be the identity or any document of its chain. The chain is followed back to D0 through `previous`, then forward from D0 to the head through the pointers at `next_key_digest`, so that only the documents linked from the identity are trusted. Every link is checked: each document is signed by its own key, the pointer address of its key is the `next_key_digest` of the document before it, it links back to that document, and the pointer is final.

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
  "claims": "nick"
}
```

`key_status` is the status of the requested document's key:

| Status | Meaning |
|---|---|
| `current` | The pointer at its `next_key_digest` was not found |
| `superseded` | A later document follows it, and no document marks it as compromised |
| `compromised` | A later document lists it in `compromised` |
| `unresolved` | A pointer or document could not be looked up, so the status isn't known |

A broken link is reported with `valid` set to `false` and an `invalid_reason`, and is not followed past. A document that names an earlier one as `previous`, without being linked from it, is not part of the chain: it is `unresolved` while that document has no pointer (the link may not be published yet), and invalid if the pointer leads to another document.

The pointers are final, so once found they are cached for good. A pointer that is not found is only cached for a short time, so `current` is checked again soon. A `superseded` key can still become `compromised`, if a later rotation marks it.

With `x-store-type: memory` or `disk`, pointers are only looked up in the local cache, as they are for local PNR zones.

## Verifying signatures

Anywhere a signer's public key is taken, the address of an identity document can be sent instead. The length tells them apart: an address is 64 hex characters and a public key 3,904.

*   `POST http://v1.rest.api/crypto/verify/{public_key}` checks each signature with the `public_key` of the document, and returns `key_status`, `identity` and `head` with each `verified`.
*   `x-signer-public-key` on files does the same, and returns `x-signer-identity` and `x-signer-key-status` with `x-data-signature-verified`.

`verified` is:

| Value | When |
|---|---|
| `true` | The signature is valid, the chain is valid back to D0, and the key is `current` or `superseded` |
| `false` | The signature is invalid, the chain is broken, or the key is `compromised` |
| `pending` | The signature and chain are valid, but the key is `unresolved` |

In JSON, `true` and `false` are booleans, and `pending` is a string. Over gRPC, `verified` is only `true` for `true`, and `pending` is set for `pending`.

## What a signature doesn't prove

*   A valid signature shows that the holder of the key signed the data, not who they are. The identity address must be published somewhere that readers already trust, e.g. the signer's website.
*   The network has no trusted time. Once a key is compromised, the attacker can sign data that looks older, so every signature made with that key is suspect.
*   A `superseded` key still verifies old signatures. If its seed leaks later, new signatures made with it verify too, until a later document marks it as compromised. Destroy old seeds after rotating.
*   If the next seed leaks, the attacker can rotate the identity. Keep it offline until it is needed.
*   A pointer that isn't found doesn't prove there is none. `current` means "as far as could be seen".
*   Documents and claims can never be deleted. Don't put personal details in claims unless they are meant to be public for good.

## gRPC and MCP

`IdentityService` (`proto/identity.proto`) provides `CreateIdentity`, `RotateIdentity`, `ResolveIdentity` and `GetAppIdentity`. The MCP tools are `create_identity`, `rotate_identity`, `resolve_identity` and `get_app_identity`. They take `store_type`, as `x-store-type` above.
