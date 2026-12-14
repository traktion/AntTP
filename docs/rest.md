# REST API & Swagger UI

AntTP exposes a comprehensive REST API for interacting with the Autonomi Network. This API allows for the creation, retrieval, and management of various data types using standard HTTP methods.

## Swagger UI

The easiest way to explore and test the REST API is through the built-in Swagger UI. It provides an interactive documentation where you can see all available endpoints, their parameters, and even execute requests directly from your browser.

Access the Swagger UI at:
`http://localhost:18888/swagger-ui/`
*(Assuming AntTP is running locally on the default port)*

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

Network writes are saved to disk (`--queue-directory`) before they are accepted, and deleted once they finish. Payments are saved before they are sent, so a retry follows up the same payment rather than paying again. A write that was paid for, or may have been, but could not be stored is listed as `FAILED` and kept on disk, to be tried again at the next start.

If AntTP stops with writes unfinished, it resumes them at the next start, once it is connected to the network and if a wallet is configured:
*   They are listed with the same ids and run before any new writes. Their data can be read meanwhile.
*   Nothing is paid for twice: a payment that was already signed is followed up, and chunks already paid for are stored with the same proof. Payments can only be used for 24 hours, so a write that was paid for longer ago than that fails, and has to be sent (and paid for) again. In the rare case that AntTP stopped between signing a payment and sending it, and stayed off for over 24 hours, the write stays `FAILED`, even if it is sent again, until another payment from the same wallet has gone through.
*   A pointer write is resumed with the record signed when it was sent, as secret keys are never saved. If the pointer has changed since, the write fails, even if it was paid for, and has to be sent again if it is still wanted.

Until saved writes can be resumed, e.g. while AntTP is offline, new ones wait behind them.

The queue has a size limit (`--queue-size`). A write that does not fit is refused with `503`, or with `413` if it is larger than the whole queue. Writes are also refused with `503` while a great many are waiting (see `--command-buffer-size`).

### Waiting for a full batch
Chunks are paid for in batches, as one payment for many chunks costs less gas than one for each. This includes the chunks of public data and archives. Chunks wait until there are enough to fill a batch (`--chunk-batch-size`, 64 by default), or until the first of them has waited for 5 minutes (`--chunk-batch-window`), whichever comes first. So by default, **a small write can take 5 minutes to reach the network**.

*   Waiting writes are listed as `WAITING`. Their data can be read from this AntTP meanwhile, but not from elsewhere.
*   A pointer, or PNR name, waits for the content it points to if that was queued before it, so it never points to something that is not there yet. If that content cannot be stored, the pointer write fails too.
*   To send everything that is waiting now, [flush](#flushing-and-clearing-the-queue) the queue. To never wait, set `--chunk-batch-window 0`.

### Flushing and clearing the queue
| Request | Effect |
| --- | --- |
| `GET /anttp-0/command` | Lists the writes and their states. |
| `POST /anttp-0/command/flush` | Sends the writes that are waiting for a full batch now, in payments of up to 64 chunks. |
| `POST /anttp-0/command/clear` | Drops the writes that have not started, for good. |

Both answer with the number of writes affected, e.g. `{"commands": 3}`. They are also available through [gRPC](grpc.md) and [MCP](mcp.md), and are disabled along with uploads.

Clearing is useful for writes that are no longer wanted, or cannot succeed, e.g. while offline:
*   Dropped writes are listed as `ABORTED`, with the reason in the `error` property. Their data may still be read from the cache for a while.
*   Writes that have started carry on, and so do those that were paid for, or may have been.
*   Writes kept on disk because AntTP was started without a wallet are not listed, so they are not dropped.

## Uploading Data

To upload data via the REST API, ensure that:
1.  Uploads are enabled (default is enabled, unless `--uploads-disabled` is used).
2.  A valid wallet private key is provided via the `--wallet-private-key` argument.

The API supports various upload formats, including `multipart/form-data` for multiple files.

---
[<< Previous](pnr.md) | [Up](../README.md) | [Next >>](grpc.md)
