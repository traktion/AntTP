# AntTP Integration and Network Tests

These tests start AntTP as a library in the background, on free local ports, and test the REST,
MCP and gRPC endpoints at the protocol level. They replace the former Postman/Newman collection.

## Layout

- `common/mod.rs`: the test harness. It starts one AntTP server per test binary (shared by all
  of its tests), on its own thread, with:
  - free local ports for HTTP, HTTPS and gRPC
  - no wallet private key
  - a cache directory (which also holds the queue directory) under `target/tmp`, wiped before each run
  - a random app private seed, so pointer and PNR names never clash with earlier runs

  A test that needs a server of its own, e.g. with an app key of its own to rotate an identity to,
  starts one with `start_server`, under a name of its own. Give it `--app-private-seed` to choose
  its app key.

  It also provides `Api`, an HTTP client that sends the `x-store-type` header with every request,
  an MCP client (from `rmcp`) and a gRPC client (generated from `proto/`).
- `integration/`: integration tests, one module per controller, plus `mcp` and `grpc`. The gRPC tests are left out,
  and one is shown as ignored, if `protoc` is not installed. Data is only stored in the local cache
  (`x-store-type: disk`), so no tokens are spent.
- `restart/`: stops AntTP and starts it again in the same process, and sends it signals. It has a test binary of its own, as stopping AntTP
  stops every server in the process. It does not need the network.
- `network/`: network tests, which publish to a network (`x-store-type: network`) and pay for it, on a
  local devnet unless told otherwise. They are ignored by default.

## Running

Integration tests (run locally and in the GitHub build):

```bash
cargo test --test integration
```

To also test stopping and restarting:

```bash
cargo test --test restart
```

They do not need the network: cached data is served without connecting. If a bootstrap peers
config is present, some name lookups that miss the cache are also tried on the network (these
reads are free).

Network tests run on a local [devnet](../devnet/README.md), which needs Docker on Linux but no tokens or
wallet key. This starts a devnet, runs them and removes it again, even if they fail:

```bash
devnet/test.sh
```

Add arguments for the test binary to run some of them or see their progress, e.g.
`devnet/test.sh publish_pointer --nocapture`. To run them on a devnet that is already up, started with
`devnet/start.sh`:

```bash
cargo test --test network -- --ignored --test-threads 1
```

Set `ANTTP_TEST_DEVNET_MANIFEST` if its manifest is not in `target/devnet-manifest.json`.

To check against a public network, name it and give a funded wallet key. **This spends tokens**, so it
needs both variables. **Never commit a wallet key.**

```bash
ANTTP_TEST_EVM_NETWORK=evm-arbitrum-one ANTTP_TEST_WALLET_KEY=<private key> \
  cargo test --test network -- --ignored --test-threads 1
```

Each test waits until its network commands have completed (`GET http://v1.rest.api/commands`, through
AntTP as the proxy).

`resume_public_data_after_kill` runs AntTP in a process of its own, kills it just after it pays for an
upload, and checks that the next start finishes the upload with the same payment.
`resume_public_data_after_stop` does the same, but has it call `stop_server`.
`own_server_process` is that process: it does nothing when run by itself.
`publish_types_on_their_own_lanes` also starts one, with an empty cache, to download its uploads from the network.

Set `RUST_LOG` (e.g. `RUST_LOG=anttp=debug`) to see the server logs of failing tests.

## Adding tests

- Add a test to the module for the controller, using `crate::api()` for a memory-only client.
- Call the API with its full URL (e.g. `api.get("http://v1.rest.api/commands")`): the client uses AntTP as its proxy, as
  browsers do. A path alone (e.g. `/<address>/file.txt`) is content on AntTP's own address.
- Write multi-step scenarios (create, then read back, update and read again).
- Use `common::unique_name` for names, as tests run in parallel against the same server.
- Only read back data the test created: anything else misses the cache and goes to the network.
