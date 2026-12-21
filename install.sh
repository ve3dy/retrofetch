#!/bin/sh
# Retrofetch installer for macOS and Linux.
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/ve3dy/retrofetch/master/install.sh | sh
#
# Environment variables:
#   RETROFETCH_VERSION   Pin a release tag (e.g. v0.2.0). Defaults to latest.
#   RETROFETCH_HOME      Install directory (default: ~/.local/share/retrofetch).
#   RETROFETCH_BIN_DIR   Symlink directory (default: ~/.local/bin).
#
# Flags:
#   --version <tag>      Install a specific release tag.
#   --uninstall          Remove the installed binary and bundled assets.
#   -h, --help           Show this help message.

set -eu

REPO="ve3dy/retrofetch"
VERSION="${RETROFETCH_VERSION:-}"
INSTALL_DIR="${RETROFETCH_HOME:-${XDG_DATA_HOME:-$HOME/.local/share}/retrofetch}"
BIN_DIR="${RETROFETCH_BIN_DIR:-$HOME/.local/bin}"
UNINSTALL=0

say() {
    printf '%s\n' "$*"
}

err() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

usage() {
    cat <<'EOF'
Retrofetch installer for macOS and Linux

Usage:
  install.sh [--version <tag>] [--uninstall] [-h|--help]

Environment variables:
  RETROFETCH_VERSION   Pin a release tag (e.g. v0.2.0). Defaults to latest.
  RETROFETCH_HOME      Install directory (default: ~/.local/share/retrofetch).
  RETROFETCH_BIN_DIR   Symlink directory (default: ~/.local/bin).
EOF
}

while [ $# -gt 0 ]; do
    case "$1" in
        --version)
            [ $# -ge 2 ] || err "--version requires a value"
            VERSION="$2"
            shift 2
            ;;
        --uninstall)
            UNINSTALL=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            err "unknown option: $1 (run with --help for usage)"
            ;;
    esac
done

if [ "$UNINSTALL" -eq 1 ]; then
    if [ -L "$BIN_DIR/retrofetch" ] || [ -f "$BIN_DIR/retrofetch" ]; then
        rm -f "$BIN_DIR/retrofetch"
        say "Removed $BIN_DIR/retrofetch"
    fi
    if [ -d "$INSTALL_DIR" ]; then
        rm -rf "$INSTALL_DIR"
        say "Removed $INSTALL_DIR"
    fi
    say "Retrofetch uninstalled. Your ROMs, BIOS, and config files were not touched."
    exit 0
fi

if command -v curl >/dev/null 2>&1; then
    DOWNLOADER="curl"
elif command -v wget >/dev/null 2>&1; then
    DOWNLOADER="wget"
else
    err "curl or wget is required to download Retrofetch"
fi

command -v tar >/dev/null 2>&1 || err "tar is required to extract the release archive"

download_file() {
    url="$1"
    dest="$2"
    if [ "$DOWNLOADER" = "curl" ]; then
        curl -fsSL --retry 3 --retry-delay 1 -o "$dest" "$url"
    else
        wget -qO "$dest" "$url"
    fi
}

resolve_latest_tag() {
    latest_url="https://github.com/${REPO}/releases/latest"
    if [ "$DOWNLOADER" = "curl" ]; then
        resolved="$(curl -fsSLI -o /dev/null -w '%{url_effective}' "$latest_url")"
        tag="${resolved##*/tag/}"
    else
        tag="$(wget --max-redirect=0 -S -O /dev/null "$latest_url" 2>&1 | sed -n 's/^[[:space:]]*[Ll]ocation:[[:space:]]*.*\/tag\/\([^[:space:]\r]*\).*/\1/p' | head -n 1)"
    fi
    [ -n "$tag" ] && [ "$tag" != "$latest_url" ] || err "could not resolve latest Retrofetch release tag"
    printf '%s' "$tag"
}

detect_target() {
    os="$(uname -s)"
    arch="$(uname -m)"

    case "$os" in
        Darwin)
            os_label="macos"
            # Prefer native arm64 build when running under Rosetta 2.
            if [ "$arch" = "x86_64" ] && [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || echo 0)" = "1" ]; then
                arch="arm64"
            fi
            ;;
        Linux)
            os_label="linux"
            ;;
        MINGW*|MSYS*|CYGWIN*)
            err "detected Windows shell ($os). Run in PowerShell instead: irm https://raw.githubusercontent.com/${REPO}/master/install.ps1 | iex"
            ;;
        *)
            err "unsupported operating system: $os"
            ;;
    esac

    case "$arch" in
        arm64|aarch64) arch_label="arm64" ;;
        x86_64|amd64)  arch_label="x86_64" ;;
        *) err "unsupported CPU architecture: $arch" ;;
    esac

    printf '%s-%s' "$os_label" "$arch_label"
}

