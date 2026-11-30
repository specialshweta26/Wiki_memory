import { createServer } from "node:http"
import { execFile } from "node:child_process"
import { promises as fs } from "node:fs"
import os from "node:os"
import path from "node:path"

const PORT = 8793
const HOME = path.resolve(os.homedir())

function send(res, status, body) {
  res.writeHead(status, {
    "content-type": "application/json",
    "access-control-allow-origin": "*",
    "access-control-allow-methods": "GET,POST,DELETE,OPTIONS",
    "access-control-allow-headers": "content-type",
  })
  res.end(JSON.stringify(body))
}

function insideHome(target) {
  const resolved = path.resolve(target)
  return resolved === HOME || resolved.startsWith(HOME + path.sep)
}

function requirePath(url) {
  const value = new URL(url, "http://127.0.0.1").searchParams.get("path") || ""
  if (!value || !path.isAbsolute(value) || !insideHome(value)) {
    throw new Error("Choose a folder inside your home directory")
  }
  return path.resolve(value)
}

async function readBody(req) {
  const chunks = []
  for await (const chunk of req) chunks.push(chunk)
  return JSON.parse(Buffer.concat(chunks).toString() || "{}")
}

function pickFolder() {
  return new Promise((resolve, reject) => {
    execFile(
      "osascript",
      ["-e", 'POSIX path of (choose folder with prompt "Choose the parent folder")'],
      { timeout: 120000 },
      (error, stdout) => {
        if (error) {
          if (/cancel/i.test(String(error.message))) resolve(null)
          else reject(error)
          return
        }
        resolve(stdout.trim().replace(/\/$/, ""))
      },
    )
  })
}

function pickFiles() {
  const script = [
    'set theFiles to choose file with prompt "Import source files" with multiple selections allowed',
    'set output to ""',
    "repeat with f in theFiles",
    "set output to output & POSIX path of f & linefeed",
    "end repeat",
    "return output",
  ].join("\n")
  return new Promise((resolve, reject) => {
    execFile("osascript", ["-e", script], { timeout: 120000 }, (error, stdout) => {
      if (error) {
        if (/cancel/i.test(String(error.message))) resolve([])
        else reject(error)
        return
      }
      resolve(stdout.split("\n").map((line) => line.trim()).filter(Boolean))
    })
  })
}

async function listDir(dir, includeHidden, depth) {
  let entries
  try {
    entries = await fs.readdir(dir, { withFileTypes: true })
  } catch (err) {
    if (err && err.code === "ENOENT") return []
    throw err
  }
  const nodes = []
  for (const entry of entries) {
    if (!includeHidden && entry.name.startsWith(".")) continue
    const child = path.join(dir, entry.name)
    if (entry.isDirectory()) {
      const children = depth > 1 ? await listDir(child, includeHidden, depth - 1) : []
      nodes.push({ name: entry.name, path: child, is_dir: true, children })
    } else {
      nodes.push({ name: entry.name, path: child, is_dir: false })
    }
  }
  nodes.sort((a, b) => Number(b.is_dir) - Number(a.is_dir) || a.name.localeCompare(b.name))
  return nodes
}

const server = createServer(async (req, res) => {
  try {
    if (req.method === "OPTIONS") return send(res, 204, {})
    const url = req.url || "/"
    if (url.startsWith("/pick-folder") && req.method === "POST") {
      const selected = await pickFolder()
      return send(res, 200, { path: selected })
    }
    if (url.startsWith("/pick-files") && req.method === "POST") {
      return send(res, 200, { paths: await pickFiles() })
    }
    if (url.startsWith("/stat")) {
      const info = await fs.stat(requirePath(url))
      return send(res, 200, { size: info.size, mtimeMs: info.mtimeMs })
    }
    if (url.startsWith("/copy") && req.method === "POST") {
      const body = await readBody(req)
      const from = path.resolve(body.from || "")
      const to = path.resolve(body.to || "")
      if (!insideHome(from) || !insideHome(to)) throw new Error("Choose a folder inside your home directory")
      await fs.mkdir(path.dirname(to), { recursive: true })
      await fs.copyFile(from, to)
      return send(res, 200, { ok: true })
    }
    if (url.startsWith("/base64")) {
      const target = requirePath(url)
      const bytes = await fs.readFile(target)
      const ext = path.extname(target).slice(1).toLowerCase()
      const mimeType = {
        png: "image/png",
        jpg: "image/jpeg",
        jpeg: "image/jpeg",
        gif: "image/gif",
        webp: "image/webp",
        bmp: "image/bmp",
        tif: "image/tiff",
        tiff: "image/tiff",
        svg: "image/svg+xml",
        pdf: "application/pdf",
      }[ext] || "application/octet-stream"
      return send(res, 200, { base64: bytes.toString("base64"), mimeType })
    }
    if (url.startsWith("/read")) {
      return send(res, 200, { content: await fs.readFile(requirePath(url), "utf8") })
    }
    if (url.startsWith("/exists")) {
      try {
        await fs.access(requirePath(url))
        return send(res, 200, { exists: true })
      } catch {
        return send(res, 200, { exists: false })
      }
    }
    if (url.startsWith("/list")) {
      const query = new URL(url, "http://127.0.0.1").searchParams
      const nodes = await listDir(requirePath(url), query.get("hidden") === "1", Number(query.get("depth") || 6))
      return send(res, 200, { nodes })
    }
    if (url.startsWith("/write") && req.method === "POST") {
      const body = await readBody(req)
      const target = path.resolve(body.path || "")
      if (!insideHome(target)) throw new Error("Choose a folder inside your home directory")
      await fs.mkdir(path.dirname(target), { recursive: true })
      await fs.writeFile(target, body.contents ?? "", "utf8")
      return send(res, 200, { ok: true })
    }
    if (url.startsWith("/mkdir") && req.method === "POST") {
      const body = await readBody(req)
      const target = path.resolve(body.path || "")
      if (!insideHome(target)) throw new Error("Choose a folder inside your home directory")
      await fs.mkdir(target, { recursive: true })
      return send(res, 200, { ok: true })
    }
    if (url.startsWith("/delete") && req.method === "DELETE") {
      await fs.rm(requirePath(url), { recursive: true, force: true })
      return send(res, 200, { ok: true })
    }
    return send(res, 404, { error: "Not found" })
  } catch (err) {
    return send(res, 400, { error: err instanceof Error ? err.message : String(err) })
  }
})

server.listen(PORT, "127.0.0.1", () => {
  console.log(`Local folder bridge at http://127.0.0.1:${PORT}`)
})
