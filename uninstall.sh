#!/bin/sh
# Retrofetch uninstaller for macOS and Linux.
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/ve3dy/retrofetch/master/uninstall.sh | sh
#
# Environment variables:
#   RETROFETCH_HOME      Install directory (default: ~/.local/share/retrofetch).
#   RETROFETCH_BIN_DIR   Symlink directory (default: ~/.local/bin).

set -eu

INSTALL_DIR="${RETROFETCH_HOME:-${XDG_DATA_HOME:-$HOME/.local/share}/retrofetch}"
BIN_DIR="${RETROFETCH_BIN_DIR:-$HOME/.local/bin}"

say() {
    printf '%s\n' "$*"
}

removed=0

if [ -L "$BIN_DIR/retrofetch" ] || [ -f "$BIN_DIR/retrofetch" ]; then
    rm -f "$BIN_DIR/retrofetch"
    say "Removed $BIN_DIR/retrofetch"
    removed=1
fi

if [ -d "$INSTALL_DIR" ]; then
    rm -rf "$INSTALL_DIR"
    say "Removed $INSTALL_DIR"
    removed=1
fi

if [ "$removed" -eq 0 ]; then
    say "Retrofetch was not found in $BIN_DIR or $INSTALL_DIR."
else
    say "Retrofetch uninstalled. Your ROMs, BIOS, and config files were not touched."
fi
