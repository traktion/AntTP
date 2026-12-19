# Local Devnet

Runs a small Autonomi network in one Docker container, with a local chain (Anvil) for payments, so AntTP
can be tested without spending tokens. Nothing is installed on, or kept on, your machine.

It needs Docker with Compose, on Linux: AntTP connects to the container's own address, which Docker
Desktop on macOS and Windows does not make reachable.

## Running

```bash
devnet/start.sh
cargo run --release -- --devnet-manifest target/devnet-manifest.json
```

The first start builds the image, which takes a few minutes. Stop the devnet, deleting everything stored
on it, with:

```bash
docker compose -f devnet/compose.yml down
```

Each start makes a new, empty network with a new manifest, so restart AntTP too. See
[Connecting to a Devnet](../docs/configuration.md#connecting-to-a-devnet) for how AntTP uses the manifest.

## Testing

`devnet/test.sh` runs the network tests on a devnet of their own, then removes it. One started with
`devnet/start.sh` is left alone. See [the tests' README](../tests/README.md).

## Options

- `DEVNET_NODES`: number of nodes, 25 by default. A close group is 7 nodes, so use more than that.
- `devnet/start.sh <file>`: where to save the manifest, relative to `devnet/`.

## The manifest

`ant-devnet`, from the `ant-node` crate, writes the manifest, so it does not need to be made by hand. It
is JSON, with the bootstrap peers, and the payment chain's RPC URL, token and vault addresses and funded
wallet key. The key is Anvil's well-known test key: never send real tokens to it.

## Updating

When `ant-core` is updated in `Cargo.toml`, set `ANT_NODE_VERSION` in the `Dockerfile` to the `ant-node`
version it depends on.
