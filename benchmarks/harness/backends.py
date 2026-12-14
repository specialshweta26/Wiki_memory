"""
Extra memory backends for the benchmark harness
================================================

Each client exposes the same async interface as ``Mem0Client`` so the
LOCOMO runner can drive any of them unchanged:

    await client.add(messages, user_id, timestamp=...)
    await client.search(query, user_id, top_k=...)
    await client.finalize(user_id)      # after a conversation is ingested
    await client.delete_user(user_id)

Search results are dicts with ``memory``, ``score``, ``id`` and ``created_at``
(ISO date of the session the item came from), matching what
``format_search_results`` and the answer prompt expect.

Backends
--------
Every backend receives exactly the harness's add calls (``--chunk-size``
messages each); nothing is re-batched here.

- ``wiki``:   LLM Wiki (Wiki_memory) web app server, agent API
              (``/api/v1/agent/projects/{id}/memories``). Search returns
              extracted memories and the stored messages, merged by score.
- ``cognee``: Cognee library, in process. Each add call becomes one
              document; ``finalize`` runs ``cognify`` once per conversation.
              Search returns Cognee's GRAPH_COMPLETION context (only_context)
              followed by the top CHUNKS, so the harness's answerer writes the
              answer for every system.
"""

from __future__ import annotations

import asyncio
import logging
import os
import re
from collections import defaultdict
from datetime import datetime, timezone
from typing import Any

import aiohttp

logger = logging.getLogger(__name__)


def _iso(epoch: int | None) -> str:
    if epoch is None:
        return ""
    return datetime.fromtimestamp(epoch, tz=timezone.utc).isoformat()


class _Base:
    async def close(self) -> None:  # pragma: no cover - trivial
        pass

    async def __aenter__(self):
        return self

    async def __aexit__(self, *exc: Any) -> None:
        await self.close()

    async def get_user_profile(self, user_id: str) -> dict | None:
        return None


# =============================================================================
# LLM Wiki (web app server)
# =============================================================================


