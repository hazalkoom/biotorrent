#!/usr/bin/env bash
set -euo pipefail

ROOT="$(git rev-parse --show-toplevel 2>/dev/null || (cd "$(dirname "$0")/.." && pwd))"
cd "$ROOT"

VERSION="$(cargo metadata --no-deps --format-version 1 | python3 -c 'import json,sys; d=json.load(sys.stdin); print(d["packages"][0]["version"])')"
STAGE="dist/rustorrent-${VERSION}-linux-x86_64"
ARCHIVE="dist/rustorrent-${VERSION}-linux-x86_64.zip"

cargo build --release --locked

rm -rf "$STAGE" "$ARCHIVE"
mkdir -p "$STAGE"
cp target/release/rustorrent "$STAGE/rustorrent"
chmod +x "$STAGE/rustorrent"
cp README.md "$STAGE/README.md"
"$STAGE/rustorrent" --print-desktop-entry > "$STAGE/rustorrent.desktop"

(cd dist && python3 -c '
import os, sys, zipfile
stage = sys.argv[1]
archive = sys.argv[2]
with zipfile.ZipFile(archive, "w", zipfile.ZIP_DEFLATED) as zf:
    for root, _, files in os.walk(stage):
        for fn in sorted(files):
            full = os.path.join(root, fn)
            zi = zipfile.ZipInfo.from_file(full, full)
            st = os.stat(full)
            zi.external_attr = (st.st_mode & 0xFFFF) << 16
            with open(full, "rb") as f:
                zf.writestr(zi, f.read())
' "$(basename "$STAGE")" "$(basename "$ARCHIVE")")
(cd dist && sha256sum "$(basename "$ARCHIVE")" > SHA256SUMS-linux.txt)
echo "Packaged: $ARCHIVE"
