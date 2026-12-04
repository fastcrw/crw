# Bundled filter data

## easyprivacy.txt.gz

EasyPrivacy, the tracking-protection list maintained by The EasyList authors,
gzip-compressed and otherwise unmodified.

- Source: https://easylist.to/easylist/easyprivacy.txt
- Licence: dual GPLv3-or-later or CC BY-SA 3.0; bundled here under
  GPLv3-or-later, text in `LICENSE-GPL-3.0`. Upstream terms:
  https://easylist.to/pages/licence.html
- Version: the `! Version:` line at the top of the decompressed file.

Chrome renders use its host-anchored network rules to fail third-party
script, XHR and fetch requests from the main frame that carry tracking, never
the page's own document or its first-party requests; path-only, hosting
platform, wildcard-host and redirect rules are skipped at load (see
`src/blocklist.rs`). Refresh it with
`scripts/update-easyprivacy.sh`.
