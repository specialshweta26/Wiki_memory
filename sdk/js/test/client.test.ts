import assert from "node:assert/strict"
import test from "node:test"
import { LlmWikiError, MemoryClient, chatTurn, gatherEvidence, memoryMiddleware, saveMemoryText, searchMemoryText } from "../src/index.js"

function memory(content = "User likes page citations") {
  return {
    id: 7,
    content,
    kind: "preference",
    origin: "user_stated",
    userId: "asha",
    agentId: "planner",
    runId: "run-1",
    quote: "",
    sessionId: "",
    confidence: 0.9,
    metadata: {},
    createdAt: "2026-12-02T00:00:00Z",
    updatedAt: "2026-12-02T00:00:00Z",
    score: 0.8,
  }
}

function bodyOf(call: { body?: Record<string, unknown> }): Record<string, unknown> {
  assert.ok(call.body)
  return call.body
}

function script(responses: Array<{ status: number; body: unknown }>) {
  const calls: Array<{ url: string; method: string; headers: Record<string, string>; body?: Record<string, unknown> }> = []
  const fetchImpl: typeof fetch = async (input, init) => {
    const next = responses.shift()
    if (!next) throw new Error("unexpected request")
    const body = typeof init?.body === "string" ? (JSON.parse(init.body) as Record<string, unknown>) : undefined
    const headers = Object.fromEntries(new Headers(init?.headers).entries())
    calls.push({ url: String(input), method: init?.method ?? "GET", headers, body })
    return new Response(typeof next.body === "string" ? next.body : JSON.stringify(next.body), { status: next.status })
  }
  return { calls, fetchImpl }
}

test("hosted key uses the agent prefix and a bearer token", async () => {
  const transport = script([{ status: 200, body: { ok: true, memories: [] } }])
  const client = new MemoryClient({ apiKey: "lwk_secret", projectId: "desk", fetch: transport.fetchImpl })
  await client.list({ user_id: "asha" })
  assert.equal(transport.calls[0].url, "http://127.0.0.1:19828/api/v1/agent/projects/desk/memories?userId=asha")
  assert.equal(transport.calls[0].headers.authorization, "Bearer lwk_secret")
})

test("explicit prefix replaces a base url that already includes /api/v1", async () => {
  const transport = script([{ status: 200, body: { ok: true, results: [] } }])
  const client = new MemoryClient({
    apiKey: "local-token",
    baseUrl: "http://wiki.test/api/v1/",
    prefix: "/api/v1/custom/",
    fetch: transport.fetchImpl,
  })
  await client.searchWiki("rivers")
  assert.equal(transport.calls[0].url, "http://wiki.test/api/v1/custom/projects/current/search")
  assert.equal(bodyOf(transport.calls[0]).topK, undefined)
})

test("add and search speak camelCase and accept mem0 filters", async () => {
  const transport = script([
    { status: 200, body: { ok: true, projectId: "p1", results: [{ id: 3, memory: "Asha prefers citations", event: "ADD" }] } },
    { status: 200, body: { ok: true, projectId: "p1", memories: [memory()], messages: [{ id: 1, sessionId: "s", speaker: "user", content: "cite pages", context: "", score: 0.4 }] } },
  ])
  const client = new MemoryClient({ projectId: "p1", fetch: transport.fetchImpl })
  const added = await client.add({
    messages: [
      { role: "user", content: "cite pages" },
      { role: "assistant", content: "I will" },
    ],
    userId: "asha",
    agent_id: "planner",
    filters: { run_id: "run-1" },
  })
  assert.equal(added.results[0].event, "ADD")
  assert.deepEqual(transport.calls[0].body, {
    userId: "asha",
    agentId: "planner",
    runId: "run-1",
    messages: [
      { role: "user", content: "cite pages" },
      { role: "assistant", content: "I will" },
    ],
    infer: true,
  })
  const found = await client.search("citations", { filters: { user_id: "asha" }, top_k: 4 })
  assert.equal(found.memories[0].kind, "preference")
  assert.equal(found.messages[0].content, "cite pages")
  assert.deepEqual(transport.calls[1].body, { query: "citations", userId: "asha", limit: 4 })
})

