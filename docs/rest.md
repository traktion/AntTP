# REST API & Swagger UI

AntTP exposes a comprehensive REST API for interacting with the Autonomi Network. This API allows for the creation, retrieval, and management of various data types using standard HTTP methods.

## Swagger UI

The easiest way to explore and test the REST API is through the built-in Swagger UI. It provides an interactive documentation where you can see all available endpoints, their parameters, and even execute requests directly from your browser.

Access the Swagger UI at `anttp://swagger.anttp/` in a browser that uses AntTP (or `http://swagger.anttp/` with AntTP as the browser's proxy).

The Swagger UI has its own host, so it is a cross-origin app like any other (see [CORS](#cross-origin-requests-cors)). Requests that it sends with "Try it out" need its origin in `--cors-allowed-origins`: `anttp://swagger.anttp` in chromium-anttp, or `http://swagger.anttp` in other browsers using AntTP as their proxy.

With `--app-permissions`, that option doesn't apply to the REST API. chromium-anttp asks you instead when the Swagger UI first tries to write. In other browsers, run `anttp apps allow anttp://swagger.anttp`. The Swagger UI calls the API with the scheme of its own page, but the curl commands it shows always use `http://`, as curl doesn't support `anttp://`.

## Where the API is served

The REST API is served only on its own host, `v1.rest.api`, with all paths from its root, e.g. `GET http://v1.rest.api/chunks/{address}`. The OpenAPI document is at `http://v1.rest.api/api-docs/openapi.json`.

`v1.rest.api` is not a real domain: it only exists inside AntTP, so requests must go through AntTP as their proxy. Browsers using AntTP already do this. For other tools, set AntTP as the proxy, e.g.:

```bash
curl -x localhost:18888 http://v1.rest.api/commands
```

The API is not served on AntTP's own address (e.g. `http://localhost:18888/commands`), nor at a path on other hosts.

Every name under the `api` and `anttp` top level domains is reserved for AntTP's own services. These names are never looked up as bookmarks or PNR names, and unknown ones return `404`. They can't be registered either, see [Reserved Names](pnr.md#reserved-names).

All API responses are JSON or `application/octet-stream`, with `X-Content-Type-Options: nosniff`, so browsers never treat them as another type.

## Key Features

### Data Types
The REST API supports all primary Autonomi data types:
*   **Chunks:** `/chunks`
*   **Files:** `/file`
*   **Pointers:** `/pointers`
*   **Archives:** `/archives` and `/multipart/archives` (see [Archives](data_types/archives.md))
*   **Identities:** `/identities` (see [Identity Documents](data_types/identity.md))

### Custom Storage Header (`x-store-type`)
Developers can use the `x-store-type` header to control where data is stored. It accepts `disk` or `network`:
*   `network`: (Default) Data is cached locally and uploaded to the Autonomi Network. A missing header or unrecognised value is treated as `network`.
*   `disk`: Data is stored only on the local AntTP instance on disk. This is useful for testing or local-only data without incurring network costs. The disk store is a cache, not permanent storage: entries can be evicted when it fills up, and some AntTP upgrades [wipe it](performance.md#disk-cache-wipes-on-upgrade). A write only succeeds once all of the data is on disk. If it can't be written, or doesn't fit in the disk cache, `507` is returned.
*   `memory`: Deprecated. It is the same as `disk`, and logs a warning. Use `disk` instead.

### Async Operations
For large uploads or operations that may take time, AntTP provides an async command queue. You can monitor the status of these operations via the API.

Each write returns `command_ids`, the IDs of the commands queued to send it to the network, so an app can follow its write with `GET http://v1.rest.api/commands/{id}`, which returns `404` if the command is not listed. A command is listed as soon as its write is accepted, even while it waits for room in its lane. Some writes queue several commands (e.g. registering a PNR name queues the zone chunk and its pointers), and writes kept locally (`x-store-type: disk`) queue none, so the list is empty. The IDs are strings, as they are too large for a JavaScript number. Reads don't return `command_ids`.

```json
{
  "address": "a1b2...",
  "command_ids": ["216170123456789012345678901234567890"]
}
```

#### Listing commands

`GET http://v1.rest.api/commands` returns a page of commands, newest first:

```json
{
  "items": [],
  "total": 1234,
  "limit": 100,
  "offset": 0
}
```

`total` is how many commands match the filters, across all pages. These parameters are all optional:

| Parameter | Use |
|---|---|
| `limit`, `offset` | Page through the results. `limit` is 100 by default and at most 1,000: a higher one is lowered, and the response shows the limit used |
| `order` | `desc` (newest first, the default) or `asc` |
| `state`, `stage`, `queue`, `name` | Only matching commands (see below for the values; `queue` is its `type`). Repeat the parameter for several values, e.g. `?state=FAILED&state=ABORTED` |
| `address` | Commands that write to an address, in hex. Uploads are found by the address of the data, not of each chunk |
| `batch_id` | Commands with writes paid for in this payment |
| `from`, `to` | Commands queued between two times (inclusive), in milliseconds since the Unix epoch |
| `updated_since` | Commands changed at or after a time, the one that changed longest ago first |

A command must match every filter given. An unknown or invalid parameter returns `400`.

Pages can shift as commands are added and dropped, so clients that poll should use `updated_since` rather than `offset`, and match commands by `id`. After each response, use the `updated_at` of the last command as the next `updated_since`. That command is returned again, as others may have changed in the same millisecond. If every command on a full page has the same `updated_at`, get the rest of them with `offset`.

#### Listing queues

`GET http://v1.rest.api/queues` lists every queue that commands run on, including empty ones:

```json
{
  "items": [
    {
      "type": "KEYED",
      "lane": 1,
      "capacity": 128,
      "waiting": 2,
      "current": [
        { "id": "2161...", "name": "UpdatePointerCommand", "stage": "BLOCKED", "blocked_by": ["2160..."] }
      ]
    }
  ]
}
```

`current` holds the commands that are running, or blocked at the front of the queue, and `waiting` counts those behind them. `capacity` is how many can wait on the queue itself (`--command-buffer-size`). `waiting` can be higher, as commands also wait in a buffer that all the queues share.

#### What a command is doing

Each command shows:

| Field | Contents |
|---|---|
| `id`, `name` | The command's ID (a string) and type, e.g. `CreatePublicDataCommand` |
| `state` | `WAITING`, `RUNNING`, `COMPLETED`, `ABORTED` or `FAILED` |
| `stage` | What it is doing, in more detail than `state` (see below). `null` once it is `COMPLETED` or `FAILED` |
| `queue` | `type` (`BULK` for whole uploads, `KEYED` for writes that keep their order, e.g. to the same pointer, or `UNORDERED` for chunks) and `lane` number. With one lane (`--command-threads 1`), every command runs on lane 0, of type `SHARED` |
| `blocked_by` | IDs of the commands it is waiting for, e.g. a pointer transfer waiting for its recipient to be created |
| `attempt`, `max_attempts`, `next_attempt_at` | Retry progress. A command is tried up to 6 times, waiting 1, 4, 9, 16 then 25 seconds between attempts. `attempt` is 0 until it runs |
| `error` | `kind` (`RECOVERABLE`, `UNRECOVERABLE` or `UNRESOLVED`, which means paid for, or possibly paid for, but not stored), `message` and `at`. Also set while it is retrying |
| `restored` | Whether it was resumed from disk after a restart |
| `payload` | `address`, `target`, `size` (bytes to store) and `chunks`, where they apply |
| `progress` | `stored` chunks out of `total` |
| `batch_ids` | The payments that its chunks or pointer were part of, oldest first, so writes paid for together can be grouped. Each is one transaction, which can pay for chunks and pointers of several commands. A large upload is spread over many payments. A payment is listed once it is confirmed, so chunks that were already on the network add none |
| `waiting_at`, `running_at`, `terminated_at`, `updated_at` | When it was accepted, started, finished and last changed, in milliseconds since the Unix epoch |

| `state` | `stage` | Meaning |
|---|---|---|
| `WAITING` | `OFFLINE` | Restored from disk and waiting for a network connection |
| `WAITING` | `QUEUED` | Waiting for its turn in its queue |
| `WAITING` | `BLOCKED` | Waiting for the commands in `blocked_by`, e.g. earlier writes to the same pointer. A `RUNNING` command shows this too, if it is paid for and waits for the pointer it leads to |
| `RUNNING` | `EXECUTING` | Running, with no more detail (e.g. a pointer lookup) |
| `RUNNING` | `BATCHING` | Chunks are waiting to join a batch |
| `RUNNING` | `QUOTING` | Getting prices |
| `RUNNING` | `PAYING` | Waiting for other writes to share the payment, for the wallet, or for the payment to confirm |
| `RUNNING` | `CHECKING_PAYMENT` | Following up a payment with an unclear outcome |
| `RUNNING` | `STORING` | Paid for and being sent to the network |
| `RUNNING` | `RETRYING` | Waiting until `next_attempt_at` to try again after a recoverable error |
| `COMPLETED` | `null` | Done |
| `ABORTED` | `DUPLICATE` | Skipped, as it was identical to the last successful command on its queue |
| `FAILED` | `null` | See `error` |

An upload has chunks in several batches at once, so some can be storing while others are paying. It shows the stage of the chunks that are furthest along.

The command list keeps unfinished commands until they finish. Once it holds more than 128 times `--command-buffer-size` commands, those that finished longest ago are dropped.

Writes that are ready to be paid for at about the same time share one transaction, whether they are chunks or pointers. A payment is made once no other write has joined it for 2 seconds, or 5 seconds after the first one did, or as soon as it has 64 records (or twice `--chunk-batch-size`, if that is less). With `--command-threads 1` it is made at once, as no other write could join it.

Network writes are saved to disk (`--queue-directory`) before they are accepted, and deleted once they finish. Payments are saved before they are sent, so a retry follows up the same payment rather than paying again. A write that was paid for, or may have been, but could not be stored is listed as `FAILED` and kept on disk, to be tried again at the next start.

If AntTP stops with writes unfinished, it resumes them at the next start, once it is connected to the network and if a wallet is configured:
*   They are listed with the same ids and run before any new writes. Their data can be read meanwhile.
*   Nothing is paid for twice: a payment that was already signed is followed up, and chunks already paid for are stored with the same proof. Payments can only be used for 24 hours, so a write that was paid for longer ago than that fails, and has to be sent (and paid for) again. In the rare case that AntTP stopped between signing a payment and sending it, and stayed off for over 24 hours, the write stays `FAILED`, even if it is sent again, until another payment from the same wallet has gone through.
*   A pointer write is resumed with the record signed when it was sent, as secret keys are never saved. If the pointer has changed since, the write fails, even if it was paid for, and has to be sent again if it is still wanted.

Until saved writes can be resumed, e.g. while AntTP is offline, new ones wait behind them. Once `--command-buffer-size` writes are waiting, more are refused with `503`.

The queue has a size limit (`--queue-size`). A write that does not fit is refused with `503`, or with `413` if it is larger than the whole queue.

### Signatures
Data can be signed with the app key (derived from `--app-private-seed`), so that others can check who signed it. Keys and signatures are ML-DSA-65, as hex:

*   `GET http://v1.rest.api/crypto/public_key` returns the public key of the app key, to publish for others to verify with. It returns `404` if no app private seed is configured.
*   `POST http://v1.rest.api/crypto/sign` signs each data item (hex) with the app key.
*   `POST http://v1.rest.api/crypto/verify/{public_key}` checks a signature of each data item. `verified` is `false` if the key or signature is not valid.

To check a signature while getting a public data file, send the signer's public key as `x-signer-public-key` and the signature of the file's address as `x-data-signature`. The response then has `x-data-signature-verified`, which is `true` or `false`.

Instead of a public key, both take the address of an [identity document](data_types/identity.md), which holds the signer's key and can be rotated. The key and its chain are checked too: `verified` (and `x-data-signature-verified`) can then also be `pending`, when the status of the key could not be found, and the response has `key_status`, `identity` and `head` (`x-signer-key-status` and `x-signer-identity` on files). Identities are created, rotated and resolved with `/identities` (see [Identity Documents](data_types/identity.md)).

Files in an [archive](archive.md#the-index) are signed when AntTP adds them, so only `x-signer-public-key` is needed. The signature is checked against the file's `xorname` in the index, and is returned as `x-data-signature`. If the index has no `xorname` for the file, there is no `x-data-signature-verified`.

If the signer has an identity, the index also has the address of their identity document for each file. `x-signer-public-key` then says who to check the signature with:

| `x-signer-public-key` | The signature of the file is checked with |
|---|---|
| Not sent | Nothing. The signature is not checked, so the response isn't held up |
| `declared` | The key of the document in the index: whoever the archive says signed it. Nothing is checked if there is none, e.g. for files signed without an identity |
| A public key | That key |
| The address of an identity document | The key of the document in the index, which must be of the same identity, so files signed before or after a rotation match. If there is none, the key of the document sent |

`declared` shows who signed a file, not that they are who you expect: an impostor's file is verified with the impostor's identity. Check `x-signer-identity` too. It only applies to what declares a signer, i.e. files in archives and [PNR zones](data_types/pnr.md#verifying).

The `xorname` is the hash of the file's content, so AntTP hashes the content to check that it matches. As headers are sent before the body, the response waits for the file to be downloaded and hashed, for up to `--signature-hash-timeout` seconds (`25` by default) from when the request arrived. Only requests with `x-signer-public-key` wait, and not if the signature is not valid, as `false` is then known without the content. A hash is remembered in the cache, so a file is not hashed again when it is next asked for:

| `x-data-signature-verified` | Meaning |
|---|---|
| `true` | The signer signed exactly this content |
| `false` | The signature is not valid, or the content does not match the `xorname` |
| `pending` | Not known yet: the time limit was reached, or the status of an identity's key could not be found. For a file still being hashed, send a `HEAD` later for the result |
| No header | Nothing was checked |

*   If the time limit is reached, the file is sent with `pending`, and hashing carries on in the background. After a `HEAD`, or once all of the file has been sent, it carries on until the file has been downloaded and hashed, or the download fails, however long that takes. A later `HEAD` then gets the result. It stops if the client goes away before the file is sent, unless another request is waiting for it.
*   A range request does not wait for hashing, so it has no `x-data-signature-verified` unless the file was hashed before.
*   The content is sent even if it does not match, so that the client can decide what to do.
*   If the file can't be downloaded while it is hashed, the error is returned rather than `false`.
*   With both caches disabled, a hash can't be remembered, so a `HEAD` may return `pending` each time.
*   This does not prove the path: a signed file could still be given another name in another archive.

Other public data needs no hashing, as its address is the hash of its content.

### Identity Filter

Signed content can be left out by whether you know the identity that signed it, or have blocked it, in your [contacts](admin.md#contacts). A request chooses with `x-identity-filter`:

| `x-identity-filter` | Known | Unknown | Blocked |
|---|---|---|---|
| `known` | Returned | `403` | `403` |
| `not-blocked` (default) | Returned | Returned | `403` |
| `all` | Returned | Returned | Returned |

An identity is unknown if it isn't in your contacts. Your own identity is known. Content that isn't signed is always returned. Any other value gets a `400`.

It applies to websites and files, and to reading archives and PNR zones through the API. If a file is signed, and so is the [PNR zone](data_types/pnr.md#signed-zones) that leads to it, it is refused if either signer is. Chunks, public data and pointers read through the API aren't filtered.

A `403` from the filter has an `x-identity-filter-reason` header, which other `403`s don't:

| `x-identity-filter-reason` | Meaning |
|---|---|
| `blocked` | A signer is blocked |
| `unknown` | A signer isn't one of your contacts, or signed without an identity (only with `known`) |
| `unverified` | The signature isn't valid, or the content isn't what was signed (only with `known`) |
| `unresolved` | It couldn't be checked, or not in time. Try again later (only with `known`) |

To show refused content anyway, send the request again with `all`. An app that shows a list, e.g. of comments, should skip those that are refused.

*   `not-blocked` goes by who the content says signed it, and verifies nothing. It costs nothing while you haven't blocked anyone. Otherwise, each signer is looked up once. If they can't be found within 5 seconds, the content is returned, and later requests don't wait for them again while the lookup carries on.
*   `known` verifies the signature, even without `x-signer-public-key`. A file in an archive is hashed before any of it is sent, even for a range request, so a large file or video may be refused as `unresolved` until it has been downloaded. All the checks of a request together wait for up to `--signature-hash-timeout` seconds.
*   Neither changes what `x-signer-public-key` does, which is to say whether the signature is [verified](#signatures) and who is expected.
*   Signed content is sent with `Cache-Control: no-cache`, so that browsers ask AntTP each time before they show it, and a block works straight away.

**It is a preference, not a security barrier.** An app can ask for `all`, and someone you blocked can create a new identity. An app can also find out whether an identity is known or blocked, by comparing the responses. In chromium-anttp all traffic goes through AntTP, so an app has no ordinary way to send that elsewhere, other than writing to the network, which `--app-permissions` controls. Other browsers may allow more. Your list, nicknames and notes are never returned.

### Cross-Origin Requests (CORS)
Browsers limit what a page can do with data from another origin (scheme, host and port):

*   **Content** can be read by pages from any origin, including errors and ranges. An app can therefore show data from other addresses, e.g. with `fetch("http://<address>/article.md")`.
*   **The API** (`v1.rest.api`), MCP (`v1.mcp.api`), the Swagger UI and local files (`/static`) can only be read by pages from the origins listed in `--cors-allowed-origins`.

Apps are never on the same origin as the API, so browsers always apply CORS and send `Origin`. Apps should call the API with a scheme-relative URL, e.g. `fetch("//v1.rest.api/commands")`, so that it works both at `anttp://` and at `http://` through the proxy.

To use the API from another origin, such as a development server, list it with `--cors-allowed-origins http://localhost:4200`. Use the form shown by `window.location.origin`, with `http://` rather than `anttp://`.

CORS does not fully protect your wallet from the apps you open: browsers send some uploads from other origins without asking first. Use [app permissions](#app-permissions) to refuse them, or `--uploads-disabled` if you don't need to upload.

### App Permissions
With `--app-permissions`, only apps that you have allowed can write through the REST API, or sign or decrypt with the app key. It is off by default.

Every request that isn't a `GET` or `HEAD` needs permission, whatever its `x-store-type`, as do `GET /commands` and `GET /queues`, which show what other apps wrote. Other `GET`s can be read from any origin, including those that show who you are, such as your public key. `--cors-allowed-origins` then has no effect on the REST API, only on MCP and `/static`.

An app is known by its origin, and `http://<host>` and `anttp://<host>` are the same app. A request without permission gets a `403` before anything is signed, stored or paid for. It has no CORS headers, so `fetch` fails with a `TypeError`, as it does for a network error. To tell them apart, an app can ask for its own state, which is `allowed`, `undecided` or `blocked`:

```
GET http://v1.rest.api/permissions

{ "origin": "anttp://my-app", "state": "undecided" }
```

Apps should keep what they were sending if a write fails, so that it can be sent again:

```js
try {
  return await fetch("//v1.rest.api/pointers", { method: "POST", headers, body });
} catch (error) {
  const { state } = await (await fetch("//v1.rest.api/permissions")).json();
  // undecided: ask the user to allow the app, then to try again
  // blocked:   the user has refused, so don't ask again
  // allowed:   it was a network error, so offer to try again
}
```

Check the state before a large upload too, as browsers may send all of it before the app is told that it failed.

*   **Names:** an app opened by its [PNR name](pnr.md) is allowed for the content that the name leads to at the time. Once other content is opened at that name, the app is undecided again, even if the name leads back later, as the other version may still be open. So you have to allow an app again after each update.
*   **Paths:** apps opened by path (e.g. `http://localhost:18888/<address>/`), or by an IP address, share one origin, so they can't be allowed for good.
*   **No origin:** clients that send no `Origin`, such as `curl`, share one entry, `none`.

To choose which apps are allowed while AntTP is running, use the command line:

```bash
anttp apps list
anttp apps allow anttp://my-app
anttp apps allow http://localhost:4200 --expires-in 900
anttp apps block anttp://other-app
anttp apps remove anttp://other-app
```

Your own programs can use the [admin API](admin.md) that this calls. The decisions are kept in a file (see `--permissions-file`), except those with a time limit, which also end when AntTP stops.

**What this doesn't protect against:**

*   Programs on your computer, which can send any `Origin`.
*   MCP and gRPC, which don't check permissions. Web pages can't use gRPC, and only those listed in `--cors-allowed-origins` can use MCP.
*   Pages of another version that your browser kept, e.g. in its cache or a service worker, if you allow the app again. Clear its site data first if you don't trust that version.
*   An allowed app that misbehaves. You allow an app, not each write, so there is no limit on what it can spend.

## Uploading Data

To upload data via the REST API, ensure that:
1.  Uploads are enabled (default is enabled, unless `--uploads-disabled` is used).
2.  A valid wallet private key is provided via the `--wallet-private-key` argument.

The API supports various upload formats, including `multipart/form-data` for multiple files.

---
[<< Previous](pnr.md) | [Up](../README.md) | [Next >>](grpc.md)
