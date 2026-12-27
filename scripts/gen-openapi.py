#!/usr/bin/env python3
"""Write src-tauri/openapi.json: the OpenAPI 3.1 description of the agent API.

The server serves it at /api/v1/agent/openapi.json (no sign-in needed).
Generate clients for other languages from it, e.g.

    npx @openapitools/openapi-generator-cli generate -i openapi.json -g go -o memoryx-go

Run after changing agent routes: python3 scripts/gen-openapi.py
"""
from __future__ import annotations

import json
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
OUT = ROOT / "src-tauri" / "openapi.json"

API_VERSION = "1.0.0"


def ref(name: str) -> dict:
    return {"$ref": f"#/components/schemas/{name}"}


def obj(props: dict, required: list[str] | None = None, extra: bool = True) -> dict:
    schema: dict = {"type": "object", "properties": props}
    if required:
        schema["required"] = required
    if not extra:
        schema["additionalProperties"] = False
    return schema


S = {"type": "string"}
I = {"type": "integer"}
B = {"type": "boolean"}
N = {"type": "number"}
STRS = {"type": "array", "items": S}
ANY = {"type": "object", "additionalProperties": True}

SCOPE_FIELDS = {
    "userId": {"type": "string", "description": "End user. For service keys (kept apart per key owner). A personal key acts only as its owner: naming anyone else is refused (400)."},
    "agentId": {"type": "string", "description": "Separates memories per agent."},
    "runId": {"type": "string", "description": "Separates memories per run or conversation."},
    "conversationId": {"type": "string", "description": "Your conversation id. Only labels the call in Agent activity (observability); never filters memory."},
}
ASKING = {"type": "string", "description": "Service keys: the end user asking, who also sees what is private to them. Without it, only what everyone in the project may see."}
SCOPES_FIELD = {"type": "array", "items": {"type": "string", "enum": ["user", "project", "team", "org"]}, "description": "What to read from (default all)."}

