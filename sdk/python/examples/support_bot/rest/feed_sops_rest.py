"""Load SOP Markdown files into the organisation brain, over the REST API.

    MEMORYX_URL=https://memoryx.onrender.com SOP_PROJECT_ID=ws_... \\
    MEMORYX_FEEDER_KEY=lwk_... python feed_sops_rest.py ../sops

Safe to re-run: unchanged SOPs are skipped, edited ones re-ingested, and SOPs
no longer in the folder removed.
"""

from __future__ import annotations

import os
import sys
import uuid
from datetime import datetime, timezone
from pathlib import Path

from memoryx_rest import Memoryx

folder = Path(sys.argv[1] if len(sys.argv) > 1 else Path(__file__).parent.parent / "sops")
api = Memoryx(os.environ["MEMORYX_FEEDER_KEY"])  # needs knowledge:write on the SOP project

docs = []
for path in sorted(folder.glob("*.md")):
    text = path.read_text(encoding="utf-8")
    title = next((line.lstrip("# ").strip() for line in text.splitlines() if line.startswith("# ")), path.stem)
    updated = datetime.fromtimestamp(path.stat().st_mtime, timezone.utc).isoformat()
    docs.append({"id": path.stem, "title": title, "content": text, "updatedAt": updated, "metadata": {"kind": "sop"}})
if not docs:
    sys.exit(f"No .md files in {folder}")

run = uuid.uuid4().hex
sent = api.sync_documents("sops", "support", docs, run)
removed = api.sync_finish("sops", "support", run)
print(f"Sent {len(docs)} SOPs: {sent.get('summary')}; removed: {removed.get('summary', removed)}")
print("The ingest worker indexes them in a few minutes.")
