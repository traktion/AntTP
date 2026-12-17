# REST API & Swagger UI

AntTP exposes a comprehensive REST API for interacting with the Autonomi Network. This API allows for the creation, retrieval, and management of various data types using standard HTTP methods.

## Swagger UI

The easiest way to explore and test the REST API is through the built-in Swagger UI. It provides an interactive documentation where you can see all available endpoints, their parameters, and even execute requests directly from your browser.

Access the Swagger UI at `anttp://swagger.anttp/` in a browser that uses AntTP (or `http://swagger.anttp/` with AntTP as the browser's proxy).

The Swagger UI has its own host, so it is a cross-origin app like any other (see [CORS](#cross-origin-requests-cors)). Requests that it sends with "Try it out" need its origin in `--cors-allowed-origins`: `anttp://swagger.anttp` in chromium-anttp, or `http://swagger.anttp` in other browsers using AntTP as their proxy.

## Where the API is served

The REST API is served only on its own host, `v1.rest.api`, with all paths from its root, e.g. `GET http://v1.rest.api/chunk/{address}`. The OpenAPI document is at `http://v1.rest.api/api-docs/openapi.json`.

`v1.rest.api` is not a real domain: it only exists inside AntTP, so requests must go through AntTP as their proxy. Browsers using AntTP already do this. For other tools, set AntTP as the proxy, e.g.:

```bash
curl -x localhost:18888 http://v1.rest.api/command
```

The API is not served on AntTP's own address (e.g. `http://localhost:18888/command`), nor at a path on other hosts.

Every name under the `api` and `anttp` top level domains is reserved for AntTP's own services. These names are never looked up as bookmarks or PNR names, and unknown ones return `404`.

All API responses are JSON or `application/octet-stream`, with `X-Content-Type-Options: nosniff`, so browsers never treat them as another type.

## Key Features

### Data Types
The REST API supports all primary Autonomi data types:
*   **Chunks:** `/chunk`
*   **Files:** `/file`
*   **Pointers:** `/pointer`
*   **Archives:** `/archive` and `/multipart/archive` (see [Archives](data_types/archives.md))

### Custom Storage Header (`x-store-type`)
Developers can use the `x-store-type` header to control where data is stored. It accepts `memory`, `disk` or `network`:
*   `network`: (Default) Data is cached locally and uploaded to the Autonomi Network. A missing header or unrecognised value is treated as `network`.
*   `disk`: Data is stored only on the local AntTP instance on disk. This is useful for testing or local-only data without incurring network costs. The disk store is a cache, not permanent storage: entries can be evicted when it fills up, and some AntTP upgrades [wipe it](performance.md#disk-cache-wipes-on-upgrade).
*   `memory`: Data is stored only on the local AntTP instance in memory. As above, but resets on restart.

### Async Operations
For large uploads or operations that may take time, AntTP provides an async command queue. You can monitor the status of these operations via the API.

Each write returns `command_ids`, the IDs of the commands queued to send it to the network, so an app can follow its write in `GET http://v1.rest.api/command`. A command is listed as soon as its write is accepted, even while it waits for room in its lane. Some writes queue several commands (e.g. registering a PNR name queues the zone chunk and its pointers), and writes kept locally (`x-store-type: memory` or `disk`) queue none, so the list is empty. The IDs are strings, as they are too large for a JavaScript number. Reads don't return `command_ids`.

```json
{
  "address": "a1b2...",
  "command_ids": ["216170123456789012345678901234567890"]
}
```

The command list keeps unfinished commands until they finish. Once it holds more than 128 times `--command-buffer-size` commands, those that finished longest ago are dropped.

Network writes are saved to disk (`--queue-directory`) before they are accepted, and deleted once they finish. Payments are saved before they are sent, so a retry follows up the same payment rather than paying again. A write that was paid for, or may have been, but could not be stored is listed as `FAILED` and kept on disk, to be tried again at the next start.

If AntTP stops with writes unfinished, it resumes them at the next start, once it is connected to the network and if a wallet is configured:
*   They are listed with the same ids and run before any new writes. Their data can be read meanwhile.
*   Nothing is paid for twice: a payment that was already signed is followed up, and chunks already paid for are stored with the same proof. Payments can only be used for 24 hours, so a write that was paid for longer ago than that fails, and has to be sent (and paid for) again. In the rare case that AntTP stopped between signing a payment and sending it, and stayed off for over 24 hours, the write stays `FAILED`, even if it is sent again, until another payment from the same wallet has gone through.
*   A pointer write is resumed with the record signed when it was sent, as secret keys are never saved. If the pointer has changed since, the write fails, even if it was paid for, and has to be sent again if it is still wanted.

Until saved writes can be resumed, e.g. while AntTP is offline, new ones wait behind them. Once `--command-buffer-size` writes are waiting, more are refused with `503`.

The queue has a size limit (`--queue-size`). A write that does not fit is refused with `503`, or with `413` if it is larger than the whole queue.

### Cross-Origin Requests (CORS)
Browsers limit what a page can do with data from another origin (scheme, host and port):

*   **Content** can be read by pages from any origin, including errors and ranges. An app can therefore show data from other addresses, e.g. with `fetch("http://<address>/article.md")`.
*   **The API** (`v1.rest.api`), MCP (`v1.mcp.api`), the Swagger UI and local files (`/static`) can only be read by pages from the origins listed in `--cors-allowed-origins`.

Apps are never on the same origin as the API, so browsers always apply CORS and send `Origin`. Apps should call the API with a scheme-relative URL, e.g. `fetch("//v1.rest.api/command")`, so that it works both at `anttp://` and at `http://` through the proxy.

To use the API from another origin, such as a development server, list it with `--cors-allowed-origins http://localhost:4200`. Use the form shown by `window.location.origin`, with `http://` rather than `anttp://`.

CORS does not fully protect your wallet from the apps you open: browsers send some uploads from other origins without asking first. Use `--uploads-disabled` if you don't need to upload.

## Uploading Data

To upload data via the REST API, ensure that:
1.  Uploads are enabled (default is enabled, unless `--uploads-disabled` is used).
2.  A valid wallet private key is provided via the `--wallet-private-key` argument.

The API supports various upload formats, including `multipart/form-data` for multiple files.

---
[<< Previous](pnr.md) | [Up](../README.md) | [Next >>](grpc.md)
