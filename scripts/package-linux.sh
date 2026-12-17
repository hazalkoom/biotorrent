#!/usr/bin/env bash
set -euo pipefail

ROOT="$(git rev-parse --show-toplevel 2>/dev/null || (cd "$(dirname "$0")/.." && pwd))"
cd "$ROOT"

VERSION="$(cargo metadata --no-deps --format-version 1 | python3 -c 'import json,sys; d=json.load(sys.stdin); print(d["packages"][0]["version"])')"
STAGE="dist/rustorrent-${VERSION}-linux-x86_64"
ARCHIVE="dist/rustorrent-${VERSION}-linux-x86_64.tar.gz"

cargo build --release --locked

rm -rf "$STAGE"
mkdir -p "$STAGE"
cp target/release/rustorrent "$STAGE/rustorrent"
cp README.md "$STAGE/README.md"
"$STAGE/rustorrent" --print-desktop-entry > "$STAGE/rustorrent.desktop"

tar -C dist -czf "$ARCHIVE" "$(basename "$STAGE")"
(cd dist && sha256sum "$(basename "$ARCHIVE")" > SHA256SUMS.txt)
echo "Packaged: $ARCHIVE"
