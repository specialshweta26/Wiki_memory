#!/usr/bin/env node
import { Server } from "@modelcontextprotocol/sdk/server/index.js"
import { StdioServerTransport } from "@modelcontextprotocol/sdk/server/stdio.js"
import { CallToolRequestSchema, ListToolsRequestSchema } from "@modelcontextprotocol/sdk/types.js"

const base = (process.env.HUB_URL || "http://localhost:8787").replace(/\/$/, "")
const email = process.env.HUB_EMAIL || ""
const password = process.env.HUB_PASSWORD || ""
let token = ""

async function login() {
  const response = await fetch(`${base}/api/login`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ email, password }),
  })
  const body = await response.json()
  if (!response.ok) throw new Error(body.error || "Hub sign-in failed")
  token = body.token
  return body.user
}

async function hub(path, options = {}) {
  if (!token) await login()
  const response = await fetch(`${base}${path}`, {
    ...options,
    headers: { "content-type": "application/json", authorization: `Bearer ${token}`, ...(options.headers || {}) },
  })
  const body = await response.json()
  if (!response.ok) throw new Error(body.error || "Hub request failed")
  return body
}

const server = new Server(
  { name: "agilitas-knowledge-hub", version: "0.1.0" },
  { capabilities: { tools: {} } },
)

server.setRequestHandler(ListToolsRequestSchema, async () => ({
  tools: [
    {
      name: "agilitas_whoami",
      description: "Show the signed-in Agilitas Knowledge Hub user.",
      inputSchema: { type: "object", properties: {}, additionalProperties: false },
    },
    {
      name: "agilitas_ask",
      description: "Ask Agilitas organization memory and the signed-in user's personal memory. scope is both, org, or personal.",
      inputSchema: {
        type: "object",
        properties: {
          question: { type: "string" },
          scope: { type: "string", enum: ["both", "org", "personal"] },
        },
        required: ["question"],
        additionalProperties: false,
      },
    },
    {
      name: "agilitas_add_memory",
      description: "Save a memory. Members can write personal memory. Only an admin can write the organization feed.",
      inputSchema: {
        type: "object",
        properties: {
          title: { type: "string" },
          body: { type: "string" },
          scope: { type: "string", enum: ["personal", "org"] },
        },
        required: ["title", "body"],
        additionalProperties: false,
      },
    },
  ],
}))

server.setRequestHandler(CallToolRequestSchema, async (request) => {
  const args = request.params.arguments || {}
  try {
    if (request.params.name === "agilitas_whoami") {
      const body = await hub("/api/me")
      return { content: [{ type: "text", text: JSON.stringify(body.user) }] }
    }
    if (request.params.name === "agilitas_ask") {
      const body = await hub("/api/ask", {
        method: "POST",
        body: JSON.stringify({ question: args.question, scope: args.scope || "both" }),
      })
      return { content: [{ type: "text", text: body.answer }] }
    }
    if (request.params.name === "agilitas_add_memory") {
      const body = await hub("/api/memories", {
        method: "POST",
        body: JSON.stringify({ title: args.title, body: args.body, scope: args.scope || "personal" }),
      })
      return { content: [{ type: "text", text: `Saved ${body.memory.scope} memory: ${body.memory.title}` }] }
    }
    throw new Error(`Unknown tool ${request.params.name}`)
  } catch (error) {
    return { isError: true, content: [{ type: "text", text: error.message }] }
  }
})

const transport = new StdioServerTransport()
await server.connect(transport)
