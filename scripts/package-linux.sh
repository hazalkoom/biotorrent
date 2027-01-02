#!/usr/bin/env bash
set -euo pipefail

ROOT="$(git rev-parse --show-toplevel 2>/dev/null || (cd "$(dirname "$0")/.." && pwd))"
cd "$ROOT"

VERSION="$(cargo metadata --no-deps --format-version 1 | python3 -c 'import json,sys; d=json.load(sys.stdin); print(d["packages"][0]["version"])')"
STAGE="dist/biotorrent-${VERSION}-linux-x86_64"
ARCHIVE="dist/biotorrent-${VERSION}-linux-x86_64.zip"

# Cargo configuration can move the executable while a stale default build remains.
BINARY="$(cargo build --release --locked --bin biotorrent --message-format=json-render-diagnostics | python3 -c '
import json, os, sys

binary = None
for line in sys.stdin:
    message = json.loads(line)
    if message.get("reason") != "compiler-artifact":
        continue
    target = message["target"]
    if target["name"] == "biotorrent" and "bin" in target["kind"] and message.get("executable"):
        if binary is not None:
            sys.exit("Cargo reported multiple biotorrent executables")
        binary = message["executable"]
if not binary:
    sys.exit("Cargo did not report a biotorrent executable")
if not os.path.isfile(binary):
    sys.exit(f"Missing biotorrent executable at {binary}")
if os.stat(binary).st_size == 0:
    sys.exit(f"Empty biotorrent executable at {binary}")
print(binary)
')"

rm -rf "$STAGE" "$ARCHIVE"
mkdir -p "$STAGE"
cp "$BINARY" "$STAGE/biotorrent"
chmod +x "$STAGE/biotorrent"
cp README.md "$STAGE/README.md"
if [[ -d browser-extension ]]; then
    mkdir -p "$STAGE/browser-extension-chromium" "$STAGE/browser-extension-firefox"
    cp -r browser-extension/src "$STAGE/browser-extension-chromium/src"
    cp -r browser-extension/icons "$STAGE/browser-extension-chromium/icons"
    cp browser-extension/manifest.chromium.json "$STAGE/browser-extension-chromium/manifest.json"
    cp -r browser-extension/src "$STAGE/browser-extension-firefox/src"
    cp -r browser-extension/icons "$STAGE/browser-extension-firefox/icons"
    cp browser-extension/manifest.firefox.json "$STAGE/browser-extension-firefox/manifest.json"
    cp browser-extension/README.md "$STAGE/browser-extension-README.md"
    cp browser-extension/PRIVACY.md "$STAGE/browser-extension-PRIVACY.md"
fi
"$STAGE/biotorrent" --print-desktop-entry > "$STAGE/biotorrent.desktop"

cat > "$STAGE/install-linux.sh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
DIR="$(cd "$(dirname "$0")" && pwd)"
if [[ ${XDG_DATA_HOME:-} != /* ]]; then
    export XDG_DATA_HOME="$HOME/.local/share"
fi
apps_dir="$XDG_DATA_HOME/applications"
bin_dir="$HOME/.local/bin"
mkdir -p "$bin_dir"
install -m 755 "$DIR/biotorrent" "$bin_dir/biotorrent"
# Use the installed path and the same legacy launcher migration as Settings.
"$bin_dir/biotorrent" --install-desktop-entry
"$bin_dir/biotorrent" --install-browser-hosts || true
command -v xdg-mime >/dev/null 2>&1 && xdg-mime default biotorrent.desktop application/x-bittorrent x-scheme-handler/magnet || true
command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database "$apps_dir" || true
echo "Installed BioTorrent to $bin_dir/biotorrent"
EOF
chmod +x "$STAGE/install-linux.sh"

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
python3 scripts/check-budgets.py size --file "$ARCHIVE" --max-mib 18.50
echo "Packaged: $ARCHIVE"
