#!/bin/bash
# Installs OpenPickle into user XDG directories on Linux / Omarchy:
# - ~/.local/bin/openpickle
# - ~/.local/share/applications/openpickle.desktop + Kakao OAuth xdg-mime handler
# - Omarchy theme-set hook (~/.config/omarchy/hooks/theme-set.d/openpickle)
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BIN_DIR="${OPENPICKLE_BIN_DIR:-$HOME/.local/bin}"
DATA_HOME="${XDG_DATA_HOME:-$HOME/.local/share}"
CONFIG_HOME="${XDG_CONFIG_HOME:-$HOME/.config}"
STATE_HOME="${XDG_STATE_HOME:-$HOME/.local/state}"
KAKAO_SCHEME="x-scheme-handler/kakao41aae57a320049f89503212f8452b399"

# Support running from a system package (/usr/share/openpickle/omarchy),
# an unpacked release tarball, or the source repo.
SYSTEM_INSTALL=0
if [[ -f "$SCRIPT_DIR/theme-set-openpickle" && -x /usr/bin/openpickle && ! -d "$SCRIPT_DIR/bin" && ! -f "$SCRIPT_DIR/openpickle.desktop" ]]; then
  SYSTEM_INSTALL=1
  SRC_HOOK="$SCRIPT_DIR/theme-set-openpickle"
elif [[ -d "$SCRIPT_DIR/bin" ]]; then
  SRC_BIN="$SCRIPT_DIR/bin"
  SRC_DESKTOP="$SCRIPT_DIR/share/applications/openpickle.desktop"
  SRC_ICON="$SCRIPT_DIR/share/icons/hicolor/512x512/apps/openpickle.png"
  SRC_HOOK="$SCRIPT_DIR/omarchy/theme-set-openpickle"
else
  REPO_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"
  SRC_BIN="$REPO_ROOT/target/release"
  SRC_DESKTOP="$SCRIPT_DIR/openpickle.desktop"
  SRC_ICON="$REPO_ROOT/crates/openpickle-desktop/macos/AppIcon.png"
  SRC_HOOK="$SCRIPT_DIR/omarchy/theme-set-openpickle"
fi

if (( SYSTEM_INSTALL )); then
  if command -v xdg-mime >/dev/null 2>&1; then
    xdg-mime default openpickle.desktop "$KAKAO_SCHEME" || true
  fi
  echo "Registered Kakao OAuth URL handler for system-installed openpickle.desktop"
else
  mkdir -p "$BIN_DIR" "$DATA_HOME/applications" "$DATA_HOME/icons/hicolor/512x512/apps"

  if [[ -x "$SRC_BIN/openpickle" ]]; then
    install -m 755 "$SRC_BIN/openpickle" "$BIN_DIR/openpickle"
    echo "Installed $BIN_DIR/openpickle"
  else
    echo "openpickle binary not found in $SRC_BIN (build with: cargo build --release -p openpickle-desktop)" >&2
    exit 1
  fi

  if [[ -f "$SRC_ICON" ]]; then
    install -m 644 "$SRC_ICON" "$DATA_HOME/icons/hicolor/512x512/apps/openpickle.png"
  fi

  if [[ -f "$SRC_DESKTOP" ]]; then
    awk -v bin="$BIN_DIR/openpickle" '
      /^Exec=openpickle/ { sub(/^Exec=openpickle/, "Exec=" bin) }
      { print }
    ' "$SRC_DESKTOP" > "$DATA_HOME/applications/openpickle.desktop"
    if command -v xdg-mime >/dev/null 2>&1; then
      xdg-mime default openpickle.desktop "$KAKAO_SCHEME" || true
    fi
    if command -v update-desktop-database >/dev/null 2>&1; then
      update-desktop-database "$DATA_HOME/applications" 2>/dev/null || true
    fi
    echo "Registered openpickle.desktop and Kakao OAuth URL handler"
  fi
fi

# Install Omarchy theme-set hook when running on Omarchy.
if [[ -f "$SRC_HOOK" ]] && { [[ -d "$CONFIG_HOME/omarchy" ]] || [[ -d "$STATE_HOME/omarchy" ]] || command -v omarchy-hook-install >/dev/null 2>&1; }; then
  if command -v omarchy-hook-install >/dev/null 2>&1; then
    omarchy-hook-install theme-set "$SRC_HOOK" || true
  else
    mkdir -p "$CONFIG_HOME/omarchy/hooks/theme-set.d"
    install -m 755 "$SRC_HOOK" "$CONFIG_HOME/omarchy/hooks/theme-set.d/openpickle"
    echo "Installed Omarchy theme-set hook at $CONFIG_HOME/omarchy/hooks/theme-set.d/openpickle"
  fi
fi

echo "Done. Launch 'openpickle' to start the desktop app."
