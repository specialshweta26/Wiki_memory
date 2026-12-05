/**
 * Connector forms built from the runner's catalog (plans/in-app-connectors.md).
 * Nothing here knows a particular kind: fields, options, conditions and
 * probes all come from the catalog entry the connector runner published.
 */

export type FieldType =
  | "text"
  | "secret"
  | "number"
  | "select"
  | "multiselect"
  | "toggle"
  | "folder"
  | "file"
  | "list"
  | "tables"
  | "records"
  | "json"
  | "textarea"

export interface FieldSpec {
  name: string
  label: string
  type: FieldType
  required?: boolean
  help?: string
  placeholder?: string
  default?: unknown
  options?: { value: string; label: string }[]
  showIf?: { field: string; values: string[] }
  advanced?: boolean
}

export type Mode = "documents" | "messages" | "records"

export interface KindSpec {
  id: string
  label: string
  description: string
  category: string
  defaultMode: Mode
  modes: Mode[]
  fields: FieldSpec[]
  probes: string[]
  docsUrl?: string
}

export interface ManagedRunner {
  state: "off" | "starting" | "running" | "restarting" | "unavailable"
  detail: string
  python?: string
  roots?: string
}

export interface Catalog {
  kinds: KindSpec[]
  online: boolean
  runners: { workerId: string; kinds: number; secondsAgo: number; info: Record<string, unknown> }[]
  managed: ManagedRunner | null
}

/** A table as the `discover` probe describes it. */
export interface DiscoveredTable {
  name: string
  columns: { name: string; type: string }[]
  primaryKey: string[]
  foreignKeys: { columns: string[]; table: string; refColumns: string[] }[]
  rows: number | null
  suggest?: { nameColumn?: string | null; valueColumns?: string[] }
}

export interface Discovery {
  message?: string
  tables?: DiscoveredTable[]
  /** Field names of an API's items. */
  fields?: string[]
  sample?: Record<string, unknown>[]
  suggest?: Record<string, unknown>
}

/** How rows of one table become records (records mode). */
export interface TableRecords {
  name_column?: string
  value_columns?: string[]
  entity_type?: string
}

export type Config = Record<string, unknown>

/** A field shows (and is required) only when its condition holds. */
export function fieldVisible(field: FieldSpec, config: Config): boolean {
  if (!field.showIf) return true
  const value = config[field.showIf.field]
  return field.showIf.values.includes(value === undefined || value === null ? "" : String(value))
}

/** A new connector's config: every field's default. */
export function initialConfig(kind: KindSpec): Config {
  const config: Config = {}
  for (const f of kind.fields) {
    if (f.type !== "secret" && f.default !== undefined && f.default !== null) config[f.name] = f.default
  }
  return config
}

function blank(value: unknown): boolean {
  if (value === undefined || value === null) return true
  if (typeof value === "string") return value.trim() === ""
  if (Array.isArray(value)) return value.length === 0
  if (typeof value === "object") return Object.keys(value as object).length === 0
  return false
}

/**
 * What is sent to the server: the visible fields' values (secrets apart),
 * or the first problem to show in the form.
 */
export function buildPayload(
  kind: KindSpec,
  config: Config,
  secrets: Record<string, string>,
  saved: string[] = [],
): { config: Config; secrets: Record<string, string> } | { error: string } {
  const out: Config = {}
  const typed: Record<string, string> = {}
  for (const f of kind.fields) {
    const visible = fieldVisible(f, config)
    if (f.type === "secret") {
      const value = (secrets[f.name] ?? "").trim()
      const env = typeof config[f.name] === "string" && String(config[f.name]).startsWith("env:")
      if (!visible) continue
      if (value) typed[f.name] = value
      else if (env) out[f.name] = config[f.name]
      else if (f.required && !saved.includes(f.name)) return { error: `${f.label} is required` }
      continue
    }
    if (!visible) continue
    let value = config[f.name]
    if (f.type === "number" && typeof value === "string") value = value.trim() === "" ? undefined : Number(value)
    if (f.type === "number" && typeof value === "number" && Number.isNaN(value)) return { error: `${f.label} must be a number` }
    if (f.type === "json" && typeof value === "string") {
      if (value.trim() === "") value = undefined
      else {
        try {
          value = JSON.parse(value)
        } catch (err) {
          return { error: `${f.label}: ${err instanceof Error ? err.message : String(err)}` }
        }
      }
    }
    if (f.type === "list" && typeof value === "string") value = splitList(value)
    if (f.required && blank(value)) return { error: `${f.label} is required` }
    if (!blank(value) || f.type === "toggle") {
      if (value !== undefined) out[f.name] = value
    }
  }
  // Values the form has no field for (older connectors' mapping) are kept.
  for (const [key, value] of Object.entries(config)) {
    if (!(key in out) && !kind.fields.some((f) => f.name === key)) out[key] = value
  }
  return { config: out, secrets: typed }
}

/** One item per line or comma. */
export function splitList(text: string): string[] {
  return text
    .split(/[\n,]/)
    .map((s) => s.trim())
    .filter(Boolean)
}

/** Fill empty fields from a probe's suggestions (never overwrite a choice). */
export function applySuggestions(kind: KindSpec, config: Config, discovery: Discovery): Config {
  const next = { ...config }
  for (const [key, value] of Object.entries(discovery.suggest ?? {})) {
    if (kind.fields.some((f) => f.name === key) && blank(next[key]) && !blank(value)) next[key] = value
  }
  const recordsField = kind.fields.find((f) => f.type === "records")
  if (recordsField && discovery.tables?.length) {
    const current = (next[recordsField.name] as Record<string, TableRecords> | undefined) ?? {}
    const records: Record<string, TableRecords> = { ...current }
    for (const t of discovery.tables) {
      if (records[t.name]) continue
      const spec: TableRecords = {}
      if (t.suggest?.nameColumn) spec.name_column = t.suggest.nameColumn
      if (t.suggest?.valueColumns?.length) spec.value_columns = t.suggest.valueColumns
      if (Object.keys(spec).length) records[t.name] = spec
    }
    next[recordsField.name] = records
  }
  return next
}

/** Records settings only for the tables that will sync. */
export function recordsForTables(records: Record<string, TableRecords> | undefined, tables: string[] | undefined, all: string[]): Record<string, TableRecords> {
  const wanted = new Set(tables && tables.length ? tables : all)
  return Object.fromEntries(Object.entries(records ?? {}).filter(([name]) => wanted.has(name)))
}

/** Kinds grouped by category, in catalog order. */
export function byCategory(kinds: KindSpec[]): [string, KindSpec[]][] {
  const groups = new Map<string, KindSpec[]>()
  for (const k of kinds) groups.set(k.category || "Other", [...(groups.get(k.category || "Other") ?? []), k])
  return [...groups.entries()]
}

/** A connector saved before kinds had forms, read into today's form. */
export function migrateLegacy(kindId: string, config: Config): Config {
  if (kindId === "sql_database" && typeof config.connection === "string" && config.engine === undefined) {
    // The connection stays an env reference; the URL field shows it.
    const { connection, ...rest } = config
    return { ...rest, engine: "url", url: connection }
  }
  if (kindId === "rest_api" && config.client && config.base_url === undefined) {
    const { mapping, ...raw } = config as Config & { mapping?: Config }
    return { raw_config: raw, ...(mapping ?? {}) }
  }
  return config
}
