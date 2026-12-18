#!/bin/sh
# Starts a new devnet, replacing any running one, and saves its manifest for --devnet-manifest.
set -eu
cd "$(dirname "$0")"
manifest=${1:-../target/devnet-manifest.json}
mkdir -p "$(dirname "$manifest")"
# left over from an earlier devnet, which it can no longer connect to
rm -f "$manifest"
docker compose up --build --force-recreate --wait
# through a pipe, as Docker's snap package cannot write to files in some directories
docker compose exec -T devnet cat /home/devnet/devnet-manifest.json | cat > "$manifest"
test -s "$manifest" || { echo "The devnet gave no manifest" >&2; exit 1; }
echo "Connect to the devnet with: --devnet-manifest $(realpath "$manifest")"
