#!/usr/bin/env node
// Score raw-source retrieval against a fixed question set.
//
//   node scripts/retrieval-eval.mjs evals/tutor-retrieval.json [--top 10] [--max-chars 24000] [--json out.json]
//
// Calls the running app's HTTP API (LLM_WIKI_API_BASE_URL, default
// http://127.0.0.1:19828; token from LLM_WIKI_API_TOKEN when required).
// With a personal `lwk_` key it calls a hosted llm-wiki-server's agent
// routes instead; --project <id or path> overrides the suite's project.
// A case passes at rank k when the k-th passage comes from the case's
// `source` (substring of path or title) and its text contains `text`.
// Reports recall@1/3/5/10 and mean reciprocal rank, and exits non-zero when
// recall@5 is below --min-recall5 (default 0).
import { readFileSync, writeFileSync } from "node:fs"

const args = process.argv.slice(2)
const file = args.find((a) => !a.startsWith("--"))
if (!file) {
  console.error("usage: node scripts/retrieval-eval.mjs <cases.json> [--project ID] [--top N] [--max-chars N] [--json out.json] [--min-recall5 0.8]")
  process.exit(2)
}
const flag = (name, fallback) => {
  const i = args.indexOf(`--${name}`)
  return i >= 0 ? args[i + 1] : fallback
}
const top = Number(flag("top", "10"))
const maxChars = Number(flag("max-chars", "24000"))
const minRecall5 = Number(flag("min-recall5", "0"))
const out = flag("json", null)
const base = (process.env.LLM_WIKI_API_BASE_URL || "http://127.0.0.1:19828").replace(/\/+$/, "")
const token = process.env.LLM_WIKI_API_TOKEN?.trim()
const prefix = process.env.LLM_WIKI_API_PREFIX?.trim() || (token?.startsWith("lwk_") ? "/api/v1/agent" : "/api/v1")

const suite = JSON.parse(readFileSync(file, "utf8"))
const project = encodeURIComponent(flag("project", null) || suite.project || "current")
const norm = (s) => String(s ?? "").toLowerCase().replace(/\s+/g, " ")

async function search(q) {
  const res = await fetch(`${base}${prefix}/projects/${project}/sources/search`, {
    method: "POST",
    headers: { "content-type": "application/json", ...(token ? { authorization: `Bearer ${token}` } : {}) },
    body: JSON.stringify({ query: q, topK: top, maxChars }),
  })
  const body = await res.json().catch(() => ({}))
  if (!res.ok || body.ok === false) throw new Error(body.error || `HTTP ${res.status}`)
  return (body.results ?? []).filter((r) => r.source !== "Graph" && !String(r.title ?? "").startsWith("Knowledge graph"))
}

const rows = []
for (const c of suite.cases) {
  const started = Date.now()
  let rank = null
  let error = null
  let first = ""
  try {
    const results = await search(c.q)
    first = results[0]?.title ?? ""
    const i = results.findIndex(
      (r) => norm(`${r.path} ${r.title}`).includes(norm(c.source)) && norm(r.snippet).includes(norm(c.text)),
    )
    rank = i >= 0 ? i + 1 : null
  } catch (e) {
    error = e.message
  }
  rows.push({ q: c.q, rank, ms: Date.now() - started, first, error })
  const mark = rank === 1 ? "✓" : rank ? `@${rank}` : "✗"
  console.log(`${mark.padEnd(4)} ${String(Date.now() - started).padStart(5)}ms  ${c.q}${error ? `  [${error}]` : rank === 1 ? "" : `\n            top: ${first}`}`)
}

const n = rows.length
const recall = (k) => rows.filter((r) => r.rank && r.rank <= k).length / n
const mrr = rows.reduce((sum, r) => sum + (r.rank ? 1 / r.rank : 0), 0) / n
const summary = {
  cases: n,
  recall1: recall(1),
  recall3: recall(3),
  recall5: recall(5),
  recall10: recall(10),
  mrr,
  medianMs: rows.map((r) => r.ms).sort((a, b) => a - b)[Math.floor(n / 2)],
}
console.log(
  `\nrecall@1 ${summary.recall1.toFixed(2)}  @3 ${summary.recall3.toFixed(2)}  @5 ${summary.recall5.toFixed(2)}  @10 ${summary.recall10.toFixed(2)}  MRR ${mrr.toFixed(3)}  median ${summary.medianMs}ms`,
)
if (out) writeFileSync(out, JSON.stringify({ summary, rows }, null, 2))
if (summary.recall5 < minRecall5) process.exit(1)
