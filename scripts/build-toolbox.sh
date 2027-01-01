#!/bin/sh
# Builds the toolbox for Linux containers of both architectures, as static
# binaries, into one directory: the one `sandbox.toolboxDir` names.
#
#   scripts/build-toolbox.sh [directory]        default: target/toolbox-dist
set -eu
cd "$(dirname "$0")/.."
out=${1:-target/toolbox-dist}
mkdir -p "$out"
# Rust's name for the architecture, then Docker's.
for pair in x86_64:amd64 aarch64:arm64; do
  triple="${pair%%:*}-unknown-linux-musl"
  cargo build --locked --profile toolbox -p milyan-toolbox --target "$triple"
  cp "target/$triple/toolbox/milyan-toolbox" "$out/milyan-toolbox-${pair##*:}"
done
ls -l "$out"
