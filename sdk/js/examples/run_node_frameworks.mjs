import { MemoryClient, chatTurn } from "llm-wiki-client"
import { createMastraMemoryTools } from "llm-wiki-client/mastra"

const baseUrl = process.env.LLM_WIKI_API_BASE_URL
const token = process.env.LLM_WIKI_API_TOKEN
const projectId = process.env.LLM_WIKI_PROJECT_ID
const client = new MemoryClient({ apiKey: token, baseUrl, projectId })
const scope = { userId: "shweta", agentId: "travel-agent", projectId }

console.log("\n== Vercel AI SDK chatTurn ==")
const turn = await chatTurn(
  client,
  "Should I book an Airbnb by the beach?",
  ({ system }) => (system.includes("Airbnb") || system.includes("beach") ? "Book an Airbnb by the beach." : "No stay preference stored."),
  scope,
)
console.log("created", turn.events.map((event) => event.id).filter(Boolean).join(" "))
console.log(turn.system.split("\n").slice(0, 4).join("\n"))
console.log("reply:", turn.reply)

console.log("\n== Mastra remember / memorize ==")
const tools = await createMastraMemoryTools(client, scope)
const remembered = await tools.remember.execute({ question: "beach Airbnb" })
console.log(remembered.answer.split("\n").slice(0, 4).join("\n"))
const saved = await tools.memorize.execute({ statement: "I want a quiet Airbnb near the beach." })
console.log(saved.detail)
const again = await tools.remember.execute({ question: "quiet Airbnb beach" })
const line = again.answer.split("\n").find((item) => item.includes("quiet"))
console.log(line || again.answer.split("\n")[0])
