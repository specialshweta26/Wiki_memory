import { createServer } from "node:http"
import { readFileSync, writeFileSync, mkdirSync, existsSync } from "node:fs"
import { randomBytes } from "node:crypto"
import { dirname, join } from "node:path"
import { fileURLToPath } from "node:url"
import {
  ORG_NAME,
  answerFromMemories,
  searchMemories,
  seedStore,
  verifyPassword,
} from "./memory.mjs"

const root = dirname(fileURLToPath(import.meta.url))
const dataDir = join(root, "data")
const storePath = join(dataDir, "store.json")
const page = readFileSync(join(root, "public", "index.html"), "utf8")
const port = Number(process.env.PORT || 8787)

mkdirSync(dataDir, { recursive: true })
const store = existsSync(storePath) ? JSON.parse(readFileSync(storePath, "utf8")) : seedStore()
const sessions = new Map()

function save() {
  writeFileSync(storePath, JSON.stringify(store, null, 2))
}

function publicUser(user) {
  return { id: user.id, name: user.name, email: user.email, role: user.role }
}

function userFromRequest(req) {
  const header = req.headers.authorization || ""
  const bearer = header.startsWith("Bearer ") ? header.slice(7) : ""
  const cookie = Object.fromEntries(
    (req.headers.cookie || "").split(";").map((part) => part.trim().split("=")).filter((pair) => pair[0]),
  )
  const token = bearer || cookie.hub_session
  const session = token ? sessions.get(token) : null
  if (!session) return null
  return store.users.find((user) => user.id === session.userId) || null
}

function send(res, status, body, extraHeaders = {}) {
  const payload = typeof body === "string" ? body : JSON.stringify(body)
  res.writeHead(status, {
    "content-type": typeof body === "string" ? "text/html; charset=utf-8" : "application/json",
    "cache-control": "no-store",
    ...extraHeaders,
  })
  res.end(payload)
}

function readJson(req) {
  return new Promise((resolve, reject) => {
    const chunks = []
    req.on("data", (chunk) => chunks.push(chunk))
    req.on("end", () => {
      if (chunks.length === 0) return resolve({})
      try {
        resolve(JSON.parse(Buffer.concat(chunks).toString("utf8")))
      } catch (error) {
        reject(error)
      }
    })
  })
}

function issueSession(user) {
  const token = randomBytes(24).toString("hex")
  sessions.set(token, { userId: user.id })
  return token
}

const server = createServer(async (req, res) => {
  const url = new URL(req.url || "/", `http://${req.headers.host}`)
  try {
    if (req.method === "GET" && url.pathname === "/") return send(res, 200, page)
    if (req.method === "GET" && url.pathname === "/api/health") {
      return send(res, 200, { ok: true, organization: ORG_NAME })
    }
    if (req.method === "POST" && url.pathname === "/api/login") {
      const body = await readJson(req)
      const user = store.users.find((item) => item.email === String(body.email || "").trim().toLowerCase())
      if (!user || !verifyPassword(String(body.password || ""), user.passwordHash)) {
        return send(res, 401, { error: "Email or password is wrong." })
      }
      const token = issueSession(user)
      return send(res, 200, { token, user: publicUser(user) }, {
        "set-cookie": `hub_session=${token}; HttpOnly; SameSite=Lax; Path=/`,
      })
    }
    const user = userFromRequest(req)
    if (req.method === "POST" && url.pathname === "/api/logout") {
      const cookie = (req.headers.cookie || "").split(";").map((part) => part.trim())
      const token = cookie.find((part) => part.startsWith("hub_session="))?.slice("hub_session=".length)
      if (token) sessions.delete(token)
      return send(res, 200, { ok: true }, { "set-cookie": "hub_session=; HttpOnly; Path=/; Max-Age=0" })
    }
    if (!user) return send(res, 401, { error: "Sign in required." })
    if (req.method === "GET" && url.pathname === "/api/me") return send(res, 200, { user: publicUser(user) })
    if (req.method === "GET" && url.pathname === "/api/memories") {
      const scope = url.searchParams.get("scope") || "all"
      const memories = store.memories.filter((item) => {
        if (item.scope === "org") return scope !== "personal"
        if (item.ownerId !== user.id) return false
        return scope !== "org"
      })
      return send(res, 200, { organization: ORG_NAME, memories })
    }
    if (req.method === "POST" && url.pathname === "/api/memories") {
      const body = await readJson(req)
      const scope = body.scope === "org" ? "org" : "personal"
      if (scope === "org" && user.role !== "admin") {
        return send(res, 403, { error: "Only an admin can write the organization feed." })
      }
      const title = String(body.title || "").trim()
      const text = String(body.body || "").trim()
      if (!title || !text) return send(res, 400, { error: "Title and body are required." })
      const item = {
        id: randomBytes(8).toString("hex"),
        scope,
        ownerId: scope === "personal" ? user.id : null,
        title,
        body: text,
        updatedAt: new Date().toISOString(),
      }
      store.memories.push(item)
      save()
      return send(res, 201, { memory: item })
    }
    if (req.method === "POST" && url.pathname === "/api/ask") {
      const body = await readJson(req)
      const question = String(body.question || "").trim()
      if (!question) return send(res, 400, { error: "Question is required." })
      const scope = body.scope === "org" || body.scope === "personal" ? body.scope : "both"
      const { results } = searchMemories(store.memories, user, question)
      const filtered = results.filter((item) => scope === "both" || item.scope === scope)
      return send(res, 200, {
        organization: ORG_NAME,
        question,
        scope,
        answer: answerFromMemories(user, filtered, question),
        results: filtered.map(({ id, scope: itemScope, title, score }) => ({ id, scope: itemScope, title, score })),
      })
    }
    send(res, 404, { error: "Not found." })
  } catch {
    send(res, 400, { error: "Could not read the request." })
  }
})

server.listen(port, "0.0.0.0", () => {
  console.log(`Agilitas Knowledge Hub at http://localhost:${port}`)
})