SCHEMAS = {
    "Error": obj({"ok": {"type": "boolean", "const": False}, "error": S}, ["error"]),
    "Project": obj({"id": S, "name": S, "path": S, "current": B}),
    "Memory": obj({
        "id": I, "content": S, "kind": {"type": "string", "enum": ["fact", "preference", "procedure", "project_context", "correction", "event", "commitment"]},
        "origin": S, "userId": S, "agentId": S, "runId": S, "quote": S, "sessionId": S, "confidence": N, "metadata": ANY,
        "createdAt": S, "updatedAt": S, "validTo": {"type": ["string", "null"]}, "expiresAt": {"type": ["string", "null"]},
        "replacedBy": {"type": ["integer", "null"]}, "score": {"type": ["number", "null"]}, "observedAt": {"type": ["string", "null"]},
        "validFrom": {"type": ["string", "null"]}, "lastAccessedAt": {"type": ["string", "null"]}, "accessCount": I,
        "entities": STRS, "status": {"type": "string", "enum": ["active", "proposed"]},
        "visibility": {"type": "string", "enum": ["private", "shared", "team", "org"]}, "team": S,
    }, ["id", "content"]),
    "MemoryChange": obj({"id": I, "memory": S, "event": {"type": "string", "description": "ADD, UPDATE, REPLACE, DELETE, NONE, PROPOSE"}, "previous": {"type": ["string", "null"]}}),
    "PastMessage": obj({"id": I, "sessionId": S, "speaker": S, "content": S, "context": S, "score": N}),
    "HistoryEntry": obj({"event": S, "oldContent": {"type": ["string", "null"]}, "newContent": {"type": ["string", "null"]}, "actor": S, "at": S}),
    "Message": obj({"role": {"type": "string", "description": "user, assistant, system"}, "content": S, "name": S, "id": {"type": "string", "description": "Your id for the message (forget-messages)."}}, ["role", "content"]),
    "AddMemory": obj({
        **SCOPE_FIELDS,
        "content": {"type": "string", "description": "A statement stored as written."},
        "messages": {"type": "array", "items": ref("Message"), "description": "A conversation to extract memories from."},
        "infer": {"type": "boolean", "description": "Extract memories from messages (default true)."},
        "kind": S, "expiresAt": S, "visibility": {"type": "string", "enum": ["private", "shared", "team", "org"]}, "team": S,
        "metadata": ANY, "sessionId": S, "timestamp": {"type": ["string", "integer"], "description": "When it was said."},
        "async": {"type": "boolean", "description": "Return at once with eventId; poll GET …/memories/events/{eventId}."},
    }),
    "AddResult": obj({"ok": B, "projectId": S, "results": {"type": "array", "items": ref("MemoryChange")}, "eventId": S, "status": S}),
    "SearchMemories": obj({**SCOPE_FIELDS, "query": S, "limit": I, "includeReplaced": B, "maxTokens": I, "rerank": B, "scopes": SCOPES_FIELD}, ["query"]),
    "SearchResult": obj({"ok": B, "projectId": S, "memories": {"type": "array", "items": ref("Memory")}, "messages": {"type": "array", "items": ref("PastMessage")}}),
    "AnswerRequest": obj({**SCOPE_FIELDS, "question": S, "limit": I, "plan": B, "scopes": SCOPES_FIELD}, ["question"]),
    "AnswerResult": obj({"ok": B, "projectId": S, "result": obj({"answer": S, "queries": STRS, "memories": {"type": "array", "items": ref("Memory")}, "messages": {"type": "array", "items": ref("PastMessage")}})}),
    "ContextRequest": obj({
        **SCOPE_FIELDS, "query": S, "maxTokens": {"type": "integer", "description": "Default 2000."},
        "include": {"type": "array", "items": {"type": "string", "enum": ["profile", "blocks", "facts", "memories", "messages", "passages", "org"]}},
        "limit": I, "graph": B, "scopes": SCOPES_FIELD,
    }, ["query"]),
    "ContextResult": obj({"ok": B, "projectId": S, "result": obj({
        "context": {"type": "string", "description": "Prompt-ready text."}, "profile": {"type": ["string", "null"]}, "facts": {"type": "array", "items": ANY},
        "memories": {"type": "array", "items": ref("Memory")}, "messages": {"type": "array", "items": ref("PastMessage")},
        "passages": {"type": "array", "items": ANY}, "tokens": I, "tookMs": I, "skipped": STRS,
    })}),
    "Episode": obj({
        **SCOPE_FIELDS, "type": {"type": "string", "enum": ["text", "json"]}, "content": {"type": "string", "description": "With type text."},
        "data": {"type": "object", "description": "With type json: a record (an email, ticket, CRM update)."}, "source": S, "infer": B,
        "sessionId": S, "timestamp": {"type": ["string", "integer"]}, "visibility": S,
    }, ["type"]),
    "Block": obj({"label": S, "value": S, "description": S, "limit": I, "readOnly": B, "updatedAt": S}),
    "SetBlock": obj({**SCOPE_FIELDS, "value": S, "description": S, "limit": I, "readOnly": B, "shared": B}, ["value"]),
    "OrgAdd": obj({"content": S, "visibility": {"type": "string", "enum": ["org", "team"]}, "team": S, "userId": S, "kind": S}, ["content"]),
    "WikiSearch": obj({"query": S, "topK": I, "includeContent": B}, ["query"]),
    "SourceSearch": obj({"query": S, "topK": I, "preferPaths": STRS, "maxChars": I, "userId": ASKING}, ["query"]),
    "GraphSearch": obj({"query": S, "maxFacts": I, "userId": ASKING}, ["query"]),
    "Webhook": obj({
        "id": S, "url": S, "projectId": S, "events": STRS, "description": S, "active": B, "failures": I,
        "lastStatus": {"type": ["integer", "null"]}, "lastError": {"type": ["string", "null"]}, "lastDeliveryAt": {"type": ["string", "null"]}, "createdAt": S,
    }),
    "NewWebhook": obj({
        "url": {"type": "string", "format": "uri", "description": "https:// endpoint on a public address."},
        "projectId": {"type": "string", "description": "Project id or path, `current`, or `org` for organisation memory."},
        "events": {"type": "array", "items": {"type": "string", "enum": [
            "memory.added", "memory.proposed", "memory.confirmed", "memory.approved", "memory.replaced", "memory.updated",
            "memory.shared", "memory.promoted", "memory.merged", "memory.deleted", "memory.deleted_all"]}, "description": "Empty: all."},
        "description": S,
    }, ["url"]),
    "WebhookDelivery": obj({
        "webhookId": S, "deliveryId": S, "projectId": S, "type": {"type": "string", "enum": ["memory.changes", "ping"]},
        "events": {"type": "array", "items": obj({
            "id": S, "type": S, "createdAt": S, "memoryId": {"type": ["integer", "null"]}, "actor": S,
            "userId": {"type": "string", "description": "The end user's id for service-key memories, else the owner's user id."},
            "endUser": B, "visibility": {"type": ["string", "null"]}, "agentId": {"type": ["string", "null"]}, "runId": {"type": ["string", "null"]},
            "kind": {"type": ["string", "null"]}, "content": {"type": ["string", "null"], "description": "Null for deletions and erased memories."},
            "status": {"type": ["string", "null"]},
        })},
    }),
}

