#!/bin/sh
set -eu

# Keep Picogent CI on the committed SDK snapshot used by this development
# branch until the matching Neurust release is published.
NEURUST_REVISION=9ff83b3a74c6176f7ea4364016f89821c31ba770
NEURUST_REPOSITORY=https://github.com/Immortal-Horizon/neurust.git

temp_root=${TMPDIR:-${RUNNER_TEMP:-/tmp}}
if command -v cygpath >/dev/null 2>&1; then
    temp_root=$(cygpath -u "$temp_root")
fi
neurust_checkout="$temp_root/picogent-neurust-$NEURUST_REVISION"

if [ ! -d "$neurust_checkout/.git" ]; then
    git clone --no-checkout "$NEURUST_REPOSITORY" "$neurust_checkout"
fi
git -C "$neurust_checkout" checkout --detach "$NEURUST_REVISION"

actual_revision=$(git -C "$neurust_checkout" rev-parse HEAD)
if [ "$actual_revision" != "$NEURUST_REVISION" ]; then
    echo "Neurust checkout mismatch: expected $NEURUST_REVISION, got $actual_revision" >&2
    exit 1
fi

host_patch="$(pwd)/.github/patches/neurust-host-rule-policy.patch"
git -C "$neurust_checkout" apply --unidiff-zero --check "$host_patch"
git -C "$neurust_checkout" apply --unidiff-zero "$host_patch"

neurust_path=$neurust_checkout
if command -v cygpath >/dev/null 2>&1; then
    neurust_path=$(cygpath -m "$neurust_checkout")
fi

mkdir -p .cargo
if [ -e .cargo/config.toml ]; then
    echo "refusing to replace existing .cargo/config.toml in CI workspace" >&2
    exit 1
fi
cat > .cargo/config.toml <<EOF
[patch.crates-io]
neurust = { path = "$neurust_path/crates/neurust" }
neurust-store = { path = "$neurust_path/crates/neurust-store" }
neurust-tools = { path = "$neurust_path/crates/neurust-tools" }
EOF

printf 'Using Neurust %s from %s\n' "$NEURUST_REVISION" "$neurust_checkout"