class WikiMemoryClient(_Base):
    """LLM Wiki web app server through its agent API (``lwk_`` key)."""

    def __init__(
        self,
        host: str | None = None,
        token: str | None = None,
        project_id: str | None = None,
        batch: int | None = None,
        max_retries: int = 6,
        timeout: float = 600.0,
        speaker_from_content: bool = True,
        keep_assistant: bool = False,
    ):
        # LOCOMO messages read "Speaker: text"; LongMemEval's are plain user /
        # assistant turns, where a leading "Note: ..." is not a speaker.
        self.speaker_from_content = speaker_from_content
        # Ask the app to keep assistant replies and remember what it said.
        self.keep_assistant = keep_assistant
        self.host = (host or os.getenv("LLM_WIKI_API_BASE_URL", "http://127.0.0.1:8080")).rstrip("/")
        self.token = token or os.environ["LLM_WIKI_API_TOKEN"]
        self.project = project_id or os.getenv("LLM_WIKI_PROJECT_ID", "current")
        self.max_retries = max_retries
        self.timeout = aiohttp.ClientTimeout(total=timeout)
        self._session: aiohttp.ClientSession | None = None
        # user_id -> (timestamp, pending messages); session id -> epoch
        self._pending: dict[str, tuple[int | None, list[dict]]] = {}
        self._session_epoch: dict[str, int | None] = {}

    @property
    def _base(self) -> str:
        return f"{self.host}/api/v1/agent/projects/{self.project}"

    async def _http(self) -> aiohttp.ClientSession:
        if self._session is None or self._session.closed:
            self._session = aiohttp.ClientSession(
                headers={"authorization": f"Bearer {self.token}", "content-type": "application/json"},
                timeout=self.timeout,
                connector=aiohttp.TCPConnector(limit=0),
            )
        return self._session

    async def close(self) -> None:
        if self._session and not self._session.closed:
            await self._session.close()

    async def _call(self, method: str, path: str, body: dict | None = None, params: dict | None = None) -> dict | None:
        session = await self._http()
        for attempt in range(self.max_retries):
            try:
                async with session.request(method, self._base + path, json=body, params=params) as resp:
                    if resp.status >= 500:
                        text = await resp.text()
                        raise RuntimeError(f"HTTP {resp.status}: {text[:200]}")
                    if resp.status >= 400:
                        logger.error("WIKI %s %s -> %d %s", method, path, resp.status, (await resp.text())[:300])
                        return None
                    return await resp.json()
            except Exception as exc:  # noqa: BLE001 - retry dropped model calls
                logger.warning("WIKI %s %s attempt %d/%d failed: %s", method, path, attempt + 1, self.max_retries, str(exc)[:200])
                if attempt < self.max_retries - 1:
                    await asyncio.sleep(min(60, 5 * 2**attempt))
        return None

    @staticmethod
    def _session_id(user_id: str, timestamp: int | None) -> str:
        return f"{user_id}-s{timestamp or 0}"

    async def _flush(self, user_id: str) -> dict | None:
        timestamp, messages = self._pending.pop(user_id, (None, []))
        if not messages:
            return {"results": []}
        session_id = self._session_id(user_id, timestamp)
        self._session_epoch[session_id] = timestamp
        # LOCOMO turns carry "Speaker: text"; the app stores the speaker as role.
        wire = []
        for m in messages:
            content = m["content"]
            speaker = m.get("role", "user")
            match = re.match(r"^(?:\[[^\]]*\]\s*)?([^:\[\]]{1,40}):\s", content) if self.speaker_from_content else None
            if match:
                speaker = match.group(1).strip()
            wire.append({"role": speaker, "content": content})
        body = {"messages": wire, "infer": True, "runId": user_id, "sessionId": session_id}
        if self.keep_assistant:
            body["assistant"] = True
        # When it was said: memories are dated by it (event time, recency and
        # "latest value" depend on it), not by when the benchmark ran.
        if timestamp is not None:
            body["timestamp"] = timestamp
        data = await self._call("POST", "/memories", body)
        return None if data is None else {"results": data.get("results") or []}

    async def add(self, messages: list[dict], user_id: str, observation_date: str | None = None,
                  timestamp: int | None = None, **_: Any) -> dict | None:
        """One harness add call is one memory call, as for every backend."""
        self._pending[user_id] = (timestamp, list(messages))
        return await self._flush(user_id)

    async def finalize(self, user_id: str) -> bool:
        return True

    async def search(self, query: str, user_id: str, top_k: int = 20, **_: Any) -> list[dict]:
        data = await self._call(
            "POST", "/memories/search",
            {"query": query, "runId": user_id, "limit": max(1, min(top_k, 100))},
        )
        if not data:
            return []
        out: list[dict] = []
        for m in data.get("memories") or []:
            out.append({
                "memory": m.get("content", ""),
                "score": m.get("score") or 0.0,
                "id": f"mem-{m.get('id')}",
                # When it was said; a resumed run has no session map, so the
                # server's observedAt (the same timestamp) stands in.
                "created_at": _iso(self._session_epoch.get(m.get("sessionId", ""))) or m.get("observedAt") or m.get("createdAt", ""),
            })
        for m in data.get("messages") or []:
            text = m.get("content", "")
            if m.get("context"):
                text = f"{text}\n  (in reply to: {m['context'][:200]})"
            out.append({
                "memory": text,
                "score": m.get("score") or 0.0,
                "id": f"msg-{m.get('id')}",
                "created_at": _iso(self._session_epoch.get(m.get("sessionId", ""))) or m.get("observedAt") or "",
            })
        out.sort(key=lambda r: r["score"], reverse=True)
        return out[:top_k]

    async def delete_user(self, user_id: str) -> bool:
        return (await self._call("DELETE", "/memories", params={"runId": user_id})) is not None


# =============================================================================
# Cognee (library, in process)
# =============================================================================


_LOCOMO_DATE = re.compile(r"\[(\d{1,2}:\d{2} [ap]m on \d{1,2} \w+, \d{4})\]")
_LONGMEMEVAL_DATE = re.compile(r"\[(\d{4})/(\d{2})/(\d{2}) \(\w+\) (\d{2}):(\d{2})\]")


def _date_in(text: str) -> str:
    """ISO date of the first session-date prefix in a text (LOCOMO or LongMemEval format)."""
    lme = _LONGMEMEVAL_DATE.search(text or "")
    if lme:
        y, m, d, hh, mm = (int(x) for x in lme.groups())
        return datetime(y, m, d, hh, mm, tzinfo=timezone.utc).isoformat()
    match = _LOCOMO_DATE.search(text or "")
    if not match:
        return ""
    for fmt in ("%I:%M %p on %d %B, %Y", "%I:%M %p on %d %b, %Y"):
        try:
            return datetime.strptime(match.group(1), fmt).replace(tzinfo=timezone.utc).isoformat()
        except ValueError:
            continue
    return ""


def _text(obj: Any) -> str:
    if obj is None:
        return ""
    if isinstance(obj, str):
        return obj
    if isinstance(obj, dict):
        for key in ("text", "content", "search_result", "context"):
            if obj.get(key):
                return _text(obj[key])
        return str(obj)
    if isinstance(obj, list):
        return "\n".join(_text(x) for x in obj)
    for attr in ("search_result", "text", "content"):
        value = getattr(obj, attr, None)
        if value is not None:
            return _text(value)
    return str(obj)