test("timestamp, replaced memories and event time", async () => {
  const old = {
    ...memory("Asha works at Acme"),
    observedAt: "2023-05-08T13:56:00Z",
    validFrom: "2021-09-01T00:00:00Z",
    validTo: "2024-03-01T00:00:00Z",
    replacedBy: 9,
    lastAccessedAt: "2026-12-03T00:00:00Z",
    accessCount: 2,
  }
  const transport = script([
    { status: 200, body: { ok: true, projectId: "p", results: [] } },
    { status: 200, body: { ok: true, projectId: "p", memories: [old, { ...memory("Asha works at Globex"), id: 9 }], messages: [] } },
  ])
  const client = new MemoryClient({ projectId: "p", fetch: transport.fetchImpl })
  await client.add({ messages: [{ role: "user", content: "I work at Acme" }], userId: "asha", timestamp: 1683554160 })
  assert.equal(bodyOf(transport.calls[0]).timestamp, 1683554160)
  const found = await client.search("Where did Asha work before?", { userId: "asha", include_replaced: true })
  assert.equal(bodyOf(transport.calls[1]).includeReplaced, true)
  const [was, now] = found.memories
  assert.deepEqual(
    [was.observedAt, was.validFrom, was.validTo, was.replacedBy, was.lastAccessedAt, was.accessCount],
    ["2023-05-08T13:56:00Z", "2021-09-01T00:00:00Z", "2024-03-01T00:00:00Z", 9, "2026-12-03T00:00:00Z", 2],
  )
  assert.equal(now.validTo, undefined)
})

test("async add, event, profile, budget, rerank and entities", async () => {
  const transport = script([
    { status: 200, body: { ok: true, projectId: "p", eventId: "evt_1", status: "PENDING", results: [] } },
    {
      status: 200,
      body: {
        ok: true,
        event: {
          id: "evt_1",
          status: "SUCCEEDED",
          results: [{ id: 4, memory: "Asha moved to Pune", event: "ADD" }],
          createdAt: "2026-12-03T00:00:00Z",
          finishedAt: "2026-12-03T00:00:02Z",
        },
      },
    },
    { status: 200, body: { ok: true, profile: { content: "**Who**\nAsha", memoryCount: 3, builtAt: "2026-12-03T00:00:03Z", cached: true } } },
    { status: 200, body: { ok: true, projectId: "p", memories: [{ ...memory(), entities: ["asha", "pune"] }], messages: [] } },
  ])
  const client = new MemoryClient({ projectId: "p", fetch: transport.fetchImpl })
  const added = await client.add({ messages: [{ role: "user", content: "I moved to Pune" }], userId: "asha", async: true })
  assert.deepEqual([added.eventId, added.status], ["evt_1", "PENDING"])
  assert.equal(bodyOf(transport.calls[0]).async, true)
  const done = await client.event("evt_1")
  assert.ok(transport.calls[1].url.endsWith("/projects/p/memories/events/evt_1"), transport.calls[1].url)
  assert.deepEqual([done.status, done.results[0].memory], ["SUCCEEDED", "Asha moved to Pune"])
  const profile = await client.profile({ userId: "asha", refresh: true })
  assert.ok(transport.calls[2].url.includes("/memories/profile?userId=asha&refresh=true"), transport.calls[2].url)
  assert.deepEqual([profile.memoryCount, profile.cached], [3, true])
  const found = await client.search("Where does Asha live?", { userId: "asha", max_tokens: 200, rerank: true })
  assert.deepEqual([bodyOf(transport.calls[3]).maxTokens, bodyOf(transport.calls[3]).rerank], [200, true])
  assert.deepEqual(found.memories[0].entities, ["asha", "pune"])
})

test("literal add omits empty scope and skips infer", async () => {
  const transport = script([{ status: 200, body: { ok: true, projectId: "p", results: [] } }])
  const client = new MemoryClient({ fetch: transport.fetchImpl })
  await client.add({ content: "Remember the gate code", kind: "fact" })
  assert.deepEqual(transport.calls[0].body, { content: "Remember the gate code", kind: "fact" })
})

