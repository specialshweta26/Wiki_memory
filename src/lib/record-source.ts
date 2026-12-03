/**
 * Rows synced in records mode (dlt, `POST …/records/{connector}`) are
 * written as small Markdown files marked `source_mode: records`. Their graph
 * facts come from their columns on the server, so ingest only indexes their
 * passage: no wiki pages, no LLM.
 */
export function isRecordSource(text: string): boolean {
  const match = /^---\r?\n([\s\S]*?)\r?\n---/.exec(text)
  return Boolean(match && /^source_mode:\s*records\s*$/m.test(match[1]))
}