sha256_file() {
    file="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$file" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$file" | awk '{print $1}'
    elif command -v openssl >/dev/null 2>&1; then
        openssl dgst -sha256 "$file" | awk '{print $NF}'
    else
        err "no SHA-256 tool found (need sha256sum, shasum, or openssl)"
    fi
}

TARGET="$(detect_target)"

if [ -n "$VERSION" ]; then
    case "$VERSION" in
        v*) TAG="$VERSION" ;;
        *)  TAG="v$VERSION" ;;
    esac
else
    say "Checking latest Retrofetch release..."
    TAG="$(resolve_latest_tag)"
fi

case "$TAG" in
    v*[!0-9A-Za-z._-]*|"")
        err "invalid release tag: $TAG"
        ;;
esac

ASSET="retrofetch-${TAG}-${TARGET}.tar.gz"
BASE_URL="https://github.com/${REPO}/releases/download/${TAG}"

TMP_DIR="$(mktemp -d)"
cleanup() {
    rm -rf "$TMP_DIR"
}
trap cleanup EXIT INT TERM

say "Downloading Retrofetch ${TAG} (${TARGET})..."
if ! download_file "${BASE_URL}/${ASSET}" "${TMP_DIR}/${ASSET}"; then
    err "prebuilt archive ${ASSET} is not available for ${TAG}. Build from source instead: https://github.com/${REPO}#build-from-source"
fi

say "Verifying SHA-256 checksum..."
download_file "${BASE_URL}/SHA256SUMS.txt" "${TMP_DIR}/SHA256SUMS.txt" || err "failed to download SHA256SUMS.txt for ${TAG}"

EXPECTED_SHA="$(awk -v f="$ASSET" '$2 == f || $2 == "*" f { print tolower($1); exit }' "${TMP_DIR}/SHA256SUMS.txt")"
[ -n "$EXPECTED_SHA" ] || err "checksum entry for ${ASSET} not found in SHA256SUMS.txt"

ACTUAL_SHA="$(sha256_file "${TMP_DIR}/${ASSET}" | tr 'A-F' 'a-f')"
if [ "$ACTUAL_SHA" != "$EXPECTED_SHA" ]; then
    err "checksum mismatch for ${ASSET} (expected ${EXPECTED_SHA}, got ${ACTUAL_SHA})"
fi

tar -xzf "${TMP_DIR}/${ASSET}" -C "${TMP_DIR}"

STAGE_DIR="${TMP_DIR}/retrofetch-${TAG}-${TARGET}"
[ -f "${STAGE_DIR}/retrofetch" ] || err "unexpected archive layout: missing retrofetch binary"

mkdir -p "$(dirname "$INSTALL_DIR")" "$BIN_DIR"

NEW_DIR="${INSTALL_DIR}.tmp.$$"
rm -rf "$NEW_DIR"
mv "$STAGE_DIR" "$NEW_DIR"
chmod +x "${NEW_DIR}/retrofetch"

if [ "$(uname -s)" = "Darwin" ] && command -v xattr >/dev/null 2>&1; then
    xattr -dr com.apple.quarantine "$NEW_DIR" 2>/dev/null || true
fi

if [ -d "$INSTALL_DIR" ]; then
    OLD_DIR="${INSTALL_DIR}.old.$$"
    rm -rf "$OLD_DIR"
    mv "$INSTALL_DIR" "$OLD_DIR"
    mv "$NEW_DIR" "$INSTALL_DIR"
    rm -rf "$OLD_DIR"
else
    mv "$NEW_DIR" "$INSTALL_DIR"
fi

ln -sf "${INSTALL_DIR}/retrofetch" "${BIN_DIR}/retrofetch"

INSTALLED_VER="$("${BIN_DIR}/retrofetch" --version 2>/dev/null || true)"
say ""
say "Installed ${INSTALLED_VER:-Retrofetch ${TAG}} to ${BIN_DIR}/retrofetch"

case ":${PATH}:" in
    *":${BIN_DIR}:"*)
        say "Run 'retrofetch' to launch the TUI, or 'retrofetch --help' for CLI commands."
        ;;
    *)
        SHELL_NAME="$(basename "${SHELL:-sh}")"
        say ""
        say "${BIN_DIR} is not on your PATH. Add it with:"
        case "$SHELL_NAME" in
            zsh)
                say "  echo 'export PATH=\"${BIN_DIR}:\$PATH\"' >> ~/.zshrc && source ~/.zshrc"
                ;;
            bash)
                say "  echo 'export PATH=\"${BIN_DIR}:\$PATH\"' >> ~/.bashrc && source ~/.bashrc"
                ;;
            fish)
                say "  fish_add_path ${BIN_DIR}"
                ;;
            *)
                say "  export PATH=\"${BIN_DIR}:\$PATH\""
                ;;
        esac
        say ""
        say "Then run 'retrofetch' to launch the TUI."
        ;;
esac
