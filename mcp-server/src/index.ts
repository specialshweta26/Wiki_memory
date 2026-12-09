#!/usr/bin/env node
import { StdioServerTransport } from "@modelcontextprotocol/sdk/server/stdio.js"
import { LlmWikiApiClient } from "./api-client.js"
import { createWikiMcpServer } from "./server.js"
import { VERSION } from "./version.js"

async function main(): Promise<void> {
  const server = createWikiMcpServer(new LlmWikiApiClient())
  await server.connect(new StdioServerTransport())
  console.error(`Agilitas-Mind MCP server v${VERSION} connected to ${process.env.LLM_WIKI_API_BASE_URL ?? "http://127.0.0.1:19828"}`)
}

main().catch((err) => {
  console.error("Failed to start Agilitas-Mind MCP server:", err)
  process.exit(1)
})
