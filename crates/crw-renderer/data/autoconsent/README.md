# Vendored autoconsent bundle

Two files from the npm package `@duckduckgo/autoconsent` 19.4.0, gzip-compressed
(`gzip -9 -n`, lossless) and otherwise unmodified:

- `autoconsent.playwright.js.gz`: `dist/autoconsent.playwright.js`
  (sha256 of the uncompressed file: `e3ce94bb3c7726db7cf38e79573fbd0f4a0719c8b1995862bb8272016e812ea4`)
- `compact-rules.json.gz`: `rules/compact-rules.json`
  (sha256 of the uncompressed file: `8b3118abd3775cc2275c3e10cff533dd9794cd6e6497632fc612c7d9274e7074`)

- Version: 19.4.0
- npm integrity of the tarball: `sha512-QPwKB8avH4uhwkKK7JS2Dvrm+GM/6tayRl4yRUL2M01kvTkQ65bzdrAyJ8V89LMSoeCIQ7xO/TLYg2GImDSjug==`
- Upstream: https://github.com/duckduckgo/autoconsent (tag `v19.4.0`)
- Source Code Form (the TypeScript in `lib/`, `rules/`, `playwright/`) is
  available from the upstream repository at that tag, and from the npm tarball.
- Licence: MPL-2.0, text in `LICENSE-MPL-2.0` (copied from the tarball). The two
  files stay under MPL-2.0 (file-level copyleft). The bootstrap and the Rust code
  that load them are AGPL-3.0. Do not patch the vendored files; configure them
  through the bootstrap in `src/consent.rs`.

Refresh with `scripts/update-autoconsent.sh VERSION`.