ERRORS = {
    "400": {"description": "Invalid request", "content": {"application/json": {"schema": ref("Error")}}},
    "401": {"description": "Missing or invalid API key"},
    "403": {"description": "The key lacks the scope, the project, or the right to write", "content": {"application/json": {"schema": ref("Error")}}},
    "404": {"description": "Unknown project, memory or webhook", "content": {"application/json": {"schema": ref("Error")}}},
    "429": {"description": "Rate limit or daily quota reached; see Retry-After", "headers": {"Retry-After": {"schema": I}}},
}

PROJECT = {"name": "projectId", "in": "path", "required": True, "schema": S, "description": "Project id, path, or `current` (your personal project)."}
MEMORY_ID = {"name": "memoryId", "in": "path", "required": True, "schema": I}
OWNED_BY = ("With a service key, the end user this call is for: unless the memory is theirs (or shared with the project), the answer is 404 and "
            "nothing changes. Left out or empty, the key reaches any of its users' memories. A personal key acts only as its owner: naming anyone else is refused (400).")
Q_OWNED_BY = {"name": "userId", "in": "query", "schema": S, "description": OWNED_BY}
LABEL = {"name": "label", "in": "path", "required": True, "schema": S}
WEBHOOK_ID = {"name": "webhookId", "in": "path", "required": True, "schema": S}
Q_SCOPE = [{"name": n, "in": "query", "schema": S} for n in ("userId", "agentId", "runId")]

paths: dict = {}


def op(method: str, path: str, op_id: str, summary: str, tag: str, scope: str | None, *, params=None, body=None, response=None, description=None):
    item = {
        "operationId": op_id,
        "summary": summary,
        "tags": [tag],
        "parameters": params or [],
        "responses": {"200": {"description": "OK", "content": {"application/json": {"schema": response or ANY}}}, **ERRORS},
    }
    if description:
        item["description"] = description
    if scope:
        item["x-required-scope"] = scope
    else:
        item["security"] = [{"apiKey": []}, {}] if op_id == "openapi" else [{"apiKey": []}]
    if body:
        item["requestBody"] = {"required": True, "content": {"application/json": {"schema": body}}}
    paths.setdefault(path, {})[method] = item


P = "/projects/{projectId}"
op("get", "/projects", "listProjects", "Projects this key can open", "Projects", None, response=obj({"ok": B, "projects": {"type": "array", "items": ref("Project")}}))

