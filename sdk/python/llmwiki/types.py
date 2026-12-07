from __future__ import annotations

from dataclasses import dataclass, field
from typing import Any


def _text(data: dict[str, Any], key: str, default: str = "") -> str:
    value = data.get(key, default)
    return value if isinstance(value, str) else default


def _optional_text(data: dict[str, Any], key: str) -> str | None:
    value = data.get(key)
    return value if isinstance(value, str) else None


def _int(data: dict[str, Any], key: str) -> int:
    value = data.get(key)
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise ValueError(f"{key} must be a number")
    return int(value)


def _optional_int(data: dict[str, Any], key: str) -> int | None:
    value = data.get(key)
    if value is None:
        return None
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return None
    return int(value)


def _float(data: dict[str, Any], key: str, default: float = 0) -> float:
    value = data.get(key, default)
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return default
    return float(value)


def _optional_float(data: dict[str, Any], key: str) -> float | None:
    value = data.get(key)
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return None
    return float(value)


@dataclass
class Memory:
    id: int
    content: str
    kind: str = "fact"
    origin: str = ""
    user_id: str = ""
    agent_id: str = ""
    run_id: str = ""
    quote: str = ""
    session_id: str = ""
    confidence: float = 0
    metadata: dict[str, Any] = field(default_factory=dict)
    created_at: str = ""
    updated_at: str = ""
    valid_to: str | None = None
    expires_at: str | None = None
    replaced_by: int | None = None
    score: float | None = None
    observed_at: str | None = None
    """When it was said."""
    valid_from: str | None = None
    """When it became true. ``valid_to`` is set when it was replaced."""
    last_accessed_at: str | None = None
    access_count: int = 0
    entities: list[str] = field(default_factory=list)
    """Who and what it is about (lowercased names)."""
    status: str = "active"
    """``active``, or ``proposed`` while waiting for approval."""
    visibility: str = "private"
    """``private`` (its user), ``shared`` (the project), ``team`` or ``org``."""
    team: str = ""
    """The team a ``team`` memory belongs to."""

    @property
    def replaced(self) -> bool:
        """Replaced by a newer memory; still returned for questions about the past."""
        return self.valid_to is not None

    @classmethod
    def from_json(cls, data: dict[str, Any]) -> Memory:
        metadata = data.get("metadata")
        return cls(
            id=_int(data, "id"),
            content=_text(data, "content"),
            kind=_text(data, "kind", "fact") or "fact",
            origin=_text(data, "origin"),
            user_id=_text(data, "userId"),
            agent_id=_text(data, "agentId"),
            run_id=_text(data, "runId"),
            quote=_text(data, "quote"),
            session_id=_text(data, "sessionId"),
            confidence=_float(data, "confidence"),
            metadata=metadata if isinstance(metadata, dict) else {},
            created_at=_text(data, "createdAt"),
            updated_at=_text(data, "updatedAt"),
            valid_to=_optional_text(data, "validTo"),
            expires_at=_optional_text(data, "expiresAt"),
            replaced_by=_optional_int(data, "replacedBy"),
            score=_optional_float(data, "score"),
            observed_at=_optional_text(data, "observedAt"),
            valid_from=_optional_text(data, "validFrom"),
            last_accessed_at=_optional_text(data, "lastAccessedAt"),
            access_count=_optional_int(data, "accessCount") or 0,
            entities=[str(e) for e in data.get("entities") or [] if isinstance(e, str)],
            status=_text(data, "status", "active") or "active",
            visibility=_text(data, "visibility", "private") or "private",
            team=_text(data, "team"),
        )


@dataclass
class MemoryEvent:
    id: int
    memory: str
    event: str
    previous: str | None = None

    @classmethod
    def from_json(cls, data: dict[str, Any]) -> MemoryEvent:
        return cls(
            id=_int(data, "id"),
            memory=_text(data, "memory"),
            event=_text(data, "event"),
            previous=_optional_text(data, "previous"),
        )


@dataclass
class PastMessage:
    id: int
    session_id: str
    speaker: str
    content: str
    context: str = ""
    score: float = 0

    @classmethod
    def from_json(cls, data: dict[str, Any]) -> PastMessage:
        return cls(
            id=_int(data, "id"),
            session_id=_text(data, "sessionId"),
            speaker=_text(data, "speaker"),
            content=_text(data, "content"),
            context=_text(data, "context"),
            score=_float(data, "score"),
        )


@dataclass
class HistoryEntry:
    event: str
    actor: str
    at: str
    old_content: str | None = None
    new_content: str | None = None

    @classmethod
    def from_json(cls, data: dict[str, Any]) -> HistoryEntry:
        return cls(
            event=_text(data, "event"),
            actor=_text(data, "actor"),
            at=_text(data, "at"),
            old_content=_optional_text(data, "oldContent"),
            new_content=_optional_text(data, "newContent"),
        )


