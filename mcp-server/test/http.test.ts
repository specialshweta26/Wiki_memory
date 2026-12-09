import assert from "node:assert/strict"
import { spawn } from "node:child_process"
import { once } from "node:events"
import { createServer } from "node:http"
import { createInterface } from "node:readline"
import { test } from "node:test"
import { fileURLToPath } from "node:url"
import { Client } from "@modelcontextprotocol/sdk/client/index.js"
import { StreamableHTTPClientTransport } from "@modelcontextprotocol/sdk/client/streamableHttp.js"

test("HTTP MCP exposes tools and uses only the current request's personal key", { timeout: 10_000 }, async (t) => {
  const api = createServer((req, res) => {
    res.setHeader("Content-Type", "application/json")
    if (req.url === "/api/v1/health") {
      res.end(JSON.stringify({ ok: true }))
      return
    }
    assert.equal(req.url, "/api/v1/agent/projects")
    const authorization = req.headers.authorization
    assert(authorization === "Bearer lwk_demo_one" || authorization === "Bearer lwk_demo_two")
    const name = authorization === "Bearer lwk_demo_one" ? "Project One" : "Project Two"
    const project = { id: "id", name, path: "/project" }
    res.end(JSON.stringify({ projects: [project], currentProject: project }))
  })
  api.listen(0, "127.0.0.1")
  t.after(() => api.close())
  await once(api, "listening")
  const address = api.address()
  assert(address && typeof address !== "string")
  const proxySecret = "synthetic-internal-proxy-secret"
  const child = spawn(process.execPath, [fileURLToPath(new URL("../src/http.js", import.meta.url))], {
    stdio: ["ignore", "pipe", "inherit"],
    env: {
      LLM_WIKI_MCP_API_URL: `http://127.0.0.1:${address.port}`,
      LLM_WIKI_MCP_PROXY_SECRET: proxySecret,
    },
  })
  t.after(() => child.kill())
  const lines = createInterface({ input: child.stdout })
  const [port] = await once(lines, "line")
  lines.close()
  const url = new URL(`http://127.0.0.1:${port}/mcp`)
  assert.equal((await fetch(url, { headers: { authorization: "Bearer lwk_demo_one" } })).status, 403)

  async function projects(token: string) {
    const client = new Client({ name: "http-test", version: "1.0.0" })
    try {
      await client.connect(new StreamableHTTPClientTransport(url, { requestInit: {
        headers: { authorization: `Bearer ${token}`, "x-memoryx-mcp-proxy": proxySecret },
      } }))
      const { tools } = await client.listTools()
      assert(tools.some((tool) => tool.name === "llm_wiki_projects"))
      assert(!tools.some((tool) => tool.name === "llm_wiki_set_project"))
      const result = await client.callTool({ name: "llm_wiki_projects", arguments: {} })
      assert(!result.isError)
      return JSON.stringify(result.content)
    } finally {
      await client.close()
    }
  }

  const [one, two] = await Promise.all([projects("lwk_demo_one"), projects("lwk_demo_two")])
  assert.match(one, /Project One/)
  assert.match(two, /Project Two/)
})
