"""Client for the LLM Wiki memory and evidence API."""

from llmwiki.client import MemoryClient
from llmwiki.errors import LlmWikiError
from llmwiki.loop import chat_turn
from llmwiki.prompt import evidence_prompt, format_graph, format_memory_prompt, format_sources, format_wiki
from llmwiki.tools import save_memory_text, search_memory_text
from llmwiki.types import (
    AddResult,
    ChatTurn,
    GraphFact,
    HistoryEntry,
    Memory,
    MemoryAnswer,
    MemoryEvent,
    MemorySearch,
    PastMessage,
    SourcePassage,
    WikiHit,
)

__all__ = [
    "AddResult",
    "ChatTurn",
    "GraphFact",
    "HistoryEntry",
    "LlmWikiError",
    "Memory",
    "MemoryAnswer",
    "MemoryClient",
    "MemoryEvent",
    "MemorySearch",
    "PastMessage",
    "SourcePassage",
    "WikiHit",
    "chat_turn",
    "evidence_prompt",
    "format_graph",
    "format_memory_prompt",
    "format_sources",
    "format_wiki",
    "save_memory_text",
    "search_memory_text",
]
