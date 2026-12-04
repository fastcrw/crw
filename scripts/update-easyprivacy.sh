#!/usr/bin/env bash
# Refresh the bundled EasyPrivacy list (crates/crw-renderer/data/easyprivacy.txt.gz).
set -euo pipefail
root=$(git rev-parse --show-toplevel)
out="$root/crates/crw-renderer/data/easyprivacy.txt.gz"
tmp=$(mktemp)
trap 'rm -f "$tmp" "$tmp.gz"' EXIT
curl -fsSL --max-time 60 -o "$tmp" https://easylist.to/easylist/easyprivacy.txt
head -1 "$tmp" | grep -q '^\[Adblock Plus' || { echo "not an Adblock Plus list" >&2; exit 1; }
lines=$(wc -l < "$tmp")
[ "$lines" -ge 30000 ] || { echo "list too short ($lines lines), not replacing" >&2; exit 1; }
gzip -9nc "$tmp" > "$tmp.gz"
mv "$tmp.gz" "$out"
grep -m1 '^! Version:' "$tmp"