# Memory
op("post", f"{P}/memories", "addMemory", "Remember a statement, or extract memories from a conversation", "Memory", "memory:write", params=[PROJECT], body=ref("AddMemory"), response=ref("AddResult"))
op("get", f"{P}/memories", "listMemories", "List memories", "Memory", "memory:read",
   params=[PROJECT, *Q_SCOPE, {"name": "limit", "in": "query", "schema": I}, {"name": "includeReplaced", "in": "query", "schema": B}],
   response=obj({"ok": B, "projectId": S, "memories": {"type": "array", "items": ref("Memory")}}))
op("delete", f"{P}/memories", "deleteAllMemories", "Delete every memory in a scope (right to erasure)", "Memory", "memory:write", params=[PROJECT, *Q_SCOPE], response=obj({"ok": B, "deleted": I}))
op("post", f"{P}/memories/search", "searchMemories", "Search memories and past messages", "Memory", "memory:read", params=[PROJECT], body=ref("SearchMemories"), response=ref("SearchResult"))
op("post", f"{P}/memories/answer", "answerFromMemory", "Answer a question from memory", "Memory", "memory:read", params=[PROJECT], body=ref("AnswerRequest"), response=ref("AnswerResult"))
op("post", f"{P}/context", "memoryContext", "Prompt-ready context within a token budget", "Memory", "memory:read", params=[PROJECT], body=ref("ContextRequest"), response=ref("ContextResult"))
op("post", f"{P}/episodes", "addEpisode", "Store dated events from a conversation", "Memory", "memory:write", params=[PROJECT], body=ref("Episode"))
op("get", f"{P}/memories/{{memoryId}}", "getMemory", "One memory", "Memory", "memory:read", params=[PROJECT, MEMORY_ID, Q_OWNED_BY], response=obj({"ok": B, "memory": ref("Memory")}))
op("patch", f"{P}/memories/{{memoryId}}", "updateMemory", "Change a memory's text", "Memory", "memory:write", params=[PROJECT, MEMORY_ID, Q_OWNED_BY], body=obj({"content": S, "userId": {"type": "string", "description": OWNED_BY}}, ["content"]), response=obj({"ok": B, "memory": ref("Memory")}))
op("delete", f"{P}/memories/{{memoryId}}", "deleteMemory", "Delete a memory", "Memory", "memory:write", params=[PROJECT, MEMORY_ID, Q_OWNED_BY])
op("get", f"{P}/memories/{{memoryId}}/history", "memoryHistory", "A memory's versions", "Memory", "memory:read", params=[PROJECT, MEMORY_ID, Q_OWNED_BY], response=obj({"ok": B, "history": {"type": "array", "items": ref("HistoryEntry")}}))
for action, op_id, summary, fields in (
    ("share", "shareMemory", "Share a private memory with the project (a proposal unless the key may edit it)", {}),
    ("promote", "promoteMemory", "Make a memory the team's or the organisation's", {"visibility": {"type": "string", "enum": ["team", "org"]}, "team": S}),
    ("approve", "approveMemory", "Approve a proposed memory", {"content": S}),
    ("reject", "rejectMemory", "Reject a proposed memory", {}),
):
    op("post", f"{P}/memories/{{memoryId}}/{action}", op_id, summary, "Memory", "memory:write", params=[PROJECT, MEMORY_ID, Q_OWNED_BY],
       body=obj({**fields, "userId": {"type": "string", "description": OWNED_BY}}, ["visibility"] if action == "promote" else None))
op("get", f"{P}/memories/events/{{eventId}}", "memoryEvent", "How an async add ended", "Memory", "memory:read", params=[PROJECT, {"name": "eventId", "in": "path", "required": True, "schema": S}])
op("get", f"{P}/memories/conflicts", "memoryConflicts", "Contradictions to resolve", "Memory", "memory:read", params=[PROJECT, *Q_SCOPE])
op("post", f"{P}/memories/forget-messages", "forgetMessages", "Forget the memories taken from given messages", "Memory", "memory:write", params=[PROJECT], body=obj({**SCOPE_FIELDS, "ids": STRS}, ["ids"]))

