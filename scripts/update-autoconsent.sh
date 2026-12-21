#!/usr/bin/env bash
# Refresh the vendored autoconsent files in crates/crw-renderer/data/autoconsent/.
#
# Usage: scripts/update-autoconsent.sh VERSION   (for example 19.4.0)
#
# Downloads the npm tarball, verifies it against the registry's dist.integrity
# (sha512), extracts it into a fresh temp dir, copies the two bundles plus the
# licence unmodified, gzips them deterministically (gzip -9 -n) and rewrites the
# README with the version and hashes. Nothing from the tarball is executed and
# nothing is built from source. Bumping the version is a manual PR that reruns
# the real-site check set.
set -euo pipefail

version=${1:?usage: update-autoconsent.sh VERSION}
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "bad version: $version" >&2; exit 1; }

root=$(git rev-parse --show-toplevel)
out="$root/crates/crw-renderer/data/autoconsent"
pkg="@duckduckgo/autoconsent"
registry="https://registry.npmjs.org/@duckduckgo%2fautoconsent/$version"

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
mkdir "$tmp/extract"

meta=$(curl --proto '=https' -fsSL --max-time 60 "$registry")
tarball=$(jq -er '.dist.tarball' <<<"$meta")
integrity=$(jq -er '.dist.integrity' <<<"$meta")
license=$(jq -er '.license' <<<"$meta")
[ "$license" = "MPL-2.0" ] || { echo "unexpected licence: $license" >&2; exit 1; }
[[ "$integrity" == sha512-* ]] || { echo "unexpected integrity: $integrity" >&2; exit 1; }

curl --proto '=https' -fsSL --max-time 120 -o "$tmp/pkg.tgz" "$tarball"
actual="sha512-$(openssl dgst -sha512 -binary "$tmp/pkg.tgz" | base64 -w0)"
[ "$actual" = "$integrity" ] || { echo "integrity mismatch: $actual != $integrity" >&2; exit 1; }

tar -xzf "$tmp/pkg.tgz" -C "$tmp/extract" --no-same-owner
pk="$tmp/extract/package"
for f in dist/autoconsent.playwright.js rules/compact-rules.json LICENSE; do
  [ -f "$pk/$f" ] || { echo "missing $f in tarball" >&2; exit 1; }
done

mkdir -p "$out"
gzip -9nc "$pk/dist/autoconsent.playwright.js" > "$out/autoconsent.playwright.js.gz"
gzip -9nc "$pk/rules/compact-rules.json" > "$out/compact-rules.json.gz"
cp "$pk/LICENSE" "$out/LICENSE-MPL-2.0"

js_sha=$(sha256sum "$pk/dist/autoconsent.playwright.js" | cut -d' ' -f1)
rules_sha=$(sha256sum "$pk/rules/compact-rules.json" | cut -d' ' -f1)

cat > "$out/README.md" <<README
# Vendored autoconsent bundle

Two files from the npm package \`$pkg\` $version, gzip-compressed
(\`gzip -9 -n\`, lossless) and otherwise unmodified:

- \`autoconsent.playwright.js.gz\`: \`dist/autoconsent.playwright.js\`
  (sha256 of the uncompressed file: \`$js_sha\`)
- \`compact-rules.json.gz\`: \`rules/compact-rules.json\`
  (sha256 of the uncompressed file: \`$rules_sha\`)

- Version: $version
- npm integrity of the tarball: \`$integrity\`
- Upstream: https://github.com/duckduckgo/autoconsent (tag \`v$version\`)
- Source Code Form (the TypeScript in \`lib/\`, \`rules/\`, \`playwright/\`) is
  available from the upstream repository at that tag, and from the npm tarball.
- Licence: MPL-2.0, text in \`LICENSE-MPL-2.0\` (copied from the tarball). The two
  files stay under MPL-2.0 (file-level copyleft). The bootstrap and the Rust code
  that load them are AGPL-3.0. Do not patch the vendored files; configure them
  through the bootstrap in \`src/consent.rs\`.

Refresh with \`scripts/update-autoconsent.sh VERSION\`.
README

echo "autoconsent $version vendored (integrity verified)"
