import { MemoryClient, chatTurn } from "../../sdk/js/dist/src/index.js"
import { createMastraMemoryTools } from "../../sdk/js/dist/src/integrations/mastra.js"

const client = new MemoryClient({
  apiKey: process.env.LLM_WIKI_API_TOKEN,
  baseUrl: process.env.LLM_WIKI_API_BASE_URL,
  projectId: process.env.LLM_WIKI_PROJECT_ID,
})
const scope = { userId: "asha", agentId: "docs-guide", projectId: process.env.LLM_WIKI_PROJECT_ID }

function clip(text, lines = 6) {
  return text.split("\n").slice(0, lines).join("\n")
}

console.log("\n== Vercel AI SDK")
const turn = await chatTurn(
  client,
  "Should I book an Airbnb by the beach?",
  ({ system }) => (system.includes("Airbnb") || system.includes("beach") ? "Book an Airbnb by the beach." : "No stay preference stored."),
  scope,
)
console.log(clip(turn.system, 4))
console.log("reply:", turn.reply)
console.log("events:", turn.events.map((event) => event.id).filter(Boolean).join(" ") || "(none)")

console.log("\n== Mastra")
const tools = await createMastraMemoryTools(client, scope)
const remembered = await tools.remember.execute({ question: "beach Airbnb" })
console.log(clip(remembered.answer, 6))
const saved = await tools.memorize.execute({ statement: "I want a quiet Airbnb near the beach." })
console.log(saved.detail)
const again = await tools.remember.execute({ question: "quiet Airbnb beach" })
console.log(again.answer.split("\n").find((line) => line.includes("quiet")) || clip(again.answer, 3))

for (const event of turn.events) {
  if (event.id) await client.delete(event.id).catch(() => undefined)
}
const found = await client.search("quiet Airbnb beach", { agentId: "docs-guide", limit: 5 })
for (const memory of found.memories) {
  if (memory.content.includes("quiet Airbnb")) await client.delete(memory.id).catch(() => undefined)
}
