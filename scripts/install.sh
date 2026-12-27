#!/usr/bin/env bash
set -euo pipefail

# One-line installer for prebuilt muxpilot release binaries with SHA-256 verification.
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/themaker00001/muxpilot/main/scripts/install.sh | bash
#   MUXPILOT_VERSION=v0.2.0 ./scripts/install.sh

REPO="themaker00001/muxpilot"
VERSION="${MUXPILOT_VERSION:-latest}"
INSTALL_DIR="${MUXPILOT_INSTALL_DIR:-$HOME/.local/bin}"

OS="$(uname -s)"
ARCH="$(uname -m)"

case "${OS}:${ARCH}" in
  Linux:x86_64)  ASSET="muxpilot-linux-x86_64" ;;
  Linux:aarch64) ASSET="muxpilot-linux-arm64" ;;
  Darwin:arm64)  ASSET="muxpilot-darwin-arm64" ;;
  *)
    echo "Unsupported platform: ${OS}/${ARCH}. Build from source with: cargo build --release" >&2
    exit 1
    ;;
esac

if [ "${VERSION}" = "latest" ]; then
  BASE_URL="https://github.com/${REPO}/releases/latest/download"
else
  BASE_URL="https://github.com/${REPO}/releases/download/${VERSION}"
fi

TMPDIR="$(mktemp -d)"
trap 'rm -rf "${TMPDIR}"' EXIT

echo "Downloading ${ASSET} from ${BASE_URL}..."
curl -fsSL "${BASE_URL}/${ASSET}" -o "${TMPDIR}/${ASSET}"
curl -fsSL "${BASE_URL}/${ASSET}.sha256" -o "${TMPDIR}/${ASSET}.sha256"

echo "Verifying SHA-256 checksum..."
if command -v sha256sum >/dev/null 2>&1; then
  (cd "${TMPDIR}" && sha256sum -c "${ASSET}.sha256")
elif command -v shasum >/dev/null 2>&1; then
  (cd "${TMPDIR}" && shasum -a 256 -c "${ASSET}.sha256")
else
  echo "Error: neither sha256sum nor shasum found to verify checksum" >&2
  exit 1
fi

mkdir -p "${INSTALL_DIR}"
install -m 0755 "${TMPDIR}/${ASSET}" "${INSTALL_DIR}/muxpilot"
echo "Installed muxpilot to ${INSTALL_DIR}/muxpilot"
echo "Next: run 'muxpilot doctor' and 'muxpilot register --client claude'"
