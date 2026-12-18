#!/bin/sh
# Runs the upload tests on a devnet of their own, which is removed afterwards, even if they fail.
# Arguments are passed to the test binary, e.g. `devnet/test.sh publish_pointer --nocapture`.
set -eu
cd "$(dirname "$0")/.."

# a different name from a devnet started by hand, which is left alone
export COMPOSE_PROJECT_NAME=anttp-devnet-test
export ANTTP_TEST_DEVNET_MANIFEST="$PWD/target/devnet-test-manifest.json"
# never run on a public network, whatever is set in the shell
unset ANTTP_TEST_EVM_NETWORK ANTTP_TEST_WALLET_KEY

# optimise dependencies, as CI does: unoptimised cryptography is slow
run_tests() {
  cargo test --config 'profile.dev.package."*".opt-level=3' --test http_paid "$@"
}

# build first, so that a test that does not compile fails before a devnet is started
run_tests --no-run
trap 'docker compose -f devnet/compose.yml down; rm -f "$ANTTP_TEST_DEVNET_MANIFEST"' EXIT
trap 'exit 130' INT TERM
devnet/start.sh "$ANTTP_TEST_DEVNET_MANIFEST"
run_tests -- --ignored --test-threads 1 "$@"