test("answer, update, delete, and history", async () => {
  const transport = script([
    { status: 200, body: { ok: true, projectId: "p", result: { answer: "Page citations", queries: ["citations"], memories: [memory()], messages: [] } } },
    { status: 200, body: { ok: true, memory: memory("Updated") } },
    { status: 200, body: { ok: true, deleted: 7 } },
    { status: 200, body: { ok: true, deleted: 2 } },
    { status: 200, body: { ok: true, memoryId: 7, history: [{ event: "REPLACE", oldContent: "a", newContent: "b", actor: "user", at: "t" }] } },
  ])
  const client = new MemoryClient({ fetch: transport.fetchImpl })
  const answer = await client.answer("what style?", { userId: "asha", plan: false })
  assert.equal(answer.answer, "Page citations")
  assert.equal((await client.update(7, "Updated")).content, "Updated")
  assert.equal(transport.calls[1].method, "PATCH")
  assert.equal(await client.delete(7), 7)
  assert.equal(await client.deleteAll({ userId: "asha", all: true }), 2)
  assert.ok(transport.calls[3].url.includes("userId=asha"))
  assert.ok(transport.calls[3].url.includes("all=true"))
  const history = await client.history(7)
  assert.equal(history[0].oldContent, "a")
})

test("calls on one memory send the user they are for", async () => {
  const one = { status: 200, body: { ok: true, memory: memory(), deleted: 7, history: [] } }
  const transport = script([one, one, one, one, one])
  const client = new MemoryClient({ fetch: transport.fetchImpl, projectId: "p" })
  await client.get(7, { userId: "a b" })
  await client.update(7, "Updated", { user_id: "asha" })
  await client.delete(7, { userId: "asha" })
  await client.history(7, { userId: "asha" })
  await client.get(7)
  assert.ok(transport.calls[0].url.endsWith("/memories/7?userId=a+b"), transport.calls[0].url)
  assert.deepEqual(transport.calls[1].body, { content: "Updated", userId: "asha" })
  assert.ok(transport.calls[2].url.endsWith("/memories/7?userId=asha"))
  assert.ok(transport.calls[3].url.endsWith("/memories/7/history?userId=asha"))
  assert.ok(transport.calls[4].url.endsWith("/memories/7"), "no user, no userId")
})

test("evidence routes encode the project id", async () => {
  const transport = script([
    { status: 200, body: { ok: true, results: [{ path: "wiki/rivers.md", title: "Rivers", snippet: "Nile", score: 1 }] } },
    { status: 200, body: { ok: true, results: [{ title: "Atlas", path: "raw/sources/atlas.pdf", snippet: "Nile p2", score: 0.5 }] } },
    {
      status: 200,
      body: {
        ok: true,
        projectId: "p",
        entities: ["Nile"],
        facts: [
          {
            subject: "Nile",
            predicate: "located_in",
            object: "Africa",
            statement: "The Nile is in Africa",
            date: "2020",
            confidence: 0.7,
            evidence: [{ sourcePath: "raw/sources/atlas.pdf", page: 2, quote: "in Africa" }],
          },
        ],
      },
    },
  ])
  const client = new MemoryClient({ projectId: "proj/1", fetch: transport.fetchImpl })
  const wiki = await client.searchWiki("nile", { topK: 3, includeContent: true })
  const sources = await client.searchSources("nile", { preferPaths: ["raw/sources/atlas.pdf"], maxChars: 8000 })
  const graph = await client.searchGraph("nile", { maxFacts: 12 })
  assert.equal(wiki[0].path, "wiki/rivers.md")
  assert.ok(transport.calls[0].url.includes("/projects/proj%2F1/search"))
  assert.equal(bodyOf(transport.calls[0]).includeContent, true)
  assert.equal(sources[0].path, "raw/sources/atlas.pdf")
  assert.equal(graph.facts[0].evidence[0].page, 2)
  assert.equal(bodyOf(transport.calls[2]).maxFacts, 12)
})

test("api errors preserve status and a non-JSON body fails", async () => {
  const transport = script([
    { status: 400, body: { ok: false, error: "query is required" } },
    { status: 502, body: "nope" },
  ])
  const client = new MemoryClient({ fetch: transport.fetchImpl })
  await assert.rejects(() => client.search("   "), /query is required/)
  await assert.rejects(() => client.list(), (err: unknown) => err instanceof LlmWikiError && err.status === 400)
  await assert.rejects(() => client.list(), (err: unknown) => err instanceof LlmWikiError && err.status === 502)
})