# Core memory blocks
op("get", f"{P}/memories/blocks", "listBlocks", "Core memory blocks", "Core memory", "memory:read", params=[PROJECT, *Q_SCOPE])
op("get", f"{P}/memories/blocks/{{label}}", "getBlock", "One block", "Core memory", "memory:read", params=[PROJECT, LABEL, *Q_SCOPE], response=obj({"ok": B, "block": ref("Block")}))
op("post", f"{P}/memories/blocks/{{label}}", "setBlock", "Create or replace a block", "Core memory", "memory:write", params=[PROJECT, LABEL], body=ref("SetBlock"), response=obj({"ok": B, "block": ref("Block")}))
op("post", f"{P}/memories/blocks/{{label}}/append", "appendBlock", "Append to a block", "Core memory", "memory:write", params=[PROJECT, LABEL], body=obj({**SCOPE_FIELDS, "text": S, "shared": B}, ["text"]))
op("post", f"{P}/memories/blocks/{{label}}/replace", "replaceInBlock", "Replace text in a block", "Core memory", "memory:write", params=[PROJECT, LABEL], body=obj({**SCOPE_FIELDS, "old": S, "new": S, "shared": B}, ["old", "new"]))
op("delete", f"{P}/memories/blocks/{{label}}", "deleteBlock", "Delete a block", "Core memory", "memory:write", params=[PROJECT, LABEL, *Q_SCOPE])
op("get", f"{P}/memories/blocks/{{label}}/history", "blockHistory", "A block's versions", "Core memory", "memory:read", params=[PROJECT, LABEL, *Q_SCOPE])

# Organisation memory
op("post", "/org/memories", "orgAddMemory", "Add organisation or team memory (non-admins: a proposal)", "Organisation memory", "memory:write", body=ref("OrgAdd"))
op("get", "/org/memories", "orgListMemories", "Organisation memories", "Organisation memory", "memory:read",
   params=[{"name": "status", "in": "query", "schema": {"type": "string", "enum": ["active", "proposed"]}}, {"name": "visibility", "in": "query", "schema": S}, {"name": "team", "in": "query", "schema": S}, {"name": "userId", "in": "query", "schema": S}])
op("post", "/org/memories/search", "orgSearchMemories", "Search organisation memory", "Organisation memory", "memory:read", body=obj({"query": S, "userId": S, "limit": I, "scopes": SCOPES_FIELD}, ["query"]))
op("post", "/org/memories/{memoryId}/approve", "orgApproveMemory", "Approve a proposal (admins)", "Organisation memory", "memory:write", params=[MEMORY_ID], body=obj({"content": S, "userId": S}))
op("post", "/org/memories/{memoryId}/reject", "orgRejectMemory", "Reject a proposal (admins)", "Organisation memory", "memory:write", params=[MEMORY_ID], body=obj({"userId": S}))
op("delete", "/org/memories/{memoryId}", "orgDeleteMemory", "Delete an organisation memory", "Organisation memory", "memory:write", params=[MEMORY_ID])

# Knowledge
op("post", f"{P}/search", "searchWiki", "Search the project's wiki", "Knowledge", "knowledge:read", params=[PROJECT], body=ref("WikiSearch"))
op("post", f"{P}/sources/search", "searchSources", "Search source passages, with citations", "Knowledge", "knowledge:read", params=[PROJECT], body=ref("SourceSearch"))
op("post", f"{P}/kg/search", "searchGraph", "Search the evidence-backed knowledge graph", "Knowledge", "knowledge:read", params=[PROJECT], body=ref("GraphSearch"))
op("get", f"{P}/records/tables", "recordTables", "Synced record tables", "Knowledge", "knowledge:read", params=[PROJECT])
op("post", f"{P}/records/query", "queryRecords", "Query synced records", "Knowledge", "knowledge:read", params=[PROJECT], body=ANY)
op("post", f"{P}/sync/{{connector}}", "syncDocuments", "Push documents into the project", "Knowledge", "knowledge:write",
   params=[PROJECT, {"name": "connector", "in": "path", "required": True, "schema": S}], body=ANY)
