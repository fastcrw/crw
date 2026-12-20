#!/usr/bin/env python3
"""Generate the OpenAPI 3.0.3 spec from the canonical 3.1 spec.

docs/openapi.json is the source. docs/openapi-3.0.json and
crates/crw-server/openapi/openapi-3.0.json (served at GET /openapi-3.0.json,
for tools that do not read 3.1) are written from it, never edited by hand.

Usage:
  python3 scripts/openapi-downgrade.py          # rewrite both 3.0 copies
  python3 scripts/openapi-downgrade.py --check  # exit 1 if either copy is stale
"""

import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SOURCE = ROOT / "docs/openapi.json"
TARGETS = [
    ROOT / "docs/openapi-3.0.json",
    ROOT / "crates/crw-server/openapi/openapi-3.0.json",
]

# 3.1 (JSON Schema 2020-12) keywords with no 3.0 form. The spec does not use
# them today; failing here beats shipping a 3.0 file a 3.0 tool rejects.
UNSUPPORTED = {
    "$defs",
    "$schema",
    "prefixItems",
    "if",
    "then",
    "else",
    "dependentRequired",
    "dependentSchemas",
    "unevaluatedProperties",
    "unevaluatedItems",
    "contentMediaType",
    "contentEncoding",
    "propertyNames",
    "patternProperties",
    "webhooks",
    "jsonSchemaDialect",
}


def downgrade(node, path="#"):
    if isinstance(node, list):
        return [downgrade(v, f"{path}/{i}") for i, v in enumerate(node)]
    if not isinstance(node, dict):
        return node
    out = {}
    for key, value in node.items():
        here = f"{path}/{key}"
        if key in UNSUPPORTED:
            sys.exit(f"error: {here}: 3.1 keyword with no 3.0 form, extend {__file__}")
        if key == "type" and isinstance(value, list):
            types = [t for t in value if t != "null"]
            if len(types) != 1:
                sys.exit(f"error: {here}: only [T, null] type lists downgrade to 3.0")
            out["type"] = types[0]
            if "null" in value:
                out["nullable"] = True
        elif key == "const":
            out["enum"] = [value]
        elif key == "examples" and isinstance(value, list):
            sys.exit(
                f"error: {here}: schema-level examples has no 3.0 form, use example"
            )
        elif key in ("exclusiveMinimum", "exclusiveMaximum") and not isinstance(
            value, bool
        ):
            sys.exit(f"error: {here}: numeric {key} has no 3.0 form")
        else:
            out[key] = downgrade(value, here)
    return out


def render() -> str:
    spec = json.loads(SOURCE.read_text())
    if not spec.get("openapi", "").startswith("3.1"):
        sys.exit(f"error: {SOURCE} is not an OpenAPI 3.1 document")
    spec = downgrade(spec)
    spec["openapi"] = "3.0.3"
    return json.dumps(spec, indent=2, ensure_ascii=False) + "\n"


def main() -> int:
    expected = render()
    if "--check" not in sys.argv[1:]:
        for target in TARGETS:
            target.write_text(expected)
        return 0
    stale = [
        str(t.relative_to(ROOT))
        for t in TARGETS
        if not t.exists() or t.read_text() != expected
    ]
    if stale:
        print(f"error: stale OpenAPI 3.0 copy: {', '.join(stale)}", file=sys.stderr)
        print("       run: python3 scripts/openapi-downgrade.py", file=sys.stderr)
        return 1
    print("OpenAPI 3.0 copies match docs/openapi.json")
    return 0


if __name__ == "__main__":
    sys.exit(main())