test("chatTurn searches, generates, then saves, and does not save when generate fails", async () => {
  const transport = script([
    { status: 200, body: { ok: true, memories: [{ ...memory("Answer in three bullets"), id: 8 }] } },
    { status: 200, body: { ok: true, projectId: "p", memories: [memory()], messages: [] } },
    { status: 200, body: { ok: true, projectId: "p", results: [{ id: 9, memory: "kept", event: "ADD" }] } },
    { status: 200, body: { ok: true, memories: [] } },
    { status: 200, body: { ok: true, projectId: "p", memories: [], messages: [] } },
  ])
  const client = new MemoryClient({ fetch: transport.fetchImpl })
  const turn = await chatTurn(client, "how should I cite?", ({ prompt }) => `answer:${prompt}`, { userId: "asha" })
  assert.match(turn.system, /fallible context/)
  assert.match(turn.system, /three bullets/, "a standing preference is recalled even when the question does not match it")
  assert.deepEqual(turn.memories.map((m) => m.id), [8, 7])
  assert.equal(turn.reply, "answer:how should I cite?")
  assert.equal(turn.events[0].id, 9)
  await assert.rejects(
    () => chatTurn(client, "again", () => { throw new Error("model down") }, { userId: "asha" }),
    /model down/,
  )
  assert.equal(transport.calls.length, 5)
})

test("tool text and evidence gathering", async () => {
  const transport = script([
    { status: 200, body: { ok: true, memories: [memory()], messages: [] } },
    { status: 200, body: { ok: true, projectId: "p", results: [{ id: 1, memory: "Gate code is 42", event: "ADD" }] } },
    { status: 200, body: { ok: true, results: [{ title: "Atlas", path: "raw/a.pdf", snippet: "quoted" }] } },
    { status: 200, body: { ok: true, results: [] } },
    { status: 200, body: { ok: true, entities: [], facts: [], note: "This project has no knowledge graph yet. Build it first." } },
  ])
  const client = new MemoryClient({ fetch: transport.fetchImpl })
  assert.match(await searchMemoryText(client, "cite", { user_id: "asha" }), /page citations/)
  assert.match(await saveMemoryText(client, "Gate code is 42", { userId: "asha" }), /ADD #1/)
  const evidence = await gatherEvidence(client, "nile")
  assert.match(evidence, /raw\/a\.pdf/)
  assert.match(evidence, /no knowledge graph/)
})

test("context returns one prompt block and its parts", async () => {
  const transport = script([
    {
      status: 200,
      body: {
        ok: true,
        projectId: "p",
        result: {
          context: "## Known facts\n- Acme renewed [acme.pdf]",
          facts: [{ statement: "Acme renewed", source: "acme.pdf", confidence: 0.9 }],
          memories: [memory()],
          messages: [],
          passages: [],
          tokens: 10,
          tookMs: 31,
        },
      },
    },
    { status: 200, body: { ok: true, linked: 2 } },
  ])
  const client = new MemoryClient({ projectId: "p", fetch: transport.fetchImpl })
  const found = await client.context("What about Acme?", { userId: "asha", maxTokens: 400, include: ["facts"], graph: false })
  assert.ok(transport.calls[0].url.endsWith("/projects/p/context"))
  assert.deepEqual(bodyOf(transport.calls[0]), { query: "What about Acme?", userId: "asha", maxTokens: 400, include: ["facts"], graph: false })
  assert.equal(found.facts[0].source, "acme.pdf")
  assert.equal(found.memories[0].id, 7)
  assert.equal(found.tookMs, 31)
  assert.equal(await client.linkMemories(), 2)
  await assert.rejects(client.context("  "))
})

test("Vercel AI middleware adds the context as a system message", async () => {
  const transport = script([
    { status: 200, body: { ok: true, result: { context: "- Asha prefers citations" } } },
    { status: 500, body: { ok: false, error: "down" } },
  ])
  const client = new MemoryClient({ fetch: transport.fetchImpl })
  const errors: unknown[] = []
  const middleware = memoryMiddleware({ client, userId: "asha", onError: (e) => errors.push(e) })
  const prompt = [{ role: "user", content: [{ type: "text", text: "How should I cite?" }] }]
  const params = await middleware.transformParams({ params: { prompt } })
  const messages = params.prompt as Array<{ role: string; content: unknown }>
  assert.equal(messages[0].role, "system")
  assert.match(String(messages[0].content), /Asha prefers citations/)
  assert.equal(bodyOf(transport.calls[0]).query, "How should I cite?")
  const unchanged = await middleware.transformParams({ params: { prompt } })
  assert.equal(unchanged.prompt, prompt, "a failed lookup leaves the call as it was")
  assert.equal(errors.length, 1)
})
