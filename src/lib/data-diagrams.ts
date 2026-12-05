/**
 * Mermaid diagrams for the Data view (plans/data-intelligence.md): the
 * schema as an ER diagram, the business ontology, lineage from source to
 * graph, and the slice of the schema a recommendation uses.
 */

export interface SchemaColumn {
  name: string
  type?: string
}

export interface SchemaTable {
  connector: string
  table: string
  info: {
    columns?: SchemaColumn[]
    primaryKey?: string[]
    foreignKeys?: { columns: string[]; table: string; refColumns?: string[]; inferred?: boolean }[]
    rows?: number | null
  }
  semantics?: { businessName?: string; role?: string; status?: string; concept?: string; description?: string; confidence?: number } | null
  columns?: Record<string, { businessName?: string; kind?: string; meaning?: string; status?: string; confidence?: number }>
}

export interface OntologyModel {
  entities: { name: string; description?: string; synonyms?: string[]; parent?: string; tables?: string[]; attributes?: { name: string; description?: string; column?: string }[] }[]
  relations: { name: string; from: string; to: string; cardinality?: string; description?: string; via?: string }[]
  metrics: { name: string; description?: string; formula?: string; columns?: string[] }[]
  rules: { name: string; description?: string }[]
  instructions?: string
}

export interface LineageData {
  sources: { id: string; connector: string; name: string; kind: string }[]
  tables: { table: string; connector: string; businessName?: string | null; rows?: number | null; syncedRows?: number | null; entity?: string | null; graphEntities?: Record<string, number> | null }[]
  tableLinks: { from: string; to: string; columns?: string[] }[]
  ontology?: OntologyModel | null
  ontologyVersion?: number | null
  kpis?: { name: string; tables?: string[] }[]
}

/** A Mermaid-safe identifier. */
export function nodeId(text: string): string {
  const id = text.replace(/[^A-Za-z0-9_]/g, "_").replace(/_+/g, "_")
  return /^[A-Za-z]/.test(id) ? id : `n_${id}`
}

