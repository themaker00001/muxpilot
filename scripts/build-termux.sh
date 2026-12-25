#!/usr/bin/env bash
set -euo pipefail

# Cross-compile muxpilot as a static ARM64 binary suitable for Android Termux
# or ARM64 Linux servers (Raspberry Pi, Oracle Cloud ARM, etc.).
#
# Prerequisites:
#   rustup target add aarch64-unknown-linux-musl
#   sudo apt-get install -y gcc-aarch64-linux-gnu musl-tools
#   (or build natively inside Termux with `pkg install rust tmux && cargo build --release`)

TARGET="${1:-aarch64-unknown-linux-musl}"
echo "Building muxpilot for target: ${TARGET}"
rustup target add "${TARGET}" || true
cargo build --release --target "${TARGET}"
ls -lh "target/${TARGET}/release/muxpilot"
