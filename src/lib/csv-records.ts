import { invoke } from "@tauri-apps/api/core"

/** What importing a CSV as structured records did (src-tauri/src/commands/csv_records.rs). */
export interface CsvImport {
  table: string
  rows: number
  added: number
  updated: number
  unchanged: number
  deleted: number
  errors: number
  facts: number
  /** Project-relative row files written; their passages still need indexing. */
  written: string[]
  /** Set when the file was left to normal ingest (no source index, no header, too large). */
  skipped?: string
}

export function isCsvSource(path: string): boolean {
  return /\.csv$/i.test(path)
}

/**
 * A CSV source is a table: its rows become knowledge-graph entities with
 * their cells as facts (records mode, no LLM). Returns null when it should
 * be ingested as a document instead.
 */
export async function importCsvAsRecords(projectPath: string, sourcePath: string): Promise<CsvImport | null> {
  const result = await invoke<CsvImport>("records_import_csv", { projectPath, sourcePath })
  if (result.skipped) {
    console.log(`[csv-records] ingesting as a document: ${result.skipped}`)
    return null
  }
  return result
}

/** The CSV was deleted: remove the records imported from it. */
export async function removeCsvRecords(projectPath: string, sourcePath: string): Promise<void> {
  if (!isCsvSource(sourcePath)) return
  try {
    await invoke<number>("records_remove_csv", { projectPath, sourcePath })
  } catch (err) {
    console.warn(`[csv-records] remove failed for "${sourcePath}":`, err instanceof Error ? err.message : err)
  }
}

/** "12 rows → 48 facts (3 updated, 1 removed)" */
export function describeCsvImport(r: CsvImport): string {
  const changes = [r.added && `${r.added} new`, r.updated && `${r.updated} updated`, r.deleted && `${r.deleted} removed`, r.errors && `${r.errors} failed`].filter(Boolean)
  return `Table: ${r.rows} rows → ${r.facts} facts${changes.length ? ` (${changes.join(", ")})` : " (unchanged)"}`
}

/** Run `task` over `items`, at most `limit` at a time. */
export async function eachLimited<T>(items: T[], limit: number, task: (item: T, index: number) => Promise<void>): Promise<void> {
  let next = 0
  const workers = Array.from({ length: Math.min(limit, items.length) }, async () => {
    while (next < items.length) {
      const index = next++
      await task(items[index], index)
    }
  })
  await Promise.all(workers)
}
