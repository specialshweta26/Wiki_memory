/**
 * Load SOP Markdown files into the organisation brain, over the REST API.
 *
 *   MEMORYX_FEEDER_KEY=lwk_... SOP_PROJECT_ID=ws_... npx tsx feed-sops.ts [folder]
 *
 * Safe to re-run: unchanged SOPs are skipped, edited ones re-ingested, and SOPs
 * no longer in the folder removed. The default folder is the demo SOPs shared
 * with the Python example.
 */
import { randomUUID } from "node:crypto"
import { readdir, readFile, stat } from "node:fs/promises"
import { join, resolve } from "node:path"
import { fileURLToPath } from "node:url"
import { Memoryx } from "./memoryx.js"

const here = fileURLToPath(new URL(".", import.meta.url))
const folder = resolve(process.argv[2] ?? join(here, "../../../python/examples/support_bot/sops"))
const api = new Memoryx(process.env.MEMORYX_FEEDER_KEY) // needs knowledge:write on the SOP project

const docs = []
for (const name of (await readdir(folder)).filter((f) => f.endsWith(".md")).sort()) {
  const path = join(folder, name)
  const content = await readFile(path, "utf8")
  const title = content.split("\n").find((line) => line.startsWith("# "))?.slice(2).trim() ?? name
  docs.push({ id: name.replace(/\.md$/, ""), title, content, updatedAt: (await stat(path)).mtime.toISOString(), metadata: { kind: "sop" } })
}
if (docs.length === 0) throw new Error(`No .md files in ${folder}`)

const runId = randomUUID()
const sent = await api.syncDocuments("sops", "support", docs, runId)
const removed = await api.syncFinish("sops", "support", runId)
console.log(`Sent ${docs.length} SOPs: ${JSON.stringify(sent.summary)}; removed: ${JSON.stringify(removed.summary ?? removed)}`)
console.log("The ingest worker indexes them in a few minutes.")
