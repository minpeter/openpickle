#!/bin/bash
# Builds OpenPickle (desktop GPUI app) for Linux and packages a tarball into target/linux/.
set -euo pipefail

cd "$(dirname "$0")/../../.."
linux_dir="crates/openpickle-desktop/linux"
version=$(cargo pkgid -p openpickle-desktop | sed 's/.*[#@]//')
out="target/linux"

target=${1:-}
if [[ -z "$target" ]]; then
  target=$(rustc -vV | sed -n 's/^host: //p')
  build_target=()
  bin_dir="target/release"
else
  build_target=(--target "$target")
  bin_dir="target/$target/release"
fi

case "$target" in
  x86_64-unknown-linux-gnu) arch=x86_64 ;;
  aarch64-unknown-linux-gnu) arch=arm64 ;;
  *)
    echo "unsupported Linux Rust target: $target" >&2
    exit 2
    ;;
esac

archive="$out/OpenPickle-$version-linux-$arch.tar.gz"
stage="$out/OpenPickle-$version-linux-$arch"

cargo build --locked --release -p openpickle-desktop ${build_target[@]+"${build_target[@]}"}

rm -rf "$stage"
mkdir -p "$stage/bin" "$stage/share/applications" "$stage/share/icons/hicolor/512x512/apps" "$stage/omarchy"

cp "$bin_dir/openpickle" "$stage/bin/openpickle"
chmod 755 "$stage/bin/openpickle"

cp "$linux_dir/openpickle.desktop" "$stage/share/applications/openpickle.desktop"
cp "crates/openpickle-desktop/macos/AppIcon.png" "$stage/share/icons/hicolor/512x512/apps/openpickle.png"
cp "$linux_dir/omarchy/theme-set-openpickle" "$stage/omarchy/theme-set-openpickle"
cp "$linux_dir/omarchy/openpickle.lua" "$stage/omarchy/openpickle.lua"
cp "$linux_dir/install-omarchy.sh" "$stage/install.sh"
cp "LICENSE" "$stage/LICENSE"
chmod 755 "$stage/omarchy/theme-set-openpickle" "$stage/install.sh"

mkdir -p "$out"
tar -C "$out" -czf "$archive" "$(basename "$stage")"
rm -rf "$stage"

echo "$archive"
