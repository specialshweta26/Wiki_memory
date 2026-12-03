"""Sync a folder of Markdown / text notes into Agilitas-Mind with dlt.

    pip install -e "sdk/python[dlt]"
    LLM_WIKI_API_BASE_URL=http://127.0.0.1:8080 LLM_WIKI_API_TOKEN=lwk_... LLM_WIKI_PROJECT_ID=<project id> \\
        python sdk/python/examples/dlt_sync_folder.py ./notes --connector notes

Run it again whenever the folder changes: new and edited files are synced
(and ingested into the wiki), unchanged ones are skipped by dlt, and files
deleted from the folder are sent as tombstones, so the server removes them
with the wiki pages, passages and graph facts built from them.

Any other dlt source works the same way: give its resource a primary key,
``write_disposition="merge"`` and a ``hard_delete`` column for removals, and
pass ``destination=agilitas_mind(connector=...)``.
"""

from __future__ import annotations

import argparse
import json
from datetime import datetime, timezone
from pathlib import Path

import dlt

from llmwiki.dlt import agilitas_mind

TEXT_SUFFIXES = {".md", ".markdown", ".txt"}


@dlt.resource(
    name="files",
    primary_key="id",
    write_disposition="merge",
    columns={"_deleted": {"data_type": "bool", "hard_delete": True}},
)
def note_files(root: str):
    """One row per text file; a tombstone for each file gone since the last run."""
    base = Path(root).resolve()
    state = dlt.current.resource_state()
    seen: dict[str, float] = state.get("mtimes", {})
    now: dict[str, float] = {}
    for path in sorted(p for p in base.rglob("*") if p.is_file() and p.suffix.lower() in TEXT_SUFFIXES):
        rel = path.relative_to(base).as_posix()
        mtime = path.stat().st_mtime
        now[rel] = mtime
        if seen.get(rel) == mtime:
            continue  # unchanged since the last run
        folder = path.parent.relative_to(base).as_posix()
        yield {
            "id": rel,
            "title": path.stem.replace("-", " ").replace("_", " "),
            "content": path.read_text(encoding="utf-8", errors="replace"),
            "folder": "" if folder == "." else folder,
            "updated_at": datetime.fromtimestamp(mtime, tz=timezone.utc),
            "_deleted": False,
        }
    for gone in sorted(set(seen) - set(now)):
        yield {"id": gone, "_deleted": True}
    state["mtimes"] = now


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("folder")
    parser.add_argument("--connector", default="notes", help="lowercase name; files land in raw/sources/<connector>/files/")
    parser.add_argument("--pipelines-dir", default=".dlt-agilitas", help="keep this between runs (it holds dlt's state)")
    args = parser.parse_args()

    destination = agilitas_mind(
        connector=args.connector,
        on_result=lambda result: print(json.dumps({"table": result.get("table"), **result.get("summary", {})})),
    )
    pipeline = dlt.pipeline(f"agilitas_{args.connector}", destination=destination, pipelines_dir=args.pipelines_dir)
    info = pipeline.run(note_files(args.folder))
    print(info)


if __name__ == "__main__":
    main()
