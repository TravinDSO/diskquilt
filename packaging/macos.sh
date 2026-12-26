#!/bin/bash
# Builds DiskQuilt.app for Apple and Intel processors: packaging/macos.sh <output folder>
set -euo pipefail
cd "$(dirname "$0")/.."
out=$1
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
app="$out/DiskQuilt.app"
rustup target add aarch64-apple-darwin x86_64-apple-darwin
cargo build --locked --release --target aarch64-apple-darwin --target x86_64-apple-darwin
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
lipo -create -output "$app/Contents/MacOS/diskquilt" target/{aarch64,x86_64}-apple-darwin/release/diskquilt
sed "s/@VERSION@/$version/" packaging/Info.plist > "$app/Contents/Info.plist"

icons=$(mktemp -d)/icon.iconset
mkdir "$icons"
for size in 16 32 128 256 512; do
  sips -z $size $size packaging/icon.png --out "$icons/icon_${size}x$size.png" > /dev/null
  sips -z $((size * 2)) $((size * 2)) packaging/icon.png --out "$icons/icon_${size}x$size@2x.png" > /dev/null
done
iconutil -c icns "$icons" -o "$app/Contents/Resources/icon.icns"

# Apple processors only run signed programs. This is not a signature Apple knows.
codesign --force --sign - "$app"
codesign --verify --strict "$app"
ditto -c -k --keepParent "$app" "$out/DiskQuilt-macos.zip"
