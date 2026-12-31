# Configuration

AntTP can be configured using command-line arguments.

## Command-Line Arguments

| Argument | Description | Default Value |
|----------|-------------|---------------|
| `-l, --listen-address` | HTTP listen address and port. See [Access from Other Computers](#access-from-other-computers). | `127.0.0.1:18888` |
| `--https-listen-address` | HTTPS listen address and port. | `127.0.0.1:18889` |
| `--grpc-listen-address` | gRPC listen address and port. | `127.0.0.1:18887` |
| `-s, --static-file-directory` | Local directory for hosting static files. | (empty) |
| `-w, --wallet-private-key` | Hex-encoded secret key for network uploads. | (empty) |
| `-d, --download-threads` | Parallel threads for chunk downloads. | `8` |
| `-a, --app-private-seed` | Private passphrase used to derive your personal (app) key for mutable data. Keep it secret and hard to guess (16+ characters; a random 64-character hex string is suggested at startup if empty). See [Pointers](data_types/pointers.md#seeds-x-data-seed). | (none) |
| `-r, --resolver-seed` | Public seed of the shared PNR resolver namespace, in the [format of names and seeds](data_types/pointers.md#format-of-names-and-seeds). AntTP doesn't start if it isn't. See [PNR](pnr.md#resolver-seed). | `anttp-resolver-v1` |
| `-b, --bookmarks-address` | XOR address of the bookmarks archive. | (predefined address) |
| `-u, --uploads-disabled` | Disable all upload functionality. | `false` |
| `--mcp-tools-disabled` | Disable the MCP Tools API. | `false` |
| `--grpc-disabled` | Disable the gRPC API server. | `false` |
| `-c, --cached-mutable-ttl` | TTL in seconds for cached mutable data (pointers). | `5` |
| `--devnet-manifest` | Connect to a devnet instead of the public network, using its manifest file. The manifest gives the peers, EVM network and wallet. See [Connecting to a Devnet](#connecting-to-a-devnet). | (empty) |
| `-m, --map-cache-directory` | Directory for storing cache files. Some upgrades [wipe the disk cache](performance.md#disk-cache-wipes-on-upgrade); other files in the directory are kept. | `/tmp/anttp/cache/` (or OS temp dir) |
| `--queue-directory` | Directory where network writes are kept until they finish, along with what they have paid for. Unfinished writes are resumed at the next start. Don't delete it while writes are queued. Use a different one for each AntTP instance: one that finds it in use still starts, but refuses network writes. | `~/.local/share/anttp/queue` (Linux), `~/Library/Application Support/anttp/queue` (macOS), `%LOCALAPPDATA%\anttp\queue` (Windows) |
| `--queue-size` | Most space queued chunks may take in the queue directory, in MB. A network write that does not fit is refused: with `503` if there may be room later, or `413` if it is larger than the whole queue. | `4096` |
| `-e, --evm-network` | EVM network to pay on: `evm-arbitrum-one` or `evm-arbitrum-sepolia-test`. AntTP does not start with any other name. | `evm-arbitrum-one` |
| `--immutable-disk-cache-size` | Size of the immutable disk cache in MB. `0` disables the disk cache. | `1024` |
| `--immutable-memory-cache-size` | Size of the immutable memory cache in slots (one chunk, up to 4 MB, per slot). Also sets the size of the in-memory decoded archive index cache (2 MB per slot, 64 MB by default). `0` disables both memory caches; with both memory and disk cache sizes at `0`, nothing is cached and data stored with `x-store-type: disk` is not kept. | `32` |
| `--ant-core-chunk-cache-size` | Size of ant-core's internal in-memory chunk cache, in chunks (up to 4 MB each). The hybrid cache above already caches chunks, so this is kept to the minimum by default. `0` means ant-core's default of 1024, not disabled. | `1` |
| `-i, --idle-disconnect` | Seconds of inactivity before disconnecting from Autonomi. | `30` |
| `--signature-hash-timeout` | Most seconds to wait for the content of an archive file to be hashed, when its signature is verified with `x-signer-public-key`, or for `x-identity-filter: known`, counted from when the request arrived. The file is then sent with `x-data-signature-verified: pending`, and hashing carries on until the file has been downloaded, for a later `HEAD` to get the result (see [Signatures](rest.md#signatures)). With `x-identity-filter: known` it is refused instead (see [Identity Filter](rest.md#identity-filter)). Many clients and reverse proxies give up after 30 seconds. | `25` |
| `--command-buffer-size` | Size of the async command buffer in slots. | `128` |
| `--command-threads` | Number of lanes running network write commands. Writes to the same pointer keep their order, and up to 16 writes to different pointers run at once on each lane; with more than one lane, one is kept for whole uploads. `1` runs every command one at a time, so they can't share a payment. | `4` |
| `--chunk-batch-size` | Most chunk writes gathered into one batch, which is quoted and stored together (at most 64). The chunks of public data and archive uploads are batched too. Separate chunk writes are only gathered with more than one command thread. Batches and pointers that are ready at about the same time are paid for in one transaction, whatever this is set to. | `64` |
| `--stored-chunk-expiry` | Days to remember that a chunk is on the network, so that uploading it again doesn't check or quote it. `0` checks every chunk of each upload. Needs the disk cache. See [Uploading Changes](performance.md#uploading-changes). | `30` |
| `--access-list-address` | XOR address of the archive containing `access_list.json`. | (empty) |
| `--cors-allowed-origins` | Other origins whose pages may use the REST and MCP APIs from a browser, separated by commas (e.g. `http://localhost:4200`). Only list origins you trust, as they can spend from your wallet. See [Cross-Origin Requests](rest.md#cross-origin-requests-cors). | (empty) |
| `--app-permissions` | Only let apps that you have allowed write through the REST API, sign or decrypt with the app key, or list the commands. Replaces `--cors-allowed-origins` for the REST API. See [App Permissions](rest.md#app-permissions). | `false` |
| `--permissions-file` | File that keeps which apps are allowed or blocked, for `--app-permissions`. AntTP doesn't start if it can't be read. | `~/.local/share/anttp/permissions.json` (Linux), `~/Library/Application Support/anttp/permissions.json` (macOS), `%LOCALAPPDATA%\anttp\permissions.json` (Windows) |
| `--contacts-file` | File that keeps your [contacts](admin.md#contacts): the identities you know, or have blocked. AntTP doesn't start if it can't be read. Use a different file for each AntTP instance, or they overwrite each other's changes. | `~/.local/share/anttp/contacts.json` (Linux), `~/Library/Application Support/anttp/contacts.json` (macOS), `%LOCALAPPDATA%\anttp\contacts.json` (Windows) |
| `--admin-port` | Port of the private [admin API](admin.md), to choose which apps are allowed and to keep contacts. It is only open on `127.0.0.1`. If another program has the port, AntTP runs without the admin API, unless it is started with `--app-permissions`, which needs it. | `18886` |
| `--admin-token-file` | File for the token that the admin API needs. A new token is written each time AntTP starts. Use a different file for each AntTP instance. | `~/.local/share/anttp/admin-token` (Linux), `~/Library/Application Support/anttp/admin-token` (macOS), `%LOCALAPPDATA%\anttp\admin-token` (Windows) |

---

## Access from Other Computers

By default, AntTP only accepts connections from the computer it runs on. To let others connect, e.g. for a
shared or public proxy, or when AntTP runs in a container or virtual machine, set the address of each
listener they need:

```bash
./anttp --listen-address 0.0.0.0:18888 --uploads-disabled
```

`0.0.0.0` listens on every network the computer is on. The listeners that you don't set stay on
`127.0.0.1`. AntTP logs a warning at startup for each one that isn't on loopback.

**Anyone who can reach AntTP can use its wallet and app key**: there is no login, and
`--cors-allowed-origins` only limits browsers. They can upload data that you pay for, sign data as you,
and change your pointers and names. So:

- Set `--uploads-disabled`, and don't set `--wallet-private-key`.
- Don't set `--app-private-seed`. `--uploads-disabled` doesn't stop others from signing data with your app
  key (`POST /crypto/sign`).
- Use a firewall to limit who can connect.

In a container, listen on `0.0.0.0` inside it, and publish the port only to your own computer unless
others need it, e.g. `docker run -p 127.0.0.1:18888:18888 ...`.

---

## Connecting to a Devnet

A devnet is a small Autonomi network on your own machine, with a local chain for payments, so uploads
cost nothing. `ant-devnet` starts one and writes a manifest, a JSON file with everything needed to
connect. [`devnet/`](../devnet/README.md) runs one in Docker.

```bash
./anttp --devnet-manifest target/devnet-manifest.json
```

- Only the devnet is used. AntTP exits with an error if the manifest can't be used, or if the devnet's
  peers or payment chain don't answer within 30 seconds.
- The devnet's funded wallet is used, so AntTP does not start if `--wallet-private-key` is set too. If
  the manifest has no wallet, as with a devnet that pays on Arbitrum Sepolia, set one yourself.
- Each devnet has its own queue and cache, so that writes queued for the public network are never sent
  to a devnet. They are kept next to the usual directories, with `-devnet-<id>` added to their names, and
  can be deleted once the devnet is gone.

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
