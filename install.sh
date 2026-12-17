#!/usr/bin/env sh
set -eu

REPO="pedroblox-yt1/scenemap"
INSTALL_DIR="${SCENEMAP_INSTALL_DIR:-$HOME/.local/bin}"

info() {
  printf '%s\n' "$*"
}

err() {
  printf 'Error: %s\n' "$*" >&2
}

is_termux() {
  if [ -n "${PREFIX:-}" ] && [ -d "/data/data/com.termux" ]; then
    return 0
  fi
  if [ "$(uname -o 2>/dev/null || true)" = "Android" ]; then
    return 0
  fi
  return 1
}

if is_termux; then
  info "Detected Android Termux (Bionic libc)."
  info "Prebuilt Linux release binaries target glibc and do not run natively on Android Bionic."
  if command -v cargo >/dev/null 2>&1; then
    info "Building and installing scenemap natively with cargo..."
    cargo install --git "https://github.com/${REPO}" --locked
    info ""
    info "scenemap installed successfully via cargo."
    info "Next steps:"
    info "  scenemap --version"
    info "  scenemap mcp --print-config <claude|codex|cursor|agy|opencode|generic>"
    exit 0
  else
    err "cargo is not installed."
    info "Install Rust in Termux and build scenemap natively:"
    info "  pkg install rust"
    info "  cargo install --git https://github.com/${REPO} --locked"
    exit 1
  fi
fi

for cmd in curl tar; do
  if ! command -v "$cmd" >/dev/null 2>&1; then
    err "Required command '$cmd' was not found in PATH."
    exit 1
  fi
done

OS="$(uname -s)"
ARCH="$(uname -m)"

case "$OS" in
  Linux)
    case "$ARCH" in
      x86_64|amd64) TARGET="x86_64-unknown-linux-gnu" ;;
      aarch64|arm64) TARGET="aarch64-unknown-linux-gnu" ;;
      *)
        err "Unsupported Linux architecture: ${ARCH}"
        info "You can install from source instead: cargo install --git https://github.com/${REPO} --locked"
        exit 1
        ;;
    esac
    ;;
  Darwin)
    case "$ARCH" in
      x86_64|amd64) TARGET="x86_64-apple-darwin" ;;
      aarch64|arm64) TARGET="aarch64-apple-darwin" ;;
      *)
        err "Unsupported macOS architecture: ${ARCH}"
        info "You can install from source instead: cargo install --git https://github.com/${REPO} --locked"
        exit 1
        ;;
    esac
    ;;
  *)
    err "Unsupported operating system: ${OS}"
    info "On Windows, use PowerShell: irm https://raw.githubusercontent.com/${REPO}/main/install.ps1 | iex"
    info "Or install from source: cargo install --git https://github.com/${REPO} --locked"
    exit 1
    ;;
esac

if [ -n "${SCENEMAP_VERSION:-}" ]; then
  case "$SCENEMAP_VERSION" in
    v*) VERSION="$SCENEMAP_VERSION" ;;
    *) VERSION="v${SCENEMAP_VERSION}" ;;
  esac
else
  VERSION="$(curl -fsSL -H "Accept: application/vnd.github+json" \
    "https://api.github.com/repos/${REPO}/releases/latest" \
    | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' \
    | head -n 1)"
  if [ -z "$VERSION" ]; then
    err "Could not resolve the latest scenemap release tag from GitHub."
    info "Set SCENEMAP_VERSION (e.g. SCENEMAP_VERSION=v0.1.1) or install from source:"
    info "  cargo install --git https://github.com/${REPO} --locked"
    exit 1
  fi
fi

ARCHIVE="scenemap-${VERSION}-${TARGET}.tar.gz"
BASE_URL="https://github.com/${REPO}/releases/download/${VERSION}"

TMP_DIR="$(mktemp -d)"
cleanup() {
  rm -rf "$TMP_DIR"
}
trap cleanup EXIT INT TERM

info "Downloading scenemap ${VERSION} (${TARGET})..."
curl -fsSL "${BASE_URL}/${ARCHIVE}" -o "${TMP_DIR}/${ARCHIVE}"
curl -fsSL "${BASE_URL}/SHA256SUMS.txt" -o "${TMP_DIR}/SHA256SUMS.txt"

if command -v sha256sum >/dev/null 2>&1 || command -v shasum >/dev/null 2>&1; then
  EXPECTED_HASH="$(awk -v file="$ARCHIVE" '$2 == file || $2 == "*" file { print $1; exit }' "${TMP_DIR}/SHA256SUMS.txt")"
  if [ -z "$EXPECTED_HASH" ]; then
    err "Checksum entry for ${ARCHIVE} not found in SHA256SUMS.txt."
    exit 1
  fi
  if command -v sha256sum >/dev/null 2>&1; then
    ACTUAL_HASH="$(sha256sum "${TMP_DIR}/${ARCHIVE}" | awk '{ print $1 }')"
  else
    ACTUAL_HASH="$(shasum -a 256 "${TMP_DIR}/${ARCHIVE}" | awk '{ print $1 }')"
  fi
  if [ "$ACTUAL_HASH" != "$EXPECTED_HASH" ]; then
    err "SHA-256 checksum mismatch for ${ARCHIVE}."
    err "Expected: ${EXPECTED_HASH}"
    err "Actual:   ${ACTUAL_HASH}"
    exit 1
  fi
  info "Verified SHA-256 checksum."
else
  info "Warning: neither sha256sum nor shasum found; skipping checksum verification."
fi

tar -xzf "${TMP_DIR}/${ARCHIVE}" -C "$TMP_DIR"

if [ ! -f "${TMP_DIR}/scenemap" ]; then
  err "Extracted archive did not contain 'scenemap' binary."
  exit 1
fi

mkdir -p "$INSTALL_DIR"
cp "${TMP_DIR}/scenemap" "${INSTALL_DIR}/scenemap"
chmod +x "${INSTALL_DIR}/scenemap"

info ""
info "Installed scenemap ${VERSION} to ${INSTALL_DIR}/scenemap"

case ":${PATH:-}:" in
  *":${INSTALL_DIR}:"*) ;;
  *)
    info ""
    info "Note: ${INSTALL_DIR} is not currently in your PATH."
    info "Add it to your shell profile:"
    info "  export PATH=\"${INSTALL_DIR}:\$PATH\""
    ;;
esac

info ""
info "Next steps:"
info "  scenemap --version"
info "  scenemap mcp --print-config <claude|codex|cursor|agy|opencode|generic>"
