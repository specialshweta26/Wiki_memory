/**
 * The Data view's graph model canvas: a business ontology drawn as nodes
 * (entities, each mapped to tables) and relationships (each backed by a
 * foreign key). Pure helpers: generating a model from the schema's keys,
 * and whether each element is mapped to data.
 */
import type { OntologyModel, SchemaTable } from "@/lib/data-diagrams"
import { tableKey } from "@/lib/data-model"

type Entity = OntologyModel["entities"][number]
type Relation = OntologyModel["relations"][number]

const TABLE_PREFIX = /^(dim|fact|fct|stg|raw|tbl|t|vw|v|ref|lkp|lookup|mst|master|src)_/i
const MAX_ATTRIBUTES = 40

/** "dim_sales_orders" → "Sales Order". */
export function entityNameFor(table: string): string {
  const last = table.split(".").pop() ?? table
  const words = last.replace(TABLE_PREFIX, "").split(/[_\s-]+|(?<=[a-z])(?=[A-Z])/).filter(Boolean)
  if (words.length === 0) return last
  const tail = words[words.length - 1]
  words[words.length - 1] = singular(tail)
  return words.map((w) => w.charAt(0).toUpperCase() + w.slice(1).toLowerCase()).join(" ")
}

function singular(word: string): string {
  const w = word.toLowerCase()
  if (w.endsWith("ies") && w.length > 4) return word.slice(0, -3) + "y"
  if (/(sses|xes|ches|shes)$/.test(w)) return word.slice(0, -2)
  if (w.endsWith("s") && !w.endsWith("ss") && !w.endsWith("us") && !w.endsWith("is") && w.length > 3) return word.slice(0, -1)
  return word
}

/** "customer_id" → "customer"; "billing_address_fk" → "billing_address". */
function stripKeySuffix(column: string): string {
  return column.replace(/(_id|_key|_fk|_code|_no|_num|id)$/i, "").replace(/_+$/, "") || column
}

function snake(text: string): string {
  return text.trim().toLowerCase().replace(/[^a-z0-9]+/g, "_").replace(/^_|_$/g, "")
}

/** The catalog table a foreign key points at (same connector; by full or last name). */
function findTarget(tables: SchemaTable[], from: SchemaTable, target: string): SchemaTable | undefined {
  const same = tables.filter((t) => t.connector === from.connector)
  const last = (name: string) => name.split(".").pop()?.toLowerCase() ?? name.toLowerCase()
  return same.find((t) => t.table === target) ?? same.find((t) => last(t.table) === last(target))
}

/** A join table: two or more foreign keys, and no columns of its own beyond keys and audit fields. */
export function isLinkTable(table: SchemaTable): boolean {
  const fks = table.info.foreignKeys ?? []
  if (fks.length < 2) return false
  const keyColumns = new Set(fks.flatMap((f) => f.columns))
  const pk = table.info.primaryKey ?? []
  const own = (table.info.columns ?? []).filter((c) => !keyColumns.has(c.name) && !pk.includes(c.name) && !/^(created|updated|modified|deleted|inserted|load|etl|audit)_?/i.test(c.name))
  return own.length === 0
}

/**
 * A model from the schema alone (no AI): each table becomes a node, each
 * foreign key a relationship from the table's node to the one it names,
 * and a pure join table a many-to-many relationship between its two ends.
 * Uses a table's business name when interpretation gave one.
 */
export function modelFromSchema(tables: SchemaTable[]): OntologyModel {
  const entities: Entity[] = []
  const nameOf = new Map<string, string>()
  const used = new Set<string>()
  const links = tables.filter(isLinkTable)
  for (const t of tables) {
    if (links.includes(t)) continue
    let name = (t.semantics?.businessName ?? "").trim() || entityNameFor(t.table)
    if (used.has(name.toLowerCase())) name = `${name} (${t.table})`
    used.add(name.toLowerCase())
    nameOf.set(tableKey(t), name)
    entities.push({
      name,
      description: t.semantics?.description ?? "",
      synonyms: [],
      parent: "",
      tables: [tableKey(t)],
      attributes: (t.info.columns ?? []).slice(0, MAX_ATTRIBUTES).map((c) => ({
        name: t.columns?.[c.name]?.businessName || c.name,
        description: t.columns?.[c.name]?.meaning ?? "",
        column: `${tableKey(t)}.${c.name}`,
      })),
    })
  }
  const relations: Relation[] = []
  const seen = new Set<string>()
  const push = (r: Relation) => {
    const k = `${r.from}|${r.name}|${r.to}`
    if (seen.has(k)) return
    seen.add(k)
    relations.push(r)
  }
  for (const t of tables) {
    const fks = t.info.foreignKeys ?? []
    if (links.includes(t)) {
      const ends = fks.map((f) => findTarget(tables, t, f.table)).map((x) => (x ? nameOf.get(tableKey(x)) : undefined))
      if (ends[0] && ends[1]) {
        push({ name: snake(entityNameFor(t.table)), from: ends[0], to: ends[1], cardinality: "many-to-many", description: "", via: `${tableKey(t)}.${fks[0].columns[0]}` })
      }
      continue
    }
    const from = nameOf.get(tableKey(t))
    for (const f of fks) {
      const target = findTarget(tables, t, f.table)
      const to = target ? nameOf.get(tableKey(target)) : undefined
      if (!from || !to || !f.columns[0]) continue
      const role = snake(stripKeySuffix(f.columns[0]))
      const name = role && role !== snake(to) ? role : `has_${snake(to)}`
      push({ name, from, to, cardinality: "many-to-one", description: "", via: `${tableKey(t)}.${f.columns[0]}` })
    }
  }
  return { entities, relations, metrics: [], rules: [], instructions: "" }
}