op("post", f"{P}/records/{{connector}}", "syncRecords", "Push table rows into the project", "Knowledge", "knowledge:write",
   params=[PROJECT, {"name": "connector", "in": "path", "required": True, "schema": S}], body=ANY)

# Webhooks
WH_DESC = (
    "Deliveries are `POST`s of a WebhookDelivery with header `X-Memoryx-Signature: t=<unix>,v1=<hex HMAC-SHA256(secret, \"<t>.<body>\")>`. "
    "Answer 2xx; anything else is retried with backoff and the webhook is turned off after 15 failures in a row."
)
op("get", "/activity", "listActivity", "What agents did with memory (observability)", "Activity", "memory:read",
   description="Every memory call (capture, remember, context, search, answer, update, forget, organisation memory) with the key, end user, "
               "agent, run, session and conversation ids, the memories written or served, status and latency. Organisation admins see the "
               "whole organisation; anyone else, what their own keys did. Newest first; page with `before`.",
   params=[{"name": n, "in": "query", "schema": S} for n in ("userId", "agentId", "runId", "sessionId", "conversationId", "action", "keyId")]
          + [{"name": "before", "in": "query", "schema": I}, {"name": "limit", "in": "query", "schema": I}],
   response=obj({"ok": B, "scope": S, "next": {"type": ["integer", "null"]}, "activity": {"type": "array", "items": obj({
       "id": I, "at": S, "ownerId": S, "keyId": S, "keyKind": S, "projectId": S, "action": S, "userId": S, "agentId": S, "runId": S,
       "sessionId": S, "conversationId": S, "query": S, "status": I, "latencyMs": I, "eventId": S, "memoryIds": {"type": "array", "items": I}, "detail": ANY})}}))
op("post", "/capture", "captureTurn", "Save one turn from any AI tool", "Memory", "memory:write",
   description="One finished turn from any tool (Claude Code, Cursor, Codex, ChatGPT, your own agent): the person's message and the reply. "
               "Kept as a memories capture in the project (default your own), extracted in the background, and logged in Agent activity "
               "with `client` as the agent (unless `agentId` is given) and `conversationId` grouping the turns.",
   body=obj({"client": S, "conversationId": S, "sessionId": S, "user": S, "assistant": S, "projectId": S, "userId": S, "agentId": S}),
   response=obj({"ok": B, "eventId": S, "projectId": S}))
op("get", "/activity/conversation", "exportConversation", "Export one agent conversation as messages and Markdown", "Activity", "memory:read",
   description="One conversation (by conversation or session id) the caller may see, as organisation admin or through their own keys: the "
               "messages kept from its captures, oldest first, and the same as Markdown. To keep it in a wiki, send the Markdown to "
               "`POST /projects/{projectId}/sync/conversations` as one record whose id is the conversation id.",
   params=[{"name": "id", "in": "query", "required": True, "schema": S}],
   response=obj({"ok": B, "id": S, "userIds": STRS, "agentIds": STRS, "source": S, "markdown": S,
                 "turns": {"type": "array", "items": obj({"role": S, "content": S, "at": S, "agentId": S})}}))
op("post", "/activity/clear", "clearAgentMemory", "Erase what agents remember about end users (admins)", "Activity", "memory:write",
   description="Organisation admins only. Deletes end users' memory across the organisation (memories, kept messages, profiles and blocks "
               "written through service keys): one user (`userId`, as agents send it), one agent (`agentId`), both, or every end user "
               "(`all: true`). `people: true` also deletes the organisation's people's own memory in that scope (a person by their user id, "
               "an agent's memory of them, or everyone's); `activity: true` also deletes the matching activity rows. The clear itself is "
               "logged. Cannot be undone.",
   body=obj({"userId": S, "agentId": S, "all": B, "people": B, "activity": B}),
   response=obj({"ok": B, "deleted": I, "endUsers": I, "people": I, "projects": I, "activity": I}))
