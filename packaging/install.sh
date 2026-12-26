#!/bin/sh
# Optional: puts DiskQuilt in your applications menu. Run it from the unpacked folder.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
data=${XDG_DATA_HOME:-$HOME/.local/share}
mkdir -p "$HOME/.local/bin" "$data/applications" "$data/icons/hicolor/512x512/apps"
install -m 755 "$here/diskquilt" "$HOME/.local/bin/diskquilt"
install -m 644 "$here/diskquilt.png" "$data/icons/hicolor/512x512/apps/diskquilt.png"
sed "s|^Exec=.*|Exec=\"$HOME/.local/bin/diskquilt\" %f|" "$here/diskquilt.desktop" > "$data/applications/diskquilt.desktop"
echo "Installed. Start DiskQuilt from your applications menu, or run $HOME/.local/bin/diskquilt"
