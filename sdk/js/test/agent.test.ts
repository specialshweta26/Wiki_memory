import assert from "node:assert/strict"
import test from "node:test"
import { AgentMemory, MemoryClient } from "../src/index.js"
import { createMastraAgentTools } from "../src/integrations/mastra.js"

type Stored = { id: number; content: string; kind: string; userId: string; agentId: string; createdAt: string }

function stored(id: number, content: string, kind = "fact", userId = "asha", agentId = "tutor"): Stored {
  return { id, content, kind, userId, agentId, createdAt: "2026-11-30T09:00:00Z" }
}

/** Routes by method and path so tests do not depend on call order. */
function fakeServer() {
  const memories = new Map<number, Stored>([
    [1, stored(1, "Answer in three bullet points with page numbers", "preference")],
    [2, stored(2, "Exam is on 12 December", "event")],
    [3, stored(3, "Ravi likes tea", "fact", "ravi")],
  ])
  const projects: string[] = []
  const ok = (payload: Record<string, unknown>) => new Response(JSON.stringify({ ok: true, ...payload }), { status: 200 })
  const fetchImpl: typeof fetch = async (input, init) => {
    const url = new URL(String(input))
    const [project, ...rest] = url.pathname.split("/projects/")[1].split("/")
    projects.push(project)
    const path = `/${rest.join("/")}`
    const method = init?.method ?? "GET"
    const body = typeof init?.body === "string" ? (JSON.parse(init.body) as Record<string, any>) : {}
    if (method === "GET" && path === "/memories") return ok({ memories: [...memories.values()].filter((m) => m.userId === "asha") })
    if (method === "POST" && path === "/memories/search") {
      const words = String(body.query).toLowerCase().split(/\s+/)
      return ok({ memories: [...memories.values()].filter((m) => m.userId === body.userId && words.some((w) => m.content.toLowerCase().includes(w))), messages: [] })
    }
    if (method === "POST" && path === "/memories/answer") return ok({ result: { answer: "On 12 December.", queries: [], memories: [], messages: [] } })
    if (method === "POST" && path === "/memories") {
      const id = Math.max(...memories.keys()) + 1
      const text = body.content ?? body.messages[0].content
      memories.set(id, stored(id, text, body.kind ?? "fact", body.userId ?? "", body.agentId ?? ""))
      return ok({ results: [{ id, memory: text, event: "ADD" }] })
    }
    const match = path.match(/^\/memories\/(\d+)$/)
    if (match) {
      const id = Number(match[1])
      const found = memories.get(id)
      if (!found) return new Response(JSON.stringify({ ok: false, error: `Unknown memory: ${id}` }), { status: 404 })
      if (method === "GET") return ok({ memory: found })
      if (method === "PATCH") {
        found.content = body.content
        return ok({ memory: found })
      }
      memories.delete(id)
      return ok({ deleted: 1 })
    }
    if (path === "/sources/search") return ok({ results: [{ title: "History of India", path: `raw/sources/${project}.pdf`, snippet: "Pulakeshin II defeated Harsha" }] })
    if (path === "/kg/search")
      return ok({
        entities: ["Harsha"],
        facts: [{ subject: "Pulakeshin II", predicate: "defeated", object: "Harsha", statement: "Pulakeshin II defeated Harsha", evidence: [{ sourcePath: "raw/sources/history.pdf", page: 141 }] }],
      })
    if (path === "/search") return ok({ results: [] })
    return new Response(JSON.stringify({ ok: false, error: `no route ${method} ${path}` }), { status: 404 })
  }
  return { memories, projects, fetchImpl }
}

function agentMemory(server: ReturnType<typeof fakeServer>, knowledge = true, extra: Partial<ConstructorParameters<typeof AgentMemory>[0]> = {}) {
  return new AgentMemory({
    memory: new MemoryClient({ projectId: "personal", fetch: server.fetchImpl }),
    knowledge: knowledge ? new MemoryClient({ projectId: "tutor-eval", fetch: server.fetchImpl }) : undefined,
    userId: "asha",
    agentId: "tutor",
    ...extra,
  })
}

