#!/bin/bash
# Builds an archive to unpack anywhere: packaging/linux.sh <output folder> <name>
set -euo pipefail
cd "$(dirname "$0")/.."
out=$1 name=$2
cargo build --locked --release
mkdir -p "$out/$name"
cp target/release/diskquilt LICENSE packaging/diskquilt.desktop packaging/install.sh "$out/$name/"
cp packaging/icon.png "$out/$name/diskquilt.png"
tar -czf "$out/$name.tar.gz" -C "$out" "$name"
