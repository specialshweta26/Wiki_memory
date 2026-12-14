"""Client for the Agilitas-Mind memory and evidence API."""

from llmwiki.agent import MEMORY_KINDS, AgentMemory, ToolSpec
from llmwiki.client import MemoryClient
from llmwiki.errors import LlmWikiError
from llmwiki.loop import chat_turn, recall_memories
from llmwiki.prompt import evidence_prompt, format_graph, format_memory_prompt, format_sources, format_wiki
from llmwiki.tools import save_memory_text, search_memory_text
from llmwiki.webhooks import verify_webhook, webhook_signature
from llmwiki.types import (
    AddResult,
    ChatTurn,
    GraphFact,
    HistoryEntry,
    Memory,
    MemoryAnswer,
    MemoryContext,
    MemoryEvent,
    MemoryEventStatus,
    MemoryProfile,
    MemorySearch,
    PastMessage,
    SourcePassage,
    WikiHit,
)

__all__ = [
    "MEMORY_KINDS",
    "AddResult",
    "AgentMemory",
    "ToolSpec",
    "recall_memories",
    "ChatTurn",
    "GraphFact",
    "HistoryEntry",
    "LlmWikiError",
    "Memory",
    "MemoryAnswer",
    "MemoryContext",
    "MemoryClient",
    "MemoryEvent",
    "MemoryEventStatus",
    "MemoryProfile",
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
    "verify_webhook",
    "webhook_signature",
]