test("recall keeps standing preferences for unrelated questions", async () => {
  const block = await agentMemory(fakeServer()).recallPrompt("Who defeated Harsha?")
  assert.match(block, /three bullet points/)
  assert.doesNotMatch(block, /Exam is on/)
})

test("tools split personal memory from organization knowledge", async () => {
  const server = fakeServer()
  const agent = agentMemory(server)
  assert.deepEqual(
    agent.tools().map((t) => t.name),
    ["search_memory", "ask_memory", "save_memory", "correct_memory", "forget_memory", "search_sources", "search_knowledge_graph", "search_wiki"],
  )
  assert.match(await agent.callTool("search_sources", { query: "Harsha" }), /raw\/sources\/tutor-eval\.pdf/)
  assert.match(await agent.callTool("search_knowledge_graph", '{"query":"Harsha"}'), /history\.pdf p\. 141/)
  assert.deepEqual([...new Set(server.projects)], ["tutor-eval"])
  assert.match(await agent.callTool("search_memory", { query: "exam" }), /#2 \[event\] Exam is on 12 December \(saved 2026-11-30\)/)
  assert.equal(await agent.callTool("ask_memory", { question: "When is my exam?" }), "On 12 December.")
  const memoryOnly = agentMemory(server, false)
  assert.ok(!memoryOnly.tools().some((t) => t.name === "search_sources"))
  assert.doesNotMatch(memoryOnly.instructions(), /search_sources/)
})

test("save, correct, forget, and ownership", async () => {
  const server = fakeServer()
  const agent = agentMemory(server)
  assert.match(await agent.callTool("save_memory", { content: "Prefers Hindi terms", kind: "nonsense" }), /^ADD #4/)
  assert.equal(server.memories.get(4)?.kind, "fact")
  assert.equal(await agent.callTool("correct_memory", { memory_id: 2, content: "Exam is on 14 December" }), "Corrected #2: Exam is on 14 December")
  assert.equal(await agent.callTool("correct_memory", { memory_id: 3, content: "hijack" }), "No memory #3 for this user.")
  assert.equal(server.memories.get(3)?.content, "Ravi likes tea")
  assert.equal(await agent.callTool("forget_memory", { memory_id: 99 }), "No memory #99 for this user.")
  assert.equal(await agent.callTool("forget_memory", { memory_id: 4 }), "Forgot #4.")
  assert.ok(!server.memories.has(4))
})

test("errors and bad calls come back as text", async () => {
  const down: typeof fetch = async () => new Response(JSON.stringify({ ok: false, error: "database offline" }), { status: 500 })
  const agent = new AgentMemory({ memory: new MemoryClient({ fetch: down }), knowledge: new MemoryClient({ fetch: down }), userId: "asha" })
  assert.match(await agent.callTool("search_sources", { query: "x" }), /database offline/)
  assert.equal(await agent.recallPrompt("x"), "")
  assert.equal(await agent.callTool("nope"), "Unknown tool: nope")
  assert.match(await agent.callTool("search_wiki", "{oops"), /not valid JSON/)
  assert.equal(await agent.callTool("search_wiki", {}), "search_wiki: missing query")
})

test("descriptions, raw client formats, turn, and Mastra", async () => {
  const server = fakeServer()
  const agent = agentMemory(server, true, { descriptions: { search_sources: "Search the policy manuals." }, knowledgeName: "the policy manuals" })
  const functions = Object.fromEntries(agent.openaiFunctions().map((f) => [f.function.name, f.function]))
  assert.equal(functions.search_sources.description, "Search the policy manuals.")
  assert.match(functions.search_wiki.description, /the policy manuals/)
  assert.equal(agent.anthropicTools().find((t) => t.name === "save_memory")?.input_schema.properties.kind.enum?.[1], "preference")

  const turn = await agent.turn("Who defeated Harsha?", () => "Pulakeshin II", { instructions: "You are a tutor." })
  assert.match(turn.system, /You are a tutor\.[\s\S]*three bullet points/)
  assert.equal(turn.events[0].event, "ADD")

  const tools = (await createMastraAgentTools(agent)) as Record<string, { execute: (input: Record<string, unknown>) => Promise<{ result: string }> }>
  assert.match((await tools.search_knowledge_graph.execute({ query: "Harsha" })).result, /p\. 141/)
})
