"""Ready-made dlt sources for Agilitas-Mind connectors."""

from __future__ import annotations

from datetime import datetime, timezone
from pathlib import Path
from typing import Any

TEXT_SUFFIXES = {".md", ".markdown", ".txt"}


def folder_files(root: str, *, suffixes: set[str] | None = None, name: str = "files") -> Any:
    """A dlt resource: one row per text file under ``root`` (or just ``root``, when it is a file), and a tombstone for
    each file gone since the last run (tracked in the resource's dlt state).

    Rows: ``id`` (path relative to ``root``), ``title``, ``content``,
    ``folder``, ``updated_at`` and ``_deleted`` (dlt's ``hard_delete``).
    Unchanged files (same modification time) are skipped.
    """
    import dlt

    wanted = {s.lower() for s in (suffixes or TEXT_SUFFIXES)}

    @dlt.resource(
        name=name,
        primary_key="id",
        write_disposition="merge",
        columns={"_deleted": {"data_type": "bool", "hard_delete": True}},
    )
    def files():
        target = Path(root).resolve()
        if not target.exists():
            raise FileNotFoundError(f"not found: {target}")
        # A single file syncs just that file; a folder syncs its text files.
        base = target.parent if target.is_file() else target
        candidates = [target] if target.is_file() else sorted(p for p in base.rglob("*") if p.is_file() and p.suffix.lower() in wanted)
        state = dlt.current.resource_state()
        seen: dict[str, float] = state.get("mtimes", {})
        now: dict[str, float] = {}
        for path in candidates:
            rel = path.relative_to(base).as_posix()
            mtime = path.stat().st_mtime
            now[rel] = mtime
            if seen.get(rel) == mtime:
                continue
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

    return files()
