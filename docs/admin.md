# Admin API

The admin API chooses which apps may write, with [app permissions](rest.md#app-permissions). It is for your own programs, such as your browser. It is private, as an app must not be able to allow itself.

It is on its own port, `127.0.0.1:18886` (see `--admin-port`), and only open when AntTP is started with `--app-permissions`. It can't be reached from other computers, whatever AntTP itself listens on, nor through AntTP's proxy.

The easiest way to use it is the command line, e.g. `anttp apps allow anttp://my-app`. If you set `--admin-port` or `--admin-token-file` for AntTP, set them for the command too.

## Token

Every request needs a token, as `Authorization: Bearer <token>`. AntTP writes a new one to a file each time it starts, so read it again if a request gets a `401`. See `--admin-token-file` for where it is. On Linux and macOS, only your account can read the file. On Windows, it has the permissions of the folder it is in, which is private to your account by default.

```bash
curl -H "Authorization: Bearer $(cat ~/.local/share/anttp/admin-token)" http://127.0.0.1:18886/apps
```

Requests with an `Origin` header get a `403`, as web pages send them, as do those with a `Host` that isn't `localhost` or a loopback address. **Never give the token to a web page or an app.**

This doesn't protect against programs running under your account, which can read the token.

## Calls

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

## AntTP Inside Another App

An app that has AntTP inside it can use the same calls as functions, without a port or a token. Start AntTP with `anttp::run_embedded_server`, which sends back a `PermissionService`.

---
[<< Previous](mcp.md) | [Up](../README.md) | [Next >>](roadmap.md)
