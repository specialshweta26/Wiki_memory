# Support bot in TypeScript: LangGraph.js + Memoryx REST API (no SDK)

The TypeScript version of the support bot in
`sdk/python/examples/support_bot/`: same graph, tools, brains and SOPs. It
uses Node's built-in `fetch`; the only dependencies are LangGraph.js, the
OpenAI chat model and zod.

| File | What |
|---|---|
| `memoryx.ts` | Every Memoryx call the bot makes, one method each |
| `feed-sops.ts` | Loads SOP Markdown files into the organisation brain |
| `support-bot.ts` | The agent: recall → agent ⇄ tools → learn |
| `backend.ts` | Customer, order and return lookups (demo data; replace with your systems) |

Demo SOPs: `sdk/python/examples/support_bot/sops/` (shared with the Python
version; `feed-sops.ts` uses them by default).

```
Organisation brain   SOP passages + approved support lessons
Customer brain       this customer's memory (service key + userId)
Company systems      get_customer_details, get_order_status, get_return_details, escalate

START → recall ─▶ agent ⇄ tools ─▶ learn → END
```

## Setup, step by step

1. **Keys and project id**: follow [`sdk/KEYS-AND-IDS.md`](../../../KEYS-AND-IDS.md):
   a feeder key (write knowledge), a service key (read/write memory, read
   knowledge) and the SOP project's id.
2. **Install** (Node 20+):
   ```bash
   git clone https://github.com/specialshweta26/Wiki_memory.git
   cd Wiki_memory/sdk/js/examples/support-bot-rest
   npm install
   ```
3. **Settings** (keep them out of git):
   ```bash
   export MEMORYX_URL=https://memoryx.onrender.com SOP_PROJECT_ID=ws_...
   export MEMORYX_FEEDER_KEY=lwk_... MEMORYX_SERVICE_KEY=lwk_... OPENAI_API_KEY=sk-...
   ```
4. **Load the SOPs**, and again whenever they change:
   ```bash
   npm run feed-sops                     # or: npx tsx feed-sops.ts path/to/your/sops
   ```
   Indexing takes a few minutes.
5. **Talk to the bot** (demo customers: `cus_1001` Priya, gold tier; `cus_1002` Daniel):
   ```bash
   npx tsx support-bot.ts --customer cus_1002 "My boots still haven't arrived. Where are they?"
   npx tsx support-bot.ts --customer cus_1002 --show-brains      # chat; prints what each brain gave
   ```
   Without an OpenAI key, `--via-server` uses the Memoryx server's chat model
   (set `MEMORYX_MODEL_TOKEN` to a personal full-access key).

## Make it yours

- **Systems**: replace the methods of `Backend` in `backend.ts` with calls to
  your CRM, order and returns systems. Keep each lookup bound to the signed-in
  customer, and return day counts (`daysSinceLastScan`, …) next to dates.
- **SOPs**: your Markdown files, one SOP each, with its code on the first line
  (`# SOP-RET-01: Returns and refunds`). See `KEYS-AND-IDS.md` for how ids work.
- **In a web app**: call `buildSupportBot(api, customerId, new Backend(customerId), model)`
  per signed-in customer, and `bot.invoke({messages: [new HumanMessage(text)]}, {configurable: {thread_id}})`
  per message; keep one `thread_id` per conversation.
- **Erasure**: `api.forgetCustomer(customerId)` deletes everything remembered about a customer.

## Endpoints

The same 9 calls as the Python REST version; see the endpoint table in
[`sdk/python/examples/support_bot/rest/README.md`](../../../python/examples/support_bot/rest/README.md)
or `$MEMORYX_URL/api/v1/agent/openapi.json`.

## Tested

Locally, with a service key and the server's chat model:
- Late boots treated as lost (8 days with no scan, SOP-SHP-01): 3 runs out of 3.
- Gold customer's tent return allowed under the 60-day window (SOP-RET-01).
- Stuck return: a carrier trace was opened.
- "Only email me" was remembered on the next visit.
- Priya asking for Daniel's order got only her own.
