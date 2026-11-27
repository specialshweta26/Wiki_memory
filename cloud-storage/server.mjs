import { spawn } from "node:child_process"

const bucket = process.env.GCS_BUCKET || "llm-wiki-linen-airway-452407-d5"
const port = Number(process.env.PORT || 8792)
let token = ""
let tokenAt = 0

function gcloudToken() {
  return new Promise((resolve, reject) => {
    const child = spawn("gcloud", ["auth", "print-access-token"], { stdio: ["ignore", "pipe", "pipe"] })
    let out = ""
    let err = ""
    child.stdout.on("data", (chunk) => { out += chunk })
    child.stderr.on("data", (chunk) => { err += chunk })
    child.on("close", (code) => {
      if (code !== 0) reject(new Error(err.trim() || "gcloud auth print-access-token failed"))
      else resolve(out.trim())
    })
  })
}

async function accessToken() {
  if (token && Date.now() - tokenAt < 45 * 60 * 1000) return token
  token = await gcloudToken()
  tokenAt = Date.now()
  return token
}

function objectName(filePath) {
  const normalized = String(filePath || "").replace(/^gs:\/\/[^/]+\//, "").replace(/^\/+/, "")
  if (!normalized || normalized.includes("..")) throw new Error("Invalid cloud path")
  return normalized
}

async function gcs(method, name, body) {
  const auth = await accessToken()
  const url = `https://storage.googleapis.com/storage/v1/b/${bucket}/o${name ? `/${encodeURIComponent(name)}` : ""}`
  const response = await fetch(body === undefined ? url : `https://storage.googleapis.com/upload/storage/v1/b/${bucket}/o?uploadType=media&name=${encodeURIComponent(name)}`, {
    method,
    headers: {
      authorization: `Bearer ${auth}`,
      ...(body !== undefined ? { "content-type": "text/plain; charset=utf-8" } : {}),
    },
    body,
  })
  const text = await response.text()
  if (!response.ok) throw new Error(text || `GCS ${response.status}`)
  return text ? JSON.parse(text) : {}
}

async function listPrefix(prefix) {
  const auth = await accessToken()
  const url = `https://storage.googleapis.com/storage/v1/b/${bucket}/o?prefix=${encodeURIComponent(prefix)}`
  const response = await fetch(url, { headers: { authorization: `Bearer ${auth}` } })
  const body = await response.json()
  if (!response.ok) throw new Error(JSON.stringify(body))
  return body.items || []
}

function tree(prefix, items) {
  const root = []
  const dirs = new Map()
  const ensureDir = (parent, name, full) => {
    const key = full
    if (dirs.has(key)) return dirs.get(key)
    const node = { name, path: `gs://${bucket}/${full}`.replace(/\/$/, ""), is_dir: true, children: [] }
    dirs.set(key, node)
    parent.push(node)
    return node
  }
  for (const item of items) {
    const rel = item.name.slice(prefix.length).replace(/^\/+/, "")
    if (!rel || rel.endsWith("/.keep")) continue
    const parts = rel.split("/")
    let parent = root
    let acc = prefix.replace(/\/$/, "")
    for (let i = 0; i < parts.length; i++) {
      acc = `${acc}/${parts[i]}`.replace(/^\//, "")
      const isFile = i === parts.length - 1
      if (isFile) {
        parent.push({ name: parts[i], path: `gs://${bucket}/${item.name}`, is_dir: false })
      } else {
        const dir = ensureDir(parent, parts[i], acc)
        parent = dir.children
      }
    }
  }
  return root
}

import { createServer } from "node:http"

function send(res, status, body) {
  res.writeHead(status, { "content-type": "application/json", "access-control-allow-origin": "*" })
  res.end(JSON.stringify(body))
}

function readJson(req) {
  return new Promise((resolve, reject) => {
    const chunks = []
    req.on("data", (chunk) => chunks.push(chunk))
    req.on("end", () => {
      try { resolve(chunks.length ? JSON.parse(Buffer.concat(chunks).toString("utf8")) : {}) }
      catch (error) { reject(error) }
    })
  })
}

const server = createServer(async (req, res) => {
  if (req.method === "OPTIONS") {
    res.writeHead(204, { "access-control-allow-origin": "*", "access-control-allow-headers": "content-type", "access-control-allow-methods": "GET,POST,DELETE,OPTIONS" })
    res.end()
    return
  }
  try {
    const url = new URL(req.url || "/", "http://localhost")
    if (req.method === "GET" && url.pathname === "/health") return send(res, 200, { ok: true, bucket })
    if (req.method === "GET" && url.pathname === "/object") {
      const name = objectName(url.searchParams.get("path"))
      const auth = await accessToken()
      const response = await fetch(`https://storage.googleapis.com/storage/v1/b/${bucket}/o/${encodeURIComponent(name)}?alt=media`, {
        headers: { authorization: `Bearer ${auth}` },
      })
      if (response.status === 404) return send(res, 404, { error: "Not found" })
      if (!response.ok) return send(res, response.status, { error: await response.text() })
      return send(res, 200, { content: await response.text() })
    }
    if (req.method === "GET" && url.pathname === "/list") {
      const name = objectName(url.searchParams.get("path") || "")
      const prefix = name.endsWith("/") ? name : `${name}/`
      return send(res, 200, { nodes: tree(prefix, await listPrefix(prefix)) })
    }
    if (req.method === "GET" && url.pathname === "/exists") {
      const name = objectName(url.searchParams.get("path"))
      const items = await listPrefix(name)
      return send(res, 200, { exists: items.length > 0 })
    }
    if (req.method === "POST" && url.pathname === "/object") {
      const body = await readJson(req)
      const name = objectName(body.path)
      await gcs("POST", name, String(body.contents ?? ""))
      return send(res, 200, { ok: true })
    }
    if (req.method === "DELETE" && url.pathname === "/object") {
      const name = objectName(url.searchParams.get("path"))
      const auth = await accessToken()
      const response = await fetch(`https://storage.googleapis.com/storage/v1/b/${bucket}/o/${encodeURIComponent(name)}`, {
        method: "DELETE",
        headers: { authorization: `Bearer ${auth}` },
      })
      if (!response.ok && response.status !== 404) return send(res, response.status, { error: await response.text() })
      return send(res, 200, { ok: true })
    }
    send(res, 404, { error: "Not found" })
  } catch (error) {
    send(res, 500, { error: error.message })
  }
})

server.listen(port, "127.0.0.1", () => {
  console.log(`GCS bridge for gs://${bucket} at http://127.0.0.1:${port}`)
})
