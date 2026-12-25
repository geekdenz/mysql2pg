#!/usr/bin/env bash
# Runs cargo without giving build scripts, macros or tests access to this machine:
# only the sources are visible, read-only, and there is no network while they run.
#
#   scripts/sandbox-cargo.sh test --locked
#
# Dependencies are downloaded first, by a step that runs no code from them.
set -euo pipefail
cd "$(dirname "$0")/.."
image=rust:1.94.1-bookworm
sources=()
for path in Cargo.toml Cargo.lock src tests vendor config; do
  sources+=(-v "$PWD/$path:/app/$path:ro")
done
box=(docker run --rm --label m2ptest --cap-drop ALL --security-opt no-new-privileges --read-only
  --tmpfs /tmp:exec --memory 12g --pids-limit 2048 --cpus "${SANDBOX_CPUS:-8}" -w /app "${sources[@]}"
  -v m2ptest-cargo:/cargo -v m2ptest-target:/target -e CARGO_HOME=/cargo -e CARGO_TARGET_DIR=/target)
"${box[@]}" "$image" cargo fetch --locked --quiet
exec "${box[@]}" --network none -e CARGO_NET_OFFLINE=true "$image" cargo "$@"
