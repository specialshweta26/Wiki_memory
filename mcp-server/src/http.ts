import { timingSafeEqual } from "node:crypto"
import { createServer } from "node:http"
import { StreamableHTTPServerTransport } from "@modelcontextprotocol/sdk/server/streamableHttp.js"
import { LlmWikiApiClient } from "./api-client.js"
import { createWikiMcpServer } from "./server.js"

const baseUrl = process.env.LLM_WIKI_MCP_API_URL
const proxySecret = Buffer.from(process.env.LLM_WIKI_MCP_PROXY_SECRET ?? "")
if (!baseUrl || proxySecret.length === 0) throw new Error("MCP requires its web server proxy")

const listener = createServer(async (request, response) => {
  const secret = Buffer.from(String(request.headers["x-memoryx-mcp-proxy"] ?? ""))
  if (secret.length !== proxySecret.length || !timingSafeEqual(secret, proxySecret)) {
    response.writeHead(403).end()
    return
  }
  if (request.url !== "/mcp") {
    response.writeHead(404).end()
    return
  }
  if (request.method !== "POST") {
    response.writeHead(405, { Allow: "POST" }).end()
    return
  }
  const token = request.headers.authorization?.match(/^Bearer (lwk_\S+)$/i)?.[1]
  if (!token) {
    response.writeHead(401).end()
    return
  }

  // The web server validates the key on each request. The tools use the same
  // key for their API calls, so permissions follow the current caller.
  const server = createWikiMcpServer(new LlmWikiApiClient({ baseUrl, token }), { projectPinning: false })
  const transport = new StreamableHTTPServerTransport({ enableJsonResponse: true })
  response.on("close", () => void server.close().catch(() => undefined))
  try {
    await server.connect(transport)
    await transport.handleRequest(request, response)
  } catch {
    if (!response.headersSent) response.writeHead(500)
    response.end()
  }
})

listener.listen(0, "127.0.0.1", () => {
  const address = listener.address()
  if (!address || typeof address === "string") throw new Error("MCP listener has no TCP port")
  // Startup handshake with the Rust parent. Other log output goes to stderr.
  process.stdout.write(String(address.port) + "\n")
})
