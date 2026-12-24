#!/usr/bin/env bash
set -euo pipefail

image=localhost/zij-sandbox-test:ci
original_home=${HOME:?}
cargo_home=${CARGO_HOME:-"$original_home/.cargo"}
rustup_home=${RUSTUP_HOME:-"$original_home/.rustup"}
rootfs=$(mktemp -d "${RUNNER_TEMP:?}/zij-sandbox-rootfs.XXXXXX")
archive="${RUNNER_TEMP}/zij-sandbox-rootfs.tar"
state=$(mktemp -d "${RUNNER_TEMP}/zij-sandbox-state.XXXXXX")
podman_home=$(mktemp -d "${RUNNER_TEMP}/zij-sandbox-home.XXXXXX")
cleanup() {
  containers=()
  mapfile -t containers < <(podman ps --all --quiet 2>/dev/null || true)
  if ((${#containers[@]} > 0)); then
    podman rm --force "${containers[@]}" >/dev/null 2>&1 || true
  fi
  podman system reset --force >/dev/null 2>&1 || true
  rm -rf -- "$rootfs"
  rm -rf -- "$state"
  rm -rf -- "$podman_home"
  rm -f -- "$archive"
}
trap cleanup EXIT

export HOME="$podman_home"
export CARGO_HOME="$cargo_home"
export RUSTUP_HOME="$rustup_home"
export PATH="$cargo_home/bin:$PATH"

mkdir -p "$rootfs/bin"
cp "$(command -v busybox)" "$rootfs/bin/busybox"
ln -s busybox "$rootfs/bin/sh"
tar -C "$rootfs" -cf "$archive" .
podman import "$archive" "$image" >/dev/null

export ZIJ_PODMAN_TEST_IMAGE="$image"
export ZIJ_STATE="$state"
cargo build --locked -p zij --bin zij-sandbox-proxy
cargo test --locked -p zij --lib \
  container_sandbox::tests::rootless_podman_enforces_workspace_policy_and_brokered_http_egress \
  -- --ignored --exact