@dataclass
class MemorySearch:
    project_id: str
    memories: list[Memory]
    messages: list[PastMessage]


@dataclass
class AddResult:
    project_id: str
    results: list[MemoryEvent]
    event_id: str | None = None
    """Set for ``async_=True`` adds: poll ``client.event(event_id)``."""
    status: str = "SUCCEEDED"


@dataclass
class MemoryEventStatus:
    """How an ``async_=True`` add ended: PENDING, SUCCEEDED or FAILED."""

    id: str
    status: str
    results: list[MemoryEvent] = field(default_factory=list)
    error: str | None = None
    created_at: str = ""
    finished_at: str | None = None

    @classmethod
    def from_json(cls, data: dict[str, Any]) -> MemoryEventStatus:
        raw = data.get("results")
        return cls(
            id=_text(data, "id"),
            status=_text(data, "status"),
            results=[MemoryEvent.from_json(item) for item in raw if isinstance(item, dict)] if isinstance(raw, list) else [],
            error=_optional_text(data, "error"),
            created_at=_text(data, "createdAt"),
            finished_at=_optional_text(data, "finishedAt"),
        )


@dataclass
class MemoryProfile:
    """A person's memories folded into one Markdown profile."""

    content: str
    memory_count: int = 0
    built_at: str = ""
    cached: bool = False

    @classmethod
    def from_json(cls, data: dict[str, Any]) -> MemoryProfile:
        return cls(
            content=_text(data, "content"),
            memory_count=_optional_int(data, "memoryCount") or 0,
            built_at=_text(data, "builtAt"),
            cached=bool(data.get("cached")),
        )


@dataclass
class MemoryAnswer:
    project_id: str
    answer: str
    queries: list[str]
    memories: list[Memory]
    messages: list[PastMessage]


@dataclass
class MemoryContext:
    """What an agent should know before answering (``MemoryClient.context``).

    ``context`` is the block to put in a prompt; the other fields are the
    items it was built from. ``facts`` are dicts with ``statement``, ``date``,
    ``source`` and ``confidence``; ``passages`` dicts with ``title``, ``path``
    and ``text``.
    """

    project_id: str
    context: str
    profile: str | None
    facts: list[dict[str, Any]]
    memories: list[Memory]
    messages: list[PastMessage]
    passages: list[dict[str, Any]]
    tokens: int
    took_ms: int
    skipped: list[str] = field(default_factory=list)


@dataclass
class SourcePassage:
    title: str
    path: str
    snippet: str
    score: float | None = None

    @classmethod
    def from_json(cls, data: dict[str, Any]) -> SourcePassage:
        return cls(
            title=_text(data, "title"),
            path=_text(data, "path"),
            snippet=_text(data, "snippet"),
            score=_optional_float(data, "score"),
        )


@dataclass
class WikiHit:
    path: str
    title: str
    snippet: str
    score: float | None = None
    content: str | None = None

    @classmethod
    def from_json(cls, data: dict[str, Any]) -> WikiHit:
        return cls(
            path=_text(data, "path"),
            title=_text(data, "title"),
            snippet=_text(data, "snippet"),
            score=_optional_float(data, "score"),
            content=_optional_text(data, "content"),
        )


@dataclass
class GraphEvidenceRef:
    source_path: str
    page: int | None = None
    quote: str = ""

    @classmethod
    def from_json(cls, data: dict[str, Any]) -> GraphEvidenceRef:
        return cls(
            source_path=_text(data, "sourcePath"),
            page=_optional_int(data, "page"),
            quote=_text(data, "quote"),
        )


@dataclass
class GraphFact:
    subject: str
    predicate: str
    object: str
    statement: str
    date: str | None = None
    confidence: float = 0
    evidence: list[GraphEvidenceRef] = field(default_factory=list)

    @classmethod
    def from_json(cls, data: dict[str, Any]) -> GraphFact:
        raw = data.get("evidence")
        evidence = [GraphEvidenceRef.from_json(item) for item in raw if isinstance(item, dict)] if isinstance(raw, list) else []
        return cls(
            subject=_text(data, "subject"),
            predicate=_text(data, "predicate"),
            object=_text(data, "object"),
            statement=_text(data, "statement"),
            date=_optional_text(data, "date"),
            confidence=_float(data, "confidence"),
            evidence=evidence,
        )


@dataclass
class GraphSearch:
    project_id: str
    entities: list[str]
    facts: list[GraphFact]
    note: str | None = None


@dataclass
class ChatTurn:
    reply: str
    system: str
    memories: list[Memory]
    events: list[MemoryEvent]