class CogneeClient(_Base):
    """Cognee: one dataset per conversation, one document per session."""

    def __init__(self, cognify_parallel: int | None = None, mode: str | None = None):
        import cognee  # noqa: F401 - fail early if missing
        from cognee import SearchType

        self._cognee = cognee
        self._mode = getattr(SearchType, mode or os.getenv("COGNEE_CONTEXT_MODE", "GRAPH_COMPLETION"))
        self._chunks = SearchType.CHUNKS
        self._docs: dict[str, dict[int, tuple[int | None, list[str]]]] = defaultdict(dict)
        self._cognify_sem = asyncio.Semaphore(cognify_parallel or int(os.getenv("COGNEE_PARALLEL", "3")))
        self._setup_lock = asyncio.Lock()
        self._ready = False

    @staticmethod
    def _dataset(user_id: str) -> str:
        return re.sub(r"[^A-Za-z0-9_]", "_", user_id)

    async def add(self, messages: list[dict], user_id: str, observation_date: str | None = None,
                  timestamp: int | None = None, **_: Any) -> dict | None:
        # One harness add call becomes one document, so Cognee receives the
        # same units as the other backends; cognify runs once at finalize.
        self._docs[user_id][len(self._docs[user_id])] = (timestamp, [m["content"] for m in messages])
        return {"results": []}

    async def finalize(self, user_id: str) -> bool:
        sessions = self._docs.pop(user_id, {})
        docs = ["\n".join(lines) for _, (_, lines) in sorted(sessions.items()) if lines]
        if not docs:
            return True
        name = self._dataset(user_id)
        # The first load creates Cognee's default user and stores; serialise it.
        async with self._setup_lock:
            first = not self._ready
            if first:
                await self._ingest(name, docs)
                self._ready = True
                return True
        await self._ingest(name, docs)
        return True

    async def _ingest(self, name: str, docs: list[str]) -> None:
        async with self._cognify_sem:
            for attempt in range(3):
                try:
                    await self._cognee.add(docs, dataset_name=name)
                    await self._cognee.cognify(datasets=[name])
                    logger.info("Cognee: cognified %s (%d sessions)", name, len(docs))
                    return
                except Exception as exc:  # noqa: BLE001
                    logger.warning("Cognee ingest %s attempt %d failed: %s", name, attempt + 1, str(exc)[:300])
                    if attempt == 2:
                        raise
                    await asyncio.sleep(10 * (attempt + 1))

    async def _search(self, query: str, name: str, query_type, **kw) -> list:
        for attempt in range(4):
            try:
                return await self._cognee.search(query, query_type=query_type, datasets=[name], **kw)
            except Exception as exc:  # noqa: BLE001
                logger.warning("Cognee search attempt %d failed: %s", attempt + 1, str(exc)[:200])
                await asyncio.sleep(5 * (attempt + 1))
        return []

    async def search(self, query: str, user_id: str, top_k: int = 20, **_: Any) -> list[dict]:
        name = self._dataset(user_id)
        context, chunks = await asyncio.gather(
            self._search(query, name, self._mode, only_context=True,
                         top_k=int(os.getenv("COGNEE_GRAPH_TOP_K", "10"))),
            self._search(query, name, self._chunks, top_k=top_k),
        )
        out: list[dict] = []
        ctx_text = _text(context).strip()
        if ctx_text:
            out.append({"memory": ctx_text, "score": 2.0, "id": "graph-context", "created_at": ""})
        chunk_items = chunks if isinstance(chunks, list) else [chunks]
        flat: list[Any] = []
        for item in chunk_items:
            inner = getattr(item, "search_result", None)
            if inner is None and isinstance(item, dict):
                inner = item.get("search_result")
            flat.extend(inner if isinstance(inner, list) else [inner if inner is not None else item])
        for rank, chunk in enumerate(flat):
            text = _text(chunk).strip()
            if not text:
                continue
            out.append({
                "memory": text,
                "score": 1.0 - rank / max(1, len(flat)),
                "id": f"chunk-{rank}",
                "created_at": _date_in(text),
            })
        return out[:top_k]

    async def delete_user(self, user_id: str) -> bool:
        try:
            await self._cognee.datasets.delete_dataset(self._dataset(user_id))  # type: ignore[attr-defined]
            return True
        except Exception as exc:  # noqa: BLE001
            logger.warning("Cognee delete %s failed: %s", user_id, exc)
            return False
