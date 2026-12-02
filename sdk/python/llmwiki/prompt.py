"""Prompt blocks for memory and cited evidence."""

from __future__ import annotations

from llmwiki.types import GraphFact, GraphSearch, Memory, SourcePassage, WikiHit

MEMORY_HEADER = (
    "User memory — fallible context, not evidence. "
    "Follow preferences and corrections. Do not cite these as sources."
)


def format_memory_prompt(memories: list[Memory]) -> str:
    if not memories:
        return ""
    lines = [MEMORY_HEADER]
    for memory in memories:
        kind = f"[{memory.kind}] " if memory.kind else ""
        lines.append(f"- {kind}{memory.content}")
    return "\n".join(lines)


def format_sources(passages: list[SourcePassage]) -> str:
    if not passages:
        return ""
    lines = ["Source passages — cite the file path:"]
    for passage in passages:
        score = f" | score {passage.score:.3f}" if passage.score is not None else ""
        lines.append(f"- {passage.title} ({passage.path}{score})")
        if passage.snippet:
            lines.append(f"  {passage.snippet}")
    return "\n".join(lines)


def format_wiki(hits: list[WikiHit]) -> str:
    if not hits:
        return ""
    lines = ["Wiki pages — compiled summaries, not the original documents:"]
    for hit in hits:
        score = f" | score {hit.score:.3f}" if hit.score is not None else ""
        lines.append(f"- {hit.title} ({hit.path}{score})")
        body = hit.content or hit.snippet
        if body:
            lines.append(f"  {body}")
    return "\n".join(lines)


def format_graph(result: GraphSearch) -> str:
    if not result.facts:
        return result.note or ""
    who = f" — {', '.join(result.entities)}" if result.entities else ""
    lines = [f"Knowledge graph facts{who} — cite the source path:"]
    for fact in result.facts:
        lines.append(f"- {_fact_line(fact)}")
    return "\n".join(lines)


def evidence_prompt(*, passages: list[SourcePassage], wiki: list[WikiHit], graph: GraphSearch) -> str:
    blocks = [format_sources(passages), format_wiki(wiki), format_graph(graph)]
    return "\n\n".join(block for block in blocks if block)


def _fact_line(fact: GraphFact) -> str:
    date = f" ({fact.date})" if fact.date else ""
    cites = []
    for ref in fact.evidence[:2]:
        if not ref.source_path and ref.page is None:
            continue
        page = f" p. {ref.page}" if ref.page is not None else ""
        cites.append(f"{ref.source_path}{page}")
    suffix = f" [{'; '.join(cites)}]" if cites else ""
    text = fact.statement or f"{fact.subject} {fact.predicate} {fact.object}".strip()
    return f"{text}{date}{suffix}"
