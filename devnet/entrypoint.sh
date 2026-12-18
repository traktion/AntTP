#!/bin/sh
# The nodes and Anvil listen on the container's own address, which the manifest gives to clients.
set -eu
address=$(hostname -I | cut -d' ' -f1)
# The base port is below the range that outgoing sockets use (from 32768). The default, a random port, can
# be in it, and a node then fails to start if a socket already has its port.
exec ant-devnet --nodes "$DEVNET_NODES" --base-port 20000 --enable-evm --host "$address" --serve-port 25000 \
  --manifest /home/devnet/devnet-manifest.json
