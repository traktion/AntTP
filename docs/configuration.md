# Configuration

AntTP can be configured using command-line arguments.

## Command-Line Arguments

| Argument | Description | Default Value |
|----------|-------------|---------------|
| `-l, --listen-address` | HTTP listen address and port. | `0.0.0.0:18888` |
| `--https-listen-address` | HTTPS listen address and port. | `0.0.0.0:18889` |
| `--grpc-listen-address` | gRPC listen address and port. | `0.0.0.0:18887` |
| `-s, --static-file-directory` | Local directory for hosting static files. | (empty) |
| `-w, --wallet-private-key` | Hex-encoded secret key for network uploads. | (empty) |
| `-d, --download-threads` | Parallel threads for chunk downloads. | `8` |
| `-a, --app-private-seed` | Private passphrase used to derive your personal (app) key for mutable data. Keep it secret and hard to guess (16+ characters; a random 64-character hex string is suggested at startup if empty). See [Pointers](data_types/pointers.md#private-keys-x-data-key). | (none) |
| `-r, --resolver-seed` | Public passphrase for the shared PNR resolver namespace. See [PNR](pnr.md#resolver-seed). | `anttp.resolver.v1` |
| `-b, --bookmarks-address` | XOR address of the bookmarks archive. | (predefined address) |
| `-u, --uploads-disabled` | Disable all upload functionality. | `false` |
| `--mcp-tools-disabled` | Disable the MCP Tools API. | `false` |
| `--grpc-disabled` | Disable the gRPC API server. | `false` |
| `-c, --cached-mutable-ttl` | TTL in seconds for cached mutable data (pointers). | `5` |
| `-p, --peers` | Multiaddresses for initial network peers (comma-separated). | (empty) |
| `-m, --map-cache-directory` | Directory for storing cache files. Some upgrades [wipe the disk cache](performance.md#disk-cache-wipes-on-upgrade); other files in the directory are kept. | `/tmp/anttp/cache/` (or OS temp dir) |
| `--queue-directory` | Directory where network writes are kept until they finish, along with what they have paid for. Unfinished writes are resumed at the next start. Don't delete it while writes are queued. Use a different one for each AntTP instance: one that finds it in use still starts, but refuses network writes. | `~/.local/share/anttp/queue` (Linux), `~/Library/Application Support/anttp/queue` (macOS), `%LOCALAPPDATA%\anttp\queue` (Windows) |
| `--queue-size` | Most space queued chunks may take in the queue directory, in MB. A network write that does not fit is refused: with `503` if there may be room later, or `413` if it is larger than the whole queue. | `4096` |
| `-e, --evm-network` | EVM network to use (e.g., `evm-arbitrum-one`). | `evm-arbitrum-one` |
| `--immutable-disk-cache-size` | Size of the immutable disk cache in MB. `0` disables the disk cache. | `1024` |
| `--immutable-memory-cache-size` | Size of the immutable memory cache in slots (one chunk, up to 4 MB, per slot). `0` disables the memory cache; with both cache sizes at `0`, nothing is cached and data stored with `x-store-type: memory` is not kept. | `32` |
| `--ant-core-chunk-cache-size` | Size of ant-core's internal in-memory chunk cache, in chunks (up to 4 MB each). The hybrid cache above already caches chunks, so this is kept to the minimum by default. `0` means ant-core's default of 1024, not disabled. | `1` |
| `-i, --idle-disconnect` | Seconds of inactivity before disconnecting from Autonomi. | `30` |
| `--command-buffer-size` | Size of the async command buffer in slots. Up to 64 times as many network writes can wait at once; more are refused with `503`. | `128` |
| `--command-threads` | Most pointer writes that run at once. Writes to the same pointer always keep their order. `1` runs every network write one at a time, without waiting for a chunk batch to fill. | `4` |
| `--chunk-batch-size` | Most chunk writes gathered into one batch, paid for in one transaction (at most 64). The chunks of public data and archive uploads are batched too. Separate writes are only gathered with more than one command thread. `1` pays for each chunk on its own. | `64` |
| `--chunk-batch-window` | Longest time in seconds that chunks wait for others to fill their batch, before they are paid for and stored on the network. `0` sends them straight away. See [Waiting for a full batch](rest.md#waiting-for-a-full-batch). | `300` |
| `--access-list-address` | XOR address of the archive containing `access_list.json`. | (empty) |

---

## Browser Proxy Configuration

Using AntTP as an HTTP/SOCKS proxy is highly recommended for the best experience.

### Firefox

1.  Open **Settings** > Search for **Proxy** > **Settings...**.
2.  Select **Manual proxy configuration**.
3.  Set **HTTP Proxy** to `127.0.0.1` and **Port** to `18888`.
4.  Check **Also use this proxy for HTTPS**.
5.  Select **SOCKS v5** and check **Proxy DNS when using SOCKS v5**.
6.  Click **OK**.

### Brave / Chrome

Launch with proxy arguments:
```bash
brave --proxy-server="127.0.0.1:18888" http://[XOR_ADDRESS]/
```

---
For how the caches work and how to size them, see [Performance & Caching](performance.md).

[<< Previous](build_run.md) | [Up](../README.md) | [Next >>](performance.md)
