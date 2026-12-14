# Customer support bot: LangGraph + Memoryx second brain

| Part | What | Where |
|---|---|---|
| **Organisation brain** | Support SOPs (passages, wiki, graph facts) and approved support lessons | a Memoryx project, fed by `feed_sops.py` |
| **Customer brain** | What each customer told us: preferences, open problems, promises | Memoryx memory, one per customer (service key + `user_id`) |
| **Company systems** | Customer details, order status, returns | `backend.py` (demo data: replace with your CRM / OMS / returns APIs) |

```
START → recall ─▶ agent ⇄ tools ─▶ learn → END
        SOP passages +            the turn is stored in the customer's
        customer memory           brain; lasting facts are extracted
```

Tools the agent has: `get_customer_details`, `get_order_status`,
`get_return_details`, `escalate`, `propose_support_lesson`, plus the memory
tools (`search_memory`, `save_memory`, `correct_memory`, `forget_memory`,
`ask_memory`) and SOP search (`search_sources`, `search_wiki`,
`search_knowledge_graph`).

## Run it on the Render deployment

How to create the keys and find the project id, step by step: [`sdk/KEYS-AND-IDS.md`](../../../KEYS-AND-IDS.md).
A TypeScript version is in `sdk/js/examples/support-bot-rest/`.

1. **Keys** at <https://memoryx.onrender.com> → Settings → API + MCP → Manage keys:
   - *SOP feeder*: a personal key with **knowledge:read + knowledge:write**,
     limited to the SOP project.
   - *Support bot*: a **service key** with **memory:read, memory:write,
     knowledge:read**. Each customer id is sent as `user_id`, so every
     customer's memory stays separate.
   - Optional: a personal full-access key as `MEMORYX_MODEL_TOKEN` to use the
     server's chat model (`--via-server`) instead of your own OpenAI key.
2. **SOP project**: a shared project (for example *Company*). Its id:
   `curl -H "Authorization: Bearer $KEY" https://memoryx.onrender.com/api/v1/agent/projects`
3. **Feed the SOPs** (re-run whenever they change; edits re-ingest, removed files are removed):
   ```bash
   pip install memoryx-sdk langgraph langchain-openai
   export LLM_WIKI_API_BASE_URL=https://memoryx.onrender.com SOP_PROJECT_ID=ws_...
   LLM_WIKI_API_TOKEN=<SOP feeder key> python feed_sops.py sops/
   ```
   The Render ingest worker indexes them; give it a few minutes.
4. **Talk to the bot** as a demo customer (`cus_1001` Priya, gold tier; `cus_1002` Daniel):
   ```bash
   export LLM_WIKI_API_TOKEN=<service key> OPENAI_API_KEY=sk-...
   python support_bot.py --customer cus_1002 "My boots still haven't arrived. Where are they?"
   python support_bot.py --customer cus_1002 --show-brains   # chat, printing what each brain gave
   ```

## Make it yours

- **SOPs**: put your SOP Markdown files in `sops/` (or point `feed_sops.py`
  at your folder). Give each SOP an id in its title (`SOP-RET-01`) so answers
  can cite it.
- **Systems**: replace the methods in `backend.py` with calls to your
  systems. Keep each lookup bound to the signed-in customer, as the demo
  does, so the model can never read another customer's data.
- **Day counts**: return computed values (`days_since_last_scan`, …) from
  your lookups. Models apply SOP thresholds far more reliably to a given number
  than to dates they must subtract.
- **Lessons**: `propose_support_lesson` writes to organisation memory as a
  proposal; an admin approves it (web app, or `org_approve`), and every agent
  then sees it in its recall.
- **Webhooks**: to sync what the bot learns into your CRM, add a webhook
  (`client.create_webhook(url, events=["memory.added"])`); each event names
  the customer (`userId`).

## What was checked

Locally against the same server code, with a service key and the server's
chat model:
- The late parcel was declared lost (8 days with no scan, SOP-SHP-01), with a
  replacement or refund offered.
- The stuck return was answered with a carrier trace (SOP-RET-01).
- A refund over USD 200 was escalated (SOP-ESC-01).
- Daniel's "email only" preference was remembered on his next visit.
- Priya could not see Daniel's details.

Rule-following depends on the model: a smaller model needed the explicit "check
every numbered rule" instruction in `ROLE`.
