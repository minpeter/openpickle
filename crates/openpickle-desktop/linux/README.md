# OpenPickle on Linux & Omarchy

OpenPickle supports Linux (Wayland / X11) and [Omarchy](https://omarchy.org) (Arch Linux + Hyprland + Wayland) with the native GPUI desktop app (`openpickle`).

## What works on Linux / Omarchy

- **Native GPUI desktop app (`openpickle`)**:
  - Uses Linux system sans-serif / Korean fallback fonts (instead of macOS `.SystemUIFont`).
  - Sets Wayland `app_id = "openpickle"` for Hyprland window rules and dock grouping.
  - **Live Omarchy theme sync**: automatically reads `~/.local/state/omarchy/current/theme/colors.toml` (falling back to `~/.config/omarchy/current/theme/colors.toml`) for both dark and light Omarchy themes (`tokyo-night`, `catppuccin-latte`, `gruvbox`, `everforest`, `flexoki-light`, etc.), and repaints live when `omarchy theme set` runs. Set `OPENPICKLE_OMARCHY_THEME=off` to keep the default Figma dark palette.
  - **Kakao OAuth single-instance handoff**: registers `openpickle.desktop` with `xdg-mime` for `kakao41aae57a320049f89503212f8452b399://oauth` and forwards callbacks over a private `0600` Unix domain socket (`$XDG_RUNTIME_DIR/openpickle-kakao.sock`) to the running desktop instance — plus an in-app paste fallback if a browser blocks custom schemes.

## Quick install (source)

```sh
cargo build --release -p openpickle-desktop
./crates/openpickle-desktop/linux/install-omarchy.sh
```

## Arch Linux / Omarchy (`PKGBUILD`)

```sh
cd crates/openpickle-desktop/linux
makepkg -si
```