export type MappingState = "mapped" | "partial" | "unmapped"

/** A node is mapped when it has a scanned table; partial when it has no attribute from it. */
export function entityMapping(entity: Entity, tables: SchemaTable[]): MappingState {
  const known = new Set(tables.map(tableKey))
  const own = (entity.tables ?? []).filter((t) => known.has(t))
  if (own.length === 0) return "unmapped"
  return (entity.attributes ?? []).some((a) => a.column) ? "mapped" : "partial"
}

/**
 * A relationship is mapped when a foreign key backs it: `via` is a column of
 * a table mapped to one of its ends. Without one it is only a business
 * statement, and sync draws no edge for it.
 */
export function relationMapping(relation: Relation, model: OntologyModel, tables: SchemaTable[]): MappingState {
  const via = (relation.via ?? "").trim()
  if (!via) return "unmapped"
  const dot = via.lastIndexOf(".")
  const table = dot > 0 ? via.slice(0, dot) : ""
  const column = dot > 0 ? via.slice(dot + 1) : ""
  const scanned = tables.find((t) => tableKey(t) === table)
  if (!scanned || !(scanned.info.columns ?? []).some((c) => c.name === column)) return "unmapped"
  const ends = model.entities.filter((e) => e.name === relation.from || e.name === relation.to)
  if (ends.some((e) => (e.tables ?? []).includes(table))) return "mapped"
  // A join table between the two ends: its keys reach a table of each.
  const reached = new Set(
    (scanned.info.foreignKeys ?? []).map((f) => findTarget(tables, scanned, f.table)).filter((x): x is SchemaTable => Boolean(x)).map(tableKey),
  )
  const reaches = (name: string) => model.entities.some((e) => e.name === name && (e.tables ?? []).some((t) => reached.has(t)))
  return reaches(relation.from) && reaches(relation.to) ? "mapped" : "partial"
}

/** Foreign-key columns that could back a relationship between two entities. */
export function viaChoices(relation: Relation, model: OntologyModel, tables: SchemaTable[]): string[] {
  const owned = new Set(model.entities.filter((e) => e.name === relation.from || e.name === relation.to).flatMap((e) => e.tables ?? []))
  return tables
    .filter((t) => owned.has(tableKey(t)))
    .flatMap((t) => (t.info.foreignKeys ?? []).flatMap((f) => f.columns.map((c) => `${tableKey(t)}.${c}`)))
}

export interface Point {
  x: number
  y: number
}

/** Positions for nodes without one: on a circle around the centre, keeping the rest. */
export function layoutNodes(names: string[], previous: Record<string, Point>, width = 900, height = 560): Record<string, Point> {
  const out: Record<string, Point> = {}
  const missing = names.filter((n) => !previous[n])
  const r = Math.max(120, Math.min(width, height) / 2 - 70)
  names.forEach((n) => {
    if (previous[n]) out[n] = previous[n]
  })
  missing.forEach((n, i) => {
    const angle = (2 * Math.PI * i) / Math.max(1, missing.length) - Math.PI / 2
    out[n] = { x: Math.round(width / 2 + r * Math.cos(angle)), y: Math.round(height / 2 + r * Math.sin(angle)) }
  })
  return out
}

/** Connectors whose tables a model maps (to sync after approval). */
export function mappedConnectors(model: OntologyModel): string[] {
  return [...new Set(model.entities.flatMap((e) => e.tables ?? []).map((t) => t.split("/")[0]).filter(Boolean))]
}
