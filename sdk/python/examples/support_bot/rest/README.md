# Support bot on LangGraph, using the Memoryx REST API (no SDK)

Same bot as `../support_bot.py`, but every Memoryx call is a plain HTTP
request (`memoryx_rest.py`, about 100 lines with `httpx`). Use this when you
don't want the SDK as a dependency, or as a map of the endpoints to port the
bot to another language.

| File | What |
|---|---|
| `memoryx_rest.py` | The 9 Memoryx calls the bot makes, one method each |
| `feed_sops_rest.py` | Loads SOP Markdown files into the organisation brain |
| `support_bot_rest.py` | The LangGraph agent: recall → agent ⇄ tools → learn |
| `../backend.py` | Customer, order and return lookups (demo data; replace with your systems) |
| `../sops/` | 4 demo SOPs |

## Setup, step by step

**1. Get the code and install** (Python 3.10+):
```bash
git clone https://github.com/specialshweta26/Wiki_memory.git
cd Wiki_memory/sdk/python/examples/support_bot/rest
python3 -m venv .venv && source .venv/bin/activate
pip install langgraph langchain-openai
```

**2. Create two keys** (in detail, with how to find the project id and SOP ids: [`sdk/KEYS-AND-IDS.md`](../../../../KEYS-AND-IDS.md)) at https://memoryx.onrender.com → Settings → API + MCP → Manage keys:

| Key | Kind | Permissions | Projects |
|---|---|---|---|
| SOP feeder | Personal | Read knowledge, Write knowledge | the SOP project |
| Support bot | **Service** | Read memory, Write memory, Read knowledge | the SOP project |

**3. Find the SOP project's id** (a shared project such as *Company*):
```bash
curl -s -H "Authorization: Bearer $MEMORYX_FEEDER_KEY" https://memoryx.onrender.com/api/v1/agent/projects
```

**4. Settings** (keep this file out of git):
```bash
export MEMORYX_URL=https://memoryx.onrender.com
export SOP_PROJECT_ID=ws_...
export MEMORYX_FEEDER_KEY=lwk_...      # personal key
export MEMORYX_SERVICE_KEY=lwk_...     # service key
export OPENAI_API_KEY=sk-...
```

**5. Load the SOPs** (re-run whenever they change):
```bash
python feed_sops_rest.py ../sops
```
Wait a few minutes for the ingest worker to index them.

**6. Talk to the bot:**
```bash
python support_bot_rest.py --customer cus_1002 "My boots still haven't arrived. Where are they?"
python support_bot_rest.py --customer cus_1002 --show-brains    # chat; prints what each brain gave
```

## The endpoints it uses

All under `$MEMORYX_URL/api/v1/agent`, with `Authorization: Bearer <key>`.
Full reference: `$MEMORYX_URL/api/v1/agent/openapi.json`.

| When | Request | Body |
|---|---|---|
| Load SOPs | `POST /projects/{id}/sync/sops` | `{table, upserts: [{id, title, content, updatedAt}], runId}` |
| … end of load | `POST /projects/{id}/sync/sops/finish` | `{table, runId}` (removes SOPs not sent) |
| Recall: SOPs | `POST /projects/{id}/sources/search` | `{query, topK, maxChars, preferPaths: ["raw/sources/sops/"]}` |
| Recall: lessons | `POST /org/memories/search` | `{query, userId, limit, scopes: ["org","team"]}` |
| Recall: customer | `POST /projects/{id}/context` | `{query, userId, agentId, scopes: ["user"], maxTokens}` |
| Tool: search memory | `POST /projects/{id}/memories/search` | `{query, userId, agentId, limit}` |
| Tool: remember | `POST /projects/{id}/memories` | `{content, userId, agentId}` |
| Tool: propose lesson | `POST /org/memories` | `{content, visibility: "org", userId, kind}` |
| Learn (after each turn) | `POST /projects/{id}/memories` | `{messages: [user, assistant], userId, agentId, infer: true, async: true}` |

For example, the customer's memory before a turn:
```bash
curl -s -X POST "$MEMORYX_URL/api/v1/agent/projects/$SOP_PROJECT_ID/context" \
  -H "Authorization: Bearer $MEMORYX_SERVICE_KEY" -H "Content-Type: application/json" \
  -d '{"query":"where is my order","userId":"cus_1002","agentId":"support-bot","scopes":["user"],"maxTokens":800}'
```

`userId` is your customer's id. With a **service key** each customer's memory
is kept apart; a personal key ignores `userId` and uses its owner, so always
use the service key for the bot.

Errors come back as `{"ok": false, "error": "..."}`: `403` a missing scope,
`404` an unknown project, `429` the key's rate limit or daily quota (see
`Retry-After`).

## Tested

Locally, with a service key and the server's chat model:
- Late boots: treated as lost after 8 days with no scan (SOP-SHP-01); a free
  replacement or a refund offered. Passed twice in a row.
- Stuck return: a carrier trace was opened (SOP-RET-01).
- "Only email me": remembered on the next visit.
- Another customer asking about Daniel: refused.
