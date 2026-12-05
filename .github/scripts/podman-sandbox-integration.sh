#!/usr/bin/env bash
set -euo pipefail

image=localhost/picogent-sandbox-test:ci
rootfs=$(mktemp -d "${RUNNER_TEMP:?}/picogent-sandbox-rootfs.XXXXXX")
archive="${RUNNER_TEMP}/picogent-sandbox-rootfs.tar"
state=$(mktemp -d "${RUNNER_TEMP}/picogent-sandbox-state.XXXXXX")
cleanup() {
  rm -rf -- "$rootfs"
  rm -rf -- "$state"
  rm -f -- "$archive"
}
trap cleanup EXIT

mkdir -p "$rootfs/bin"
cp "$(command -v busybox)" "$rootfs/bin/busybox"
ln -s busybox "$rootfs/bin/sh"
tar -C "$rootfs" -cf "$archive" .
podman import "$archive" "$image" >/dev/null

export PICOGENT_PODMAN_TEST_IMAGE="$image"
export PICOGENT_STATE="$state"
cargo build --locked -p picogent --bin picogent-sandbox-proxy
cargo test --locked -p picogent --lib \
  container_sandbox::tests::rootless_podman_enforces_workspace_policy_and_brokered_http_egress \
  -- --ignored --exact