/** Text safe inside a Mermaid label ("…"). */
export function label(text: string): string {
  return text.replace(/"/g, "'").replace(/[<>{}[\]|]/g, " ").replace(/\s+/g, " ").trim()
}

function erType(type?: string): string {
  const t = (type ?? "").toLowerCase()
  if (/int|serial|number|numeric|decimal|float|double|real|money/.test(t)) return "number"
  if (/date|time/.test(t)) return "date"
  if (/bool/.test(t)) return "bool"
  return "text"
}

function erName(table: SchemaTable): string {
  return nodeId(`${table.connector}_${table.table}`)
}

const MAX_COLUMNS = 14

/**
 * The schema as an ER diagram. `only` narrows it to some tables
 * ("connector/table"); foreign keys become relationships.
 */
export function schemaDiagram(tables: SchemaTable[], only?: string[]): string {
  const shown = only?.length ? tables.filter((t) => only.includes(`${t.connector}/${t.table}`)) : tables
  if (!shown.length) return ""
  const names = new Set(shown.map((t) => `${t.connector}/${t.table}`))
  const lines = ["erDiagram"]
  for (const t of shown) {
    const pk = new Set(t.info.primaryKey ?? [])
    const fk = new Set((t.info.foreignKeys ?? []).flatMap((f) => f.columns))
    const cols = (t.info.columns ?? []).slice(0, MAX_COLUMNS)
    lines.push(`  ${erName(t)}["${label(t.semantics?.businessName ? `${t.table} (${t.semantics.businessName})` : t.table)}"] {`)
    for (const c of cols) {
      const keys = [pk.has(c.name) ? "PK" : "", fk.has(c.name) ? "FK" : ""].filter(Boolean).join(",")
      const meaning = t.columns?.[c.name]?.businessName
      lines.push(`    ${erType(c.type)} ${nodeId(c.name)}${keys ? ` ${keys}` : ""}${meaning && meaning !== c.name ? ` "${label(meaning)}"` : ""}`)
    }
    if ((t.info.columns ?? []).length > MAX_COLUMNS) lines.push(`    text more_${(t.info.columns ?? []).length - MAX_COLUMNS}_columns`)
    lines.push("  }")
  }
  for (const t of shown) {
    for (const f of t.info.foreignKeys ?? []) {
      const target = `${t.connector}/${f.table}`
      if (!names.has(target)) continue
      const targetTable = shown.find((x) => `${x.connector}/${x.table}` === target)
      if (!targetTable) continue
      lines.push(`  ${erName(targetTable)} ||--o{ ${erName(t)} : "${label(f.columns.join(", "))}${f.inferred ? " (guessed)" : ""}"`)
    }
  }
  return lines.join("\n")
}

const CARDINALITY: Record<string, string> = {
  "one-to-one": "1 : 1",
  "one-to-many": "1 : n",
  "many-to-one": "n : 1",
  "many-to-many": "n : n",
}

/** The business ontology: entities, relations, hierarchy, metrics. */
export function ontologyDiagram(model: OntologyModel | null | undefined): string {
  if (!model || !model.entities.length) return ""
  const lines = ["flowchart LR"]
  for (const e of model.entities) {
    const tables = e.tables?.length ? `<br/><small>${label(e.tables.join(", "))}</small>` : ""
    lines.push(`  ${nodeId(`e_${e.name}`)}["<b>${label(e.name)}</b>${tables}"]`)
  }
  const known = new Set(model.entities.map((e) => e.name))
  for (const e of model.entities) {
    if (e.parent && known.has(e.parent)) lines.push(`  ${nodeId(`e_${e.name}`)} -. "is a" .-> ${nodeId(`e_${e.parent}`)}`)
  }
  for (const r of model.relations) {
    if (!known.has(r.from) || !known.has(r.to)) continue
    const card = r.cardinality ? ` (${CARDINALITY[r.cardinality] ?? r.cardinality})` : ""
    lines.push(`  ${nodeId(`e_${r.from}`)} -- "${label(r.name)}${card}" --> ${nodeId(`e_${r.to}`)}`)
  }
  for (const m of model.metrics) {
    const id = nodeId(`m_${m.name}`)
    lines.push(`  ${id}(["${label(m.name)}"])`)
    const used = new Set((m.columns ?? []).map((c) => c.split(".")[0]))
    for (const e of model.entities) {
      if ((e.tables ?? []).some((t) => used.has(t))) lines.push(`  ${nodeId(`e_${e.name}`)} -.-> ${id}`)
    }
  }
  lines.push("  classDef metric fill:#fef3c7,stroke:#d97706")
  if (model.metrics.length) lines.push(`  class ${model.metrics.map((m) => nodeId(`m_${m.name}`)).join(",")} metric`)
  return lines.join("\n")
}

/** Source → table → business entity → knowledge graph, and FK links. */
export function lineageDiagram(data: LineageData | null | undefined): string {
  if (!data || !data.tables.length) return ""
  const lines = ["flowchart LR"]
  const connectors = [...new Set(data.tables.map((t) => t.connector))]
  for (const c of connectors) {
    const source = data.sources.find((s) => s.connector === c)
    lines.push(`  subgraph ${nodeId(`src_${c}`)}["${label(source ? `${source.name} (${source.kind})` : c)}"]`)
    for (const t of data.tables.filter((x) => x.connector === c)) {
      const rows = t.rows !== null && t.rows !== undefined ? `<br/><small>${t.rows} rows</small>` : ""
      lines.push(`    ${nodeId(`t_${t.table}`)}["${label(t.table.split("/")[1] ?? t.table)}${t.businessName ? `<br/><i>${label(t.businessName)}</i>` : ""}${rows}"]`)
    }
    lines.push("  end")
  }
  const entities = [...new Set(data.tables.map((t) => t.entity).filter((e): e is string => Boolean(e)))]
  if (entities.length) {
    lines.push(`  subgraph ontology["Business ontology${data.ontologyVersion ? ` v${data.ontologyVersion}` : ""}"]`)
    for (const e of entities) lines.push(`    ${nodeId(`e_${e}`)}(["${label(e)}"])`)
    lines.push("  end")
  }
  const graphed = data.tables.filter((t) => t.graphEntities && Object.keys(t.graphEntities).length)
  if (graphed.length) {
    lines.push(`  kg[("Knowledge graph")]`)
  }
  for (const t of data.tables) {
    const tid = nodeId(`t_${t.table}`)
    if (t.entity) lines.push(`  ${tid} -- maps to --> ${nodeId(`e_${t.entity}`)}`)
    const count = Object.values(t.graphEntities ?? {}).reduce((a, b) => a + b, 0)
    if (count) lines.push(`  ${t.entity ? nodeId(`e_${t.entity}`) : tid} -- "${count} records" --> kg`)
  }
  for (const l of data.tableLinks) {
    if (data.tables.some((t) => t.table === l.to)) lines.push(`  ${nodeId(`t_${l.from}`)} -. "${label((l.columns ?? []).join(", "))}" .-> ${nodeId(`t_${l.to}`)}`)
  }
  for (const k of data.kpis ?? []) {
    const id = nodeId(`k_${k.name}`)
    const tables = (k.tables ?? []).filter((t) => data.tables.some((x) => x.table === t))
    if (!tables.length) continue
    lines.push(`  ${id}{{"${label(k.name)}"}}`)
    for (const t of tables) lines.push(`  ${nodeId(`t_${t}`)} --> ${id}`)
  }
  return lines.join("\n")
}

export interface Recommendation {
  summary?: string
  concepts: { name: string; why?: string; entity?: string }[]
  tables: { table: string; why?: string; priority?: string; columns?: string[]; businessName?: string | null; rows?: number | null }[]
  joins: { from: string; to: string }[]
  metrics: { name: string; formula?: string; why?: string }[]
  missing: { data: string; why?: string; suggestedSource?: string }[]
  investigations: { step: string; hypothesis?: string; uses?: string[] }[]
  dropped?: string[]
  note?: string
}

/** The question's concepts, the tables to use, their joins and the gaps. */
export function recommendationDiagram(question: string, rec: Recommendation): string {
  if (!rec.tables.length && !rec.missing.length) return ""
  const lines = ["flowchart LR", `  q(["${label(question.length > 60 ? `${question.slice(0, 57)}…` : question)}"])`]
  for (const t of rec.tables) {
    const id = nodeId(`t_${t.table}`)
    lines.push(`  ${id}["${label(t.table)}${t.businessName ? `<br/><i>${label(t.businessName)}</i>` : ""}"]`)
    lines.push(`  q --> ${id}`)
    lines.push(`  class ${id} ${t.priority === "high" ? "high" : t.priority === "low" ? "low" : "medium"}`)
  }
  for (const j of rec.joins) {
    const [a, b] = [j.from.split(".")[0], j.to.split(".")[0]]
    if (rec.tables.some((t) => t.table === a) && rec.tables.some((t) => t.table === b)) {
      lines.push(`  ${nodeId(`t_${a}`)} -. "${label(`${j.from.split(".")[1]} = ${j.to.split(".")[1]}`)}" .- ${nodeId(`t_${b}`)}`)
    }
  }
  rec.missing.forEach((m, i) => {
    lines.push(`  miss${i}["${label(m.data)}<br/><small>missing</small>"]`)
    lines.push(`  q -.-> miss${i}`)
    lines.push(`  class miss${i} missing`)
  })
  lines.push("  classDef high stroke:#059669,stroke-width:2px")
  lines.push("  classDef medium stroke:#64748b")
  lines.push("  classDef low stroke:#cbd5e1,color:#64748b")
  lines.push("  classDef missing stroke:#dc2626,stroke-dasharray:4 3,color:#991b1b")
  return lines.join("\n")
}
