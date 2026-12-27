"""Memory for any agent: one user's conversational memory plus an organization's knowledge.

``AgentMemory`` is framework-neutral. ``tools()`` returns plain specs (name,
description, JSON schema, ``run``) that the LangChain, LangGraph, OpenAI
Agents, and CrewAI adapters wrap. Raw model clients can use
``openai_functions()`` / ``anthropic_tools()`` with ``call_tool()``.
"""

from __future__ import annotations

import json
from collections.abc import Callable, Mapping
from dataclasses import dataclass
from typing import Any

from llmwiki.client import MemoryClient
from llmwiki.errors import LlmWikiError
from llmwiki.loop import recall_memories
from llmwiki.prompt import format_graph, format_memory_prompt, format_sources, format_wiki
from llmwiki.types import ChatTurn, Memory, MemoryEvent

MEMORY_KINDS = ("fact", "preference", "procedure", "project_context", "correction", "event", "commitment")

_QUERY = {"type": "object", "properties": {"query": {"type": "string", "description": "What to look for."}}, "required": ["query"]}


@dataclass
class ToolSpec:
    name: str
    description: str
    parameters: dict[str, Any]
    run: Callable[..., str]

    def __call__(self, **kwargs: Any) -> str:
        return self.run(**kwargs)


class AgentMemory:
    """Conversational memory for one user, and read-only organizational knowledge.

    ``memory`` stores what this user told the agent. ``knowledge`` is the
    project whose documents, wiki, and knowledge graph the agent may cite; it
    can be the same client, another project, or ``None`` for memory only.

    ``descriptions`` overrides tool descriptions by name, so a support bot can
    say "search the policy manuals" while a tutor says "search the course books".
    """

    def __init__(
        self,
        memory: MemoryClient,
        knowledge: MemoryClient | None = None,
        *,
        user_id: str = "",
        agent_id: str = "",
        run_id: str = "",
        knowledge_name: str = "the organization's documents",
        descriptions: Mapping[str, str] | None = None,
        standing_limit: int = 10,
        recall_limit: int = 8,
        core_memory: bool = False,
    ):
        self.memory = memory
        self.knowledge = knowledge
        self.user_id = user_id
        self.agent_id = agent_id
        self.run_id = run_id
        self.knowledge_name = knowledge_name
        self.descriptions = dict(descriptions or {})
        self.standing_limit = standing_limit
        self.recall_limit = recall_limit
        # Tools to edit core memory blocks (always in the prompt via context_prompt).
        self.core_memory = core_memory

    @property
    def scope(self) -> dict[str, str]:
        return {"user_id": self.user_id, "agent_id": self.agent_id, "run_id": self.run_id}

    # ── the loop ────────────────────────────────────────────────────────

    def recall(self, query: str = "") -> list[Memory]:
        """Standing preferences and corrections, then memories related to ``query``."""
        return recall_memories(self.memory, query, standing_limit=self.standing_limit, top_k=self.recall_limit, **self.scope)

    def recall_prompt(self, query: str = "") -> str:
        """Memory block for the system message; empty when nothing is stored."""
        try:
            return format_memory_prompt(self.recall(query))
        except LlmWikiError:
            return ""

    def context_prompt(self, query: str, *, max_tokens: int | None = None) -> str:
        """The server's one-call context for ``query`` (profile, graph facts,
        memories, earlier messages); falls back to ``recall_prompt`` when the
        server has no context endpoint. Empty when nothing is known."""
        if not query.strip():
            return self.recall_prompt(query)
        try:
            return self.memory.context(query, max_tokens=max_tokens, **self.scope).context
        except LlmWikiError:
            return self.recall_prompt(query)

    def capture(self, user_input: str, reply: str, *, infer: bool = True) -> list[MemoryEvent]:
        """Store the turn; with ``infer`` the project's chat model extracts lasting memories."""
        if not user_input.strip() or not reply.strip():
            return []
        try:
            saved = self.memory.add(
                [{"role": "user", "content": user_input.strip()}, {"role": "assistant", "content": reply.strip()}],
                infer=infer,
                **self.scope,
            )
        except LlmWikiError:
            return []
        return saved.results

    def instructions(self) -> str:
        """The rule every agent needs when it holds both kinds of memory."""
        lines = [
            "You have two memories and they are not the same thing.",
            "- What this user told you before (the memory block, and search_memory). Follow their preferences and corrections. Never cite it as a source.",
        ]
        if self.knowledge is not None:
            lines.append(
                f"- {self.knowledge_name[:1].upper()}{self.knowledge_name[1:]}, reachable through search_sources, search_knowledge_graph, and search_wiki. "
                "Facts about the subject must come from those results, cited by file and page when given. If they do not contain the answer, say so."
            )
        lines.append(
            "For a question about the user's own past that combines several things or asks when, call ask_memory. "
            "When the user states a lasting preference, goal, or fact about themselves, call save_memory. "
            "When they say a remembered thing is wrong, find it with search_memory and call correct_memory; call forget_memory when they ask you to forget it."
        )
        if self.core_memory:
            lines.append(
                "Your core memory (the 'Core memory' sections) is always in front of you. Keep it short and current: "
                "core_memory_append adds what you must never forget about this user or your task (block 'human' or 'task'); "
                "core_memory_replace fixes or removes a line that changed. Put everything else in save_memory."
            )
        return "\n".join(lines)

    def turn(self, user_input: str, generate: Callable[[str, str], str], *, instructions: str = "", capture: bool = True) -> ChatTurn:
        """Recall, ``generate(user_input, system)``, then capture. For agents without tool calling."""
        text = user_input.strip()
        if not text:
            raise ValueError("user_input is required")
        memories = self._recall_quietly(text)
        system = "\n\n".join(part for part in (instructions.strip(), format_memory_prompt(memories)) if part)
        reply = generate(text, system)
        events = self.capture(text, reply) if capture else []
        return ChatTurn(reply=reply, system=system, memories=memories, events=events)

    # ── tools ───────────────────────────────────────────────────────────

    def tools(self) -> list[ToolSpec]:
        specs = [
            ToolSpec(
                "search_memory",
                "Search what this user told you before: preferences, goals, corrections, past conversations. Results show #ids. Fallible context, not evidence.",
                _QUERY,
                self._search_memory,
            ),
            ToolSpec(
                "ask_memory",
                "Answer a question from everything this user said across past conversations, with dates. "
                "Use for questions that combine several remembered things or ask when something happened.",
                {"type": "object", "properties": {"question": {"type": "string", "description": "The question about the user's past."}}, "required": ["question"]},
                self._ask_memory,
            ),
            ToolSpec(
                "save_memory",
                "Remember one lasting thing about this user, in one sentence.",
                {
                    "type": "object",
                    "properties": {
                        "content": {"type": "string", "description": "One sentence to remember."},
                        "kind": {"type": "string", "enum": list(MEMORY_KINDS), "description": "preference, fact, correction, procedure, project_context, event, or commitment (something done, promised or offered for the user)."},
                    },
                    "required": ["content"],
                },
                self._save_memory,
            ),
            ToolSpec(
                "correct_memory",
                "Replace a remembered thing that the user says is wrong. Find the #id with search_memory first.",
                {
                    "type": "object",
                    "properties": {
                        "memory_id": {"type": "integer", "description": "The #id from search_memory."},
                        "content": {"type": "string", "description": "The corrected sentence."},
                    },
                    "required": ["memory_id", "content"],
                },
                self._correct_memory,
            ),
            ToolSpec(
                "forget_memory",
                "Forget a remembered thing when the user asks. Find the #id with search_memory first.",
                {"type": "object", "properties": {"memory_id": {"type": "integer", "description": "The #id from search_memory."}}, "required": ["memory_id"]},
                self._forget_memory,
            ),
        ]
        if self.core_memory:
            label = {"type": "string", "description": "The block: human (about this user), task (the current plan), persona (you), or another label."}
            specs += [
                ToolSpec(
                    "core_memory_append",
                    "Add one line to a core memory block that stays in your prompt. For what must never be missed; keep blocks short.",
                    {"type": "object", "properties": {"label": label, "text": {"type": "string", "description": "The line to add."}}, "required": ["label", "text"]},
                    self._core_append,
                ),
                ToolSpec(
                    "core_memory_replace",
                    "Replace an exact passage of a core memory block (copy it as shown); an empty new_text deletes it.",
                    {
                        "type": "object",
                        "properties": {
                            "label": label,
                            "old_text": {"type": "string", "description": "The exact passage to replace; it must occur once."},
                            "new_text": {"type": "string", "description": "The new text, or empty to delete."},
                        },
                        "required": ["label", "old_text", "new_text"],
                    },
                    self._core_replace,
                ),
            ]
        if self.knowledge is not None:
            name = self.knowledge_name
            specs += [
                ToolSpec("search_sources", f"Search {name}: original passages with file paths. Use for exact wording and details.", _QUERY, self._search_sources),
                ToolSpec(
                    "search_knowledge_graph",
                    f"Search facts extracted from {name} about people, organizations, places, events, and terms, each cited to a file and page.",
                    _QUERY,
                    self._search_graph,
                ),
                ToolSpec("search_wiki", f"Search the wiki compiled from {name}: summaries for an overview, not the original text.", _QUERY, self._search_wiki),
            ]
        for spec in specs:
            spec.description = self.descriptions.get(spec.name, spec.description)
        return specs

    def openai_functions(self) -> list[dict[str, Any]]:
        """Chat Completions ``tools=`` entries."""
        return [{"type": "function", "function": {"name": spec.name, "description": spec.description, "parameters": spec.parameters}} for spec in self.tools()]

    def anthropic_tools(self) -> list[dict[str, Any]]:
        """Anthropic Messages ``tools=`` entries."""
        return [{"name": spec.name, "description": spec.description, "input_schema": spec.parameters} for spec in self.tools()]

    def call_tool(self, name: str, arguments: str | Mapping[str, Any] | None = None) -> str:
        """Run a tool call from any model client; ``arguments`` may be the raw JSON string."""
        spec = next((spec for spec in self.tools() if spec.name == name), None)
        if spec is None:
            return f"Unknown tool: {name}"
        try:
            args = json.loads(arguments) if isinstance(arguments, str) else dict(arguments or {})
        except json.JSONDecodeError:
            return f"{name}: arguments are not valid JSON"
        allowed = set(spec.parameters.get("properties", {}))
        try:
            return spec.run(**{key: value for key, value in args.items() if key in allowed})
        except TypeError as exc:
            return f"{name}: {exc}"

    # ── tool bodies: errors come back as text the model can read ────────

    def _search_memory(self, query: str) -> str:
        try:
            found = self.memory.search(query, top_k=self.recall_limit, **self.scope)
        except (LlmWikiError, ValueError) as exc:
            return f"Memory search failed: {exc}"
        lines = [f"- #{memory.id} [{memory.kind}] {memory.content}{_when(memory.created_at)}" for memory in found.memories]
        lines += [f"- earlier {message.speaker}: {message.content}" for message in found.messages[:5]]
        return "\n".join(["Remembered about this user (not evidence):", *lines]) if lines else "Nothing remembered about that."

    def _ask_memory(self, question: str) -> str:
        try:
            result = self.memory.answer(question, **self.scope)
        except (LlmWikiError, ValueError) as exc:
            return f"Memory answer failed: {exc}"
        return result.answer.strip() or "The remembered conversations do not say."

    def _save_memory(self, content: str, kind: str = "fact") -> str:
        kind = kind if kind in MEMORY_KINDS else "fact"
        try:
            saved = self.memory.add(content, infer=False, kind=kind, **self.scope)
        except (LlmWikiError, ValueError) as exc:
            return f"Could not save: {exc}"
        return "; ".join(f"{event.event} #{event.id}: {event.memory}" for event in saved.results) or "Nothing saved."

    def _correct_memory(self, memory_id: int, content: str) -> str:
        problem = self._owned(memory_id)
        if problem:
            return problem
        try:
            updated = self.memory.update(int(memory_id), content, user_id=self.user_id)
        except (LlmWikiError, ValueError) as exc:
            return f"Could not correct #{memory_id}: {exc}"
        return f"Corrected #{updated.id}: {updated.content}"

    def _forget_memory(self, memory_id: int) -> str:
        problem = self._owned(memory_id)
        if problem:
            return problem
        try:
            self.memory.delete(int(memory_id), user_id=self.user_id)
        except LlmWikiError as exc:
            return f"Could not forget #{memory_id}: {exc}"
        return f"Forgot #{memory_id}."

    def _owned(self, memory_id: int) -> str:
        """Refuse ids outside this user and agent, so a model cannot edit someone else's memory by guessing."""
        try:
            memory = self.memory.get(int(memory_id), user_id=self.user_id)
        except (LlmWikiError, ValueError, TypeError):
            return f"No memory #{memory_id} for this user."
        for field, expected in (("user_id", self.user_id), ("agent_id", self.agent_id)):
            if field == "user_id" and self.memory.hosted:
                continue  # the server checks the user_id sent above (and stores it under the key's owner)
            actual = getattr(memory, field)
            if expected and actual and actual != expected:
                return f"No memory #{memory_id} for this user."
        return ""

    def _block_scope(self, label: str) -> dict[str, str]:
        # Persona is the agent's own (every user); other blocks are about this user for this agent.
        if label.strip().lower() == "persona":
            return {"agent_id": self.agent_id}
        return {"user_id": self.user_id, "agent_id": self.agent_id}

    def _core_append(self, label: str, text: str) -> str:
        try:
            block = self.memory.append_block(label, text, shared=label.strip().lower() == "persona", **self._block_scope(label))
        except (LlmWikiError, ValueError) as exc:
            return f"Could not update core memory: {exc}"
        return f"Core memory '{block.get('label', label)}' now reads:\n{block.get('value', '')}"

    def _core_replace(self, label: str, old_text: str, new_text: str) -> str:
        try:
            block = self.memory.replace_block(label, old_text, new_text, shared=label.strip().lower() == "persona", **self._block_scope(label))
        except (LlmWikiError, ValueError) as exc:
            return f"Could not update core memory: {exc}"
        return f"Core memory '{block.get('label', label)}' now reads:\n{block.get('value', '')}"

    def _search_sources(self, query: str) -> str:
        assert self.knowledge is not None
        try:
            return format_sources(self.knowledge.search_sources(query, top_k=6)) or "No source passages matched."
        except (LlmWikiError, ValueError) as exc:
            return f"Source search failed: {exc}"

    def _search_graph(self, query: str) -> str:
        assert self.knowledge is not None
        try:
            return format_graph(self.knowledge.search_graph(query, max_facts=12)) or "No knowledge graph facts matched."
        except (LlmWikiError, ValueError) as exc:
            return f"Graph search failed: {exc}"

    def _search_wiki(self, query: str) -> str:
        assert self.knowledge is not None
        try:
            return format_wiki(self.knowledge.search_wiki(query, top_k=4)) or "No wiki pages matched."
        except (LlmWikiError, ValueError) as exc:
            return f"Wiki search failed: {exc}"

    def _recall_quietly(self, query: str) -> list[Memory]:
        try:
            return self.recall(query)
        except LlmWikiError:
            return []


def _when(created_at: str) -> str:
    return f" (saved {created_at[:10]})" if created_at else ""