op("get", "/webhooks", "listWebhooks", "Your webhooks", "Webhooks", "memory:read", response=obj({"ok": B, "webhooks": {"type": "array", "items": ref("Webhook")}, "eventTypes": STRS}))
op("post", "/webhooks", "createWebhook", "Get memory changes pushed to a URL", "Webhooks", "memory:read", body=ref("NewWebhook"),
   response=obj({"ok": B, "webhook": ref("Webhook"), "secret": {"type": "string", "description": "Signing secret; shown once."}}), description=WH_DESC)
op("delete", "/webhooks/{webhookId}", "deleteWebhook", "Delete a webhook", "Webhooks", "memory:read", params=[WEBHOOK_ID])
op("post", "/webhooks/{webhookId}/test", "testWebhook", "Send a ping now", "Webhooks", "memory:read", params=[WEBHOOK_ID])
op("post", "/webhooks/{webhookId}/enable", "enableWebhook", "Turn on (resets failures)", "Webhooks", "memory:read", params=[WEBHOOK_ID])
op("post", "/webhooks/{webhookId}/disable", "disableWebhook", "Turn off", "Webhooks", "memory:read", params=[WEBHOOK_ID])

op("get", "/openapi.json", "openapi", "This description", "Meta", None)

for item in paths.values():
    for operation in item.values():
        scope = operation.get("x-required-scope")
        if scope:
            operation["description"] = (operation.get("description", "") + f"\n\nRequires the `{scope}` scope.").strip()

spec = {
    "openapi": "3.1.0",
    "info": {
        "title": "Memoryx agent API",
        "version": API_VERSION,
        "description": (
            "Memory, organisational knowledge and webhooks for agents.\n\n"
            "**Auth:** `Authorization: Bearer lwk_…` (Settings → API + MCP).\n\n"
            "**Keys:** *personal* keys act as their owner; *service* keys act for your product's end users: send `userId` "
            "and each end user's memory is kept apart. Keys may be limited to scopes (`memory:read`, `memory:write`, "
            "`knowledge:read`, `knowledge:write`), to projects, and may expire.\n\n"
            "**Limits:** per key, requests a second with bursts, and an optional daily quota; `429` with `Retry-After` when reached.\n\n"
            "**Versioning:** everything under `/api/v1` stays compatible: fields and routes are added, never removed or "
            "changed in meaning. Breaking changes get `/api/v2`, with `/api/v1` kept for at least 12 months."
        ),
        "license": {"name": "GPL-3.0-or-later"},
    },
    "servers": [{"url": "/api/v1/agent", "description": "This server"}, {"url": "https://{host}/api/v1/agent", "variables": {"host": {"default": "memoryx.example.com"}}}],
    "security": [{"apiKey": []}],
    "tags": [{"name": t} for t in ["Projects", "Memory", "Core memory", "Organisation memory", "Knowledge", "Webhooks", "Activity", "Meta"]],
    "paths": paths,
    "components": {
        "securitySchemes": {"apiKey": {"type": "http", "scheme": "bearer", "bearerFormat": "lwk_…", "description": "An API key from Settings → API + MCP."}},
        "schemas": SCHEMAS,
    },
    "webhooks": {
        "memoryChanges": {"post": {
            "summary": "Memory changes, batched", "description": WH_DESC,
            "parameters": [{"name": "X-Memoryx-Signature", "in": "header", "required": True, "schema": S}, {"name": "X-Memoryx-Webhook", "in": "header", "required": True, "schema": S}],
            "requestBody": {"content": {"application/json": {"schema": ref("WebhookDelivery")}}},
            "responses": {"200": {"description": "Received"}},
        }},
    },
}

OUT.write_text(json.dumps(spec, indent=2) + "\n")
print(f"wrote {OUT.relative_to(ROOT)}: {sum(len(v) for v in paths.values())} operations")
