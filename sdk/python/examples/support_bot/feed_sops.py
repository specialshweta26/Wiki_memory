"""Feed SOPs into the organisation brain.

Sends every Markdown file in a folder to a Memoryx project. The server stores
them as sources, and the ingest workers build the wiki pages and the
knowledge graph from them; agents then find them with search_sources /
search_wiki / search_knowledge_graph, cited by file.

It is a full load and safe to re-run: unchanged SOPs are skipped, edited
ones are ingested again, and SOPs removed from the folder are removed from
the project (with the wiki pages built from them). Run it whenever the SOPs
change, e.g. from CI when the SOP repository changes.

    export LLM_WIKI_API_BASE_URL=https://memoryx.onrender.com
    export LLM_WIKI_API_TOKEN=lwk_...           # needs knowledge:write on the SOP project
    export SOP_PROJECT_ID=ws_...                 # the organisation's support project
    python feed_sops.py sops/
"""

from __future__ import annotations

import argparse
import os
import sys
import uuid
from datetime import datetime, timezone
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from llmwiki import MemoryClient


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("folder", nargs="?", default=str(Path(__file__).parent / "sops"))
    parser.add_argument("--project", default=os.environ.get("SOP_PROJECT_ID", "current"))
    args = parser.parse_args()

    client = MemoryClient(base_url=os.environ.get("LLM_WIKI_API_BASE_URL", "https://memoryx.onrender.com"), project_id=args.project)
    docs = []
    for path in sorted(Path(args.folder).glob("*.md")):
        text = path.read_text(encoding="utf-8")
        title = next((line.lstrip("# ").strip() for line in text.splitlines() if line.startswith("# ")), path.stem)
        modified = datetime.fromtimestamp(path.stat().st_mtime, timezone.utc).isoformat()
        docs.append({"id": path.stem, "title": title, "content": text, "updatedAt": modified, "metadata": {"kind": "sop"}})
    if not docs:
        sys.exit(f"No .md files in {args.folder}")

    run = uuid.uuid4().hex
    result = client.sync_documents("sops", table="support", upserts=docs, run_id=run)
    finish = client.sync_finish("sops", table="support", run_id=run)
    print(f"Sent {len(docs)} SOPs to {args.project}: {result.get('summary')}")
    print(f"Removed SOPs no longer in the folder: {finish.get('summary', finish)}")
    print("The ingest workers now build wiki pages and graph facts from them (a few minutes).")


if __name__ == "__main__":
    main()
