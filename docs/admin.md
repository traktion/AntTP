# Admin API

The admin API is for your own programs, such as your browser. It chooses which apps may write, with [app permissions](rest.md#app-permissions), and keeps your [contacts](#contacts). It is private, as an app must not be able to allow itself, or see who you know.

It is on its own port, `127.0.0.1:18886` (see `--admin-port`). It can't be reached from other computers, whatever AntTP itself listens on, nor through AntTP's proxy.

If another program has the port, such as a second AntTP, AntTP logs an error and runs without the admin API. With `--app-permissions` it doesn't start, as you couldn't allow any apps. Give each AntTP its own `--admin-port`, `--admin-token-file` and `--contacts-file`. **Two that share a contacts file overwrite each other's changes**, so a contact you blocked could be unblocked.

The easiest way to use it is the command line, e.g. `anttp apps allow anttp://my-app` or `anttp contacts list`. If you set `--admin-port` or `--admin-token-file` for AntTP, set them for the command too.

## Token

Every request needs a token, as `Authorization: Bearer <token>`. AntTP writes a new one to a file each time it starts, so read it again if a request gets a `401`. See `--admin-token-file` for where it is. On Linux and macOS, only your account can read the file. On Windows, it has the permissions of the folder it is in, which is private to your account by default.

```bash
curl -H "Authorization: Bearer $(cat ~/.local/share/anttp/admin-token)" http://127.0.0.1:18886/contacts
```

Requests with an `Origin` header get a `403`, as web pages send them, as do those with a `Host` that isn't `localhost` or a loopback address. **Never give the token to a web page or an app.**

This doesn't protect against programs running under your account, which can read the token.

## Apps

These need AntTP to be started with `--app-permissions`, and get a `404` if it wasn't.

| Call | What it does |
|---|---|
| `GET /apps` | Lists the apps that are allowed or blocked, as `{ "apps": [...] }` |
| `GET /apps?origin=...` | One app, which is `undecided` if you haven't decided about it |
| `PUT /apps` | Allows or blocks an app |
| `DELETE /apps?origin=...` | Forgets an app, so that it is undecided again |

`PUT` takes an app as JSON:

```json
{ "origin": "anttp://my-app", "write": "allowed", "expires_in": 900 }
```

*   `origin` starts with `anttp://` or `http://`, which are the same app. It is `none` for clients that send no `Origin`, such as `curl`.
*   `write` is `allowed` or `blocked`.
*   `expires_in` is optional, and is the number of seconds that the app is allowed for. It also ends when AntTP stops. It is required for `localhost` and IP addresses, as every app opened by path shares them.

All but the list return the app as it is now:

```json
{ "origin": "anttp://my-app", "write": "allowed", "content": "<address>", "expires_in": 900 }
```

`content` is the address that the app's name led to when you allowed it. If other content is opened at that name, the app is undecided again.

A change applies to the app's next request. Errors are returned as `{ "error": "..." }`: `400` if the request is invalid, `401` or `403` if it is refused, and `404` if the app's name leads nowhere or can't be looked up. An app that can't be found can still be blocked.

## Contacts

A valid signature shows which [identity](data_types/identity.md) signed some data, not who they are: anyone can claim any nickname. Once you have checked whose an identity is, e.g. in person, add it as a contact, so that your browser can tell you when data was signed by them, or by someone else using their name. You can also block an identity.

Signed content of an identity you have blocked is left out of every site and app, unless they ask for it. They can also ask for only that of identities you know (see [Identity Filter](rest.md#identity-filter)). Otherwise, a contact is only a note for yourself. It doesn't let an identity, or any app, do anything.

| Call | What it does |
|---|---|
| `GET /contacts` | Lists your contacts, as `{ "revision": ..., "contacts": [...] }` |
| `GET /contacts?identity=...` | One contact |
| `GET /contacts?after=<revision>` | Waits until the list has another revision, for up to 25 seconds, and then lists your contacts. Call it again with the new revision to follow changes |
| `POST /contacts` | Adds a contact |
| `PUT /contacts` | Changes its `nickname`, `state` or `notes`. What isn't given stays as it is |
| `DELETE /contacts?identity=...` | Removes a contact, and returns it as it was. Its identity is then unknown |
| `POST /contacts/refresh?identity=...` | Looks up its latest details |
| `POST /contacts/refresh` | Does so for every contact. Those that fail are also listed in `failed`, with an `error` |

`POST` takes the address of any document of the identity:

```json
{ "address": "<address>", "nickname": "Alice", "state": "known", "notes": "Read their address to me over the phone" }
```

`PUT` takes the `identity` of the contact instead, e.g. `{ "identity": "<address>", "state": "blocked" }`.

*   `state` is `known` or `blocked`. An identity that isn't in the list is unknown.
*   `nickname` is your own name for the contact. It is only optional for one that is blocked.
*   `notes` are optional. Set them to `""` to remove them.

A contact is returned as:

```json
{
  "identity": "<address>",
  "nickname": "Alice",
  "state": "known",
  "notes": "Read their address to me over the phone",
  "created": "2026-12-30T15:00:00Z",
  "updated": "2026-12-30T15:00:00Z",
  "public_key": "<public key>",
  "head": "<address>",
  "key_status": "current",
  "claims": { "nickname": "alice" },
  "resolved": "2026-12-30T15:00:00Z"
}
```

`identity` is the address of the first document of the identity. It stays the same when the key is rotated, so a contact keeps matching. The fields from `public_key` on are what was found on the network at the time in `resolved`. Listing contacts doesn't look them up again, so it works offline. `claims` are what the identity says about itself. **Treat them as untrusted text**, and don't show a claimed nickname as if it were yours.

Errors are returned as `{ "error": "..." }`: `400` if the request is invalid or the address isn't an identity document, `404` if there is no such contact or document, `409` if it is a contact already (whose address is in `identity`) or its chain is broken, and `502` or `503` if it can't be looked up now.

The same can be done from the command line:

```bash
anttp contacts add <address> Alice --notes "Read their address to me over the phone"
anttp contacts block <address>
anttp contacts update <identity> --state known --nickname Bob
anttp contacts list
anttp contacts refresh
```

Contacts are kept in a file that only your account can read (see `--contacts-file`), on this computer only. The public APIs never return them.

## AntTP Inside Another App

An app that has AntTP inside it can use the same calls as functions, without a port or a token. Start AntTP with `anttp::run_embedded_server`, which sends back `AdminServices`: a `ContactService`, and a `PermissionService` if `app_permissions` is set.

By default, AntTP opens the HTTP and HTTPS addresses in its config. To choose the ports yourself, open both listeners and pass them as `Listeners`. AntTP then uses those instead. This lets you use random ports without another program taking them first:

```rust
let listeners = anttp::Listeners {
    http: std::net::TcpListener::bind("127.0.0.1:0")?,
    https: std::net::TcpListener::bind("127.0.0.1:0")?,
};
let proxy_address = listeners.http.local_addr()?;
let (sender, ready) = tokio::sync::oneshot::channel();
let server = anttp::run_embedded_server(config, Some(listeners), sender);
```

You can use the address straight away: clients that connect before AntTP is ready are answered once it is. gRPC still opens its own port, unless `grpc_disabled` is set.

**Give your AntTP files of its own.** The user may also run AntTP by itself, and both use the same files by default. Set these in the config:

- `contacts_file` and `permissions_file`: each AntTP reads them when it starts, and writes the whole list back after a change. If two share a file, one can undo what the user blocked in the other.
- `queue_directory`: only one AntTP can use it at a time. The other refuses network writes.
- `map_cache_directory`: the disk cache is only meant for one AntTP at a time.

AntTP leaves signals such as Ctrl+C and SIGTERM to your app.

To stop AntTP, call `anttp::stop_server`. It stops every AntTP server in the process, including any that are still starting (which then return `Ok` without sending `AdminServices` to `ready`). Requests that are being answered have up to 30 seconds to finish. Once it returns, all ports are closed and nothing is still starting, being paid for or uploaded, so AntTP can be started again in the same process, with the same directories. Writes that haven't finished are kept, and are [resumed](rest.md) by the next start.

---
[<< Previous](mcp.md) | [Up](../README.md) | [Next >>](roadmap.md)
