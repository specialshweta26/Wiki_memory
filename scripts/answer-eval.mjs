#!/usr/bin/env node
// Ask the chat every question of a retrieval suite and record the answers.
//
//   node scripts/answer-eval.mjs evals/tutor-retrieval.json [--project ID] [--out answers.json]
//
// Uses the same suite file as scripts/retrieval-eval.mjs. Calls the app's
// chat API (LLM_WIKI_API_BASE_URL, default http://127.0.0.1:19828; token from
// LLM_WIKI_API_TOKEN). With a personal `lwk_` key it calls a hosted
// llm-wiki-server's agent routes. Prints, per question, whether the answer
// contains the case's `text` (a quick signal only: judge answers by hand or
// with a model before reporting them; see evals/README.md),
// and the median and slowest answer times.
import { readFileSync, writeFileSync } from "node:fs"

const args = process.argv.slice(2)
const file = args.find((a) => !a.startsWith("--"))
if (!file) {
  console.error("usage: node scripts/answer-eval.mjs <cases.json> [--project ID] [--out answers.json]")
  process.exit(2)
}
const flag = (name, fallback) => {
  const i = args.indexOf(`--${name}`)
  return i >= 0 ? args[i + 1] : fallback
}
const base = (process.env.LLM_WIKI_API_BASE_URL || "http://127.0.0.1:19828").replace(/\/+$/, "")
const token = process.env.LLM_WIKI_API_TOKEN?.trim()
const prefix = process.env.LLM_WIKI_API_PREFIX?.trim() || (token?.startsWith("lwk_") ? "/api/v1/agent" : "/api/v1")
const suite = JSON.parse(readFileSync(file, "utf8"))
const project = encodeURIComponent(flag("project", null) || suite.project || "current")
const out = flag("out", null)

const rows = []
for (const c of suite.cases) {
  const started = Date.now()
  let answer = ""
  try {
    const res = await fetch(`${base}${prefix}/projects/${project}/chat`, {
      method: "POST",
      headers: { "content-type": "application/json", ...(token ? { authorization: `Bearer ${token}` } : {}) },
      body: JSON.stringify({ message: c.q, persistSession: false, tools: { wiki: true, web: false, anytxt: false } }),
    })
    const body = await res.json().catch(() => ({}))
    answer = body.message?.content ?? `ERROR ${res.status} ${body.error ?? ""}`
  } catch (err) {
    answer = `ERROR ${err.message}`
  }
  const ms = Date.now() - started
  const contains = answer.toLowerCase().includes(String(c.text).toLowerCase())
  rows.push({ q: c.q, expected: c.text, answer, ms, contains })
  console.log(`${contains ? "✓" : "?"} ${String(ms).padStart(6)}ms  ${c.q}`)
}
const ms = rows.map((r) => r.ms).sort((a, b) => a - b)
console.log(`\ncontains expected text: ${rows.filter((r) => r.contains).length}/${rows.length}  median ${ms[Math.floor(ms.length / 2)]}ms  slowest ${ms[ms.length - 1]}ms`)
if (out) writeFileSync(out, JSON.stringify(rows, null, 2))
