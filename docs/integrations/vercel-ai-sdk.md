# Vercel AI SDK

`chatTurn` is the memory loop for a Vercel AI SDK app: search, call `generateText`, store the turn. The Vercel model stays yours. Agilitas-Mind supplies the system block and the memory write.

## Overview

1. Create a `MemoryClient` pointed at the desktop API or the hosted server.
2. Pass a `generate` function that calls `generateText` with the memory block as `system`.
3. Read `reply`. `system` is empty when nothing relevant is stored.

## Setup

```bash
cd sdk/js && npm install && npm run build
npm install llm-wiki-client ./sdk/js
npm install ai @ai-sdk/openai
```

## One turn

```ts
import { generateText } from "ai"
import { openai } from "@ai-sdk/openai"
import { MemoryClient, chatTurn } from "llm-wiki-client"

const client = new MemoryClient({ projectId: "prj_..." })

const turn = await chatTurn(
  client,
  "Should I book an Airbnb by the beach?",
  ({ prompt, system }) =>
    generateText({
      model: openai("gpt-5-mini"),
      system,
      prompt,
    }).then((result) => result.text),
  { userId: "asha", agentId: "travel", projectId: "prj_..." },
)

console.log(turn.system)
console.log(turn.reply)
```

Set `capture: false` on the scope when you want recall without storing the turn.

`gatherEvidence` is the cited path. It searches sources, wiki pages, and the knowledge graph in parallel and returns a prompt block that names files.

```ts
import { gatherEvidence } from "llm-wiki-client"

const evidence = await gatherEvidence(client, "support hours")
```

## Code execution

`docs/integrations/execute_node.mjs` runs `chatTurn` with a local `generate`, then the Mastra tools. `execute_guides.py` launches it.

```bash
npm --prefix sdk/js run build
python docs/integrations/execute_guides.py
```

The Vercel section of [recorded-run.md](recorded-run.md) shows the memory block and the reply. The sample does not call OpenAI. Swap the `generate` function for `generateText` when you want the real model.
