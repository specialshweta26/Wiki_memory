"""Make a small OpenAPI file for agent platforms that import tools from OpenAPI.

Memoryx serves OpenAPI 3.1 with ~40 operations. Some platforms accept only
OpenAPI 3.0 (for example Amazon Bedrock agent action groups) or work best with
a few, well-described operations (Microsoft Copilot Studio, Google Vertex AI
Agent Builder, Dify, custom GPT actions). This keeps the operations you pick,
converts to 3.0.3, sets your server URL, and drops unused schemas.

    python openapi_subset.py --server https://memoryx.onrender.com -o memoryx-agent-tools.json
    python openapi_subset.py --ops searchMemories,addMemory,memoryContext --openapi-31

Standard library only.
"""

from __future__ import annotations

import argparse
import copy
import json
import sys
import urllib.request
from typing import Any

# The calls an agent needs: both brains, read and write.
DEFAULT_OPS = [
    "memoryContext",       # user brain → prompt-ready text
    "searchMemories",      # user brain → search
    "addMemory",           # user brain → remember / capture a turn
    "searchSources",       # organisation brain → document passages
    "searchGraph",         # organisation brain → knowledge-graph facts
    "orgSearchMemories",   # organisation brain → approved shared memory
    "orgAddMemory",        # organisation brain → propose
]


def load(source: str) -> dict[str, Any]:
    if source.startswith(("http://", "https://")):
        with urllib.request.urlopen(source, timeout=30) as response:  # noqa: S310 (user-given URL)
            return json.load(response)
    with open(source, encoding="utf-8") as handle:
        return json.load(handle)


def to_30(node: Any) -> Any:
    """OpenAPI 3.1 schema keywords → 3.0: type lists with null → nullable, const → enum."""
    if isinstance(node, list):
        return [to_30(item) for item in node]
    if not isinstance(node, dict):
        return node
    out = {key: to_30(value) for key, value in node.items()}
    kind = out.get("type")
    if isinstance(kind, list):
        others = [k for k in kind if k != "null"]
        if "null" in kind:
            out["nullable"] = True
        if len(others) == 1:
            out["type"] = others[0]
        else:
            out.pop("type")
            out["oneOf"] = [{"type": k} for k in others]
    if "const" in out:
        out["enum"] = [out.pop("const")]
    return out


def refs(node: Any) -> set[str]:
    found: set[str] = set()
    if isinstance(node, dict):
        ref = node.get("$ref")
        if isinstance(ref, str) and ref.startswith("#/components/schemas/"):
            found.add(ref.rsplit("/", 1)[1])
        for value in node.values():
            found |= refs(value)
    elif isinstance(node, list):
        for value in node:
            found |= refs(value)
    return found


def subset(spec: dict[str, Any], ops: list[str], server: str, *, keep_31: bool = False) -> dict[str, Any]:
    paths: dict[str, Any] = {}
    seen: set[str] = set()
    for path, item in spec["paths"].items():
        for method, op in item.items():
            if op.get("operationId") in ops:
                op = copy.deepcopy(op)
                op.pop("security", None)
                paths.setdefault(path, {})[method] = op
                seen.add(op["operationId"])
    missing = [o for o in ops if o not in seen]
    if missing:
        raise SystemExit(f"Unknown operationId(s): {', '.join(missing)}")
    schemas = spec["components"]["schemas"]
    keep: set[str] = set()
    todo = refs(paths)
    while todo:
        name = todo.pop()
        if name not in keep:
            keep.add(name)
            todo |= refs(schemas[name]) - keep
    out: dict[str, Any] = {
        "openapi": "3.1.0" if keep_31 else "3.0.3",
        "info": {**spec["info"], "title": "Memoryx memory for agents", "description": spec["info"]["description"].split("\n\n")[0]},
        "servers": [{"url": server.rstrip("/") + "/api/v1/agent"}],
        "security": [{"apiKey": []}],
        "paths": paths,
        "components": {"securitySchemes": spec["components"]["securitySchemes"], "schemas": {k: schemas[k] for k in sorted(keep)}},
    }
    return out if keep_31 else to_30(out)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--server", default="https://memoryx.onrender.com", help="your Memoryx address")
    parser.add_argument("--spec", help="spec file or URL (default: <server>/api/v1/agent/openapi.json)")
    parser.add_argument("--ops", default=",".join(DEFAULT_OPS), help="comma-separated operationIds")
    parser.add_argument("--openapi-31", action="store_true", help="keep OpenAPI 3.1 (default converts to 3.0.3)")
    parser.add_argument("-o", "--out", help="output file (default: stdout)")
    args = parser.parse_args()
    spec = load(args.spec or args.server.rstrip("/") + "/api/v1/agent/openapi.json")
    result = subset(spec, [o.strip() for o in args.ops.split(",") if o.strip()], args.server, keep_31=args.openapi_31)
    text = json.dumps(result, indent=2) + "\n"
    if args.out:
        with open(args.out, "w", encoding="utf-8") as handle:
            handle.write(text)
        print(f"wrote {args.out}: {sum(len(v) for v in result['paths'].values())} operations, OpenAPI {result['openapi']}", file=sys.stderr)
    else:
        sys.stdout.write(text)


if __name__ == "__main__":
    main()
