/** Helpers for the Data view's ontology studio (mirrors the server's checks). */
import type { OntologyModel, SchemaTable } from "@/lib/data-diagrams"

export function emptyOntology(): OntologyModel {
  return { entities: [], relations: [], metrics: [], rules: [], instructions: "" }
}

export function tableKey(t: Pick<SchemaTable, "connector" | "table">): string {
  return `${t.connector}/${t.table}`
}

/** Foreign-key columns a relation can be backed by: "connector/table.column". */
export function fkChoices(tables: SchemaTable[]): string[] {
  return tables.flatMap((t) => (t.info.foreignKeys ?? []).flatMap((f) => f.columns.map((c) => `${tableKey(t)}.${c}`)))
}

const CARDINALITIES = ["one-to-one", "one-to-many", "many-to-one", "many-to-many"]

/** What blocks approval (src-tauri/src/server/data_intel.rs validate_ontology). */
export function ontologyProblems(model: OntologyModel): string[] {
  const problems: string[] = []
  const names = new Set<string>()
  for (const e of model.entities) {
    const n = e.name.trim()
    if (!n) problems.push("an entity has no name")
    else if (names.has(n.toLowerCase())) problems.push(`entity ${n} is defined twice`)
    else names.add(n.toLowerCase())
  }
  for (const e of model.entities) {
    const parent = (e.parent ?? "").trim()
    if (parent && !names.has(parent.toLowerCase())) problems.push(`${e.name}: parent ${parent} is not an entity`)
    if (parent && parent.toLowerCase() === e.name.trim().toLowerCase()) problems.push(`${e.name} cannot be its own parent`)
  }
  const owners = new Map<string, string>()
  for (const e of model.entities) {
    for (const t of e.tables ?? []) {
      const other = owners.get(t)
      if (other && other !== e.name) problems.push(`table ${t} is mapped to both ${other} and ${e.name}`)
      owners.set(t, e.name)
    }
  }
  for (const r of model.relations) {
    if (!r.name.trim()) problems.push(`a relation from ${r.from} to ${r.to} has no name`)
    for (const end of [r.from, r.to]) if (!names.has(end.trim().toLowerCase())) problems.push(`relation ${r.name}: ${end} is not an entity`)
    if (r.cardinality && !CARDINALITIES.includes(r.cardinality)) problems.push(`relation ${r.name}: cardinality must be one of ${CARDINALITIES.join(", ")}`)
  }
  const metrics = new Set<string>()
  for (const m of model.metrics) {
    const n = m.name.trim().toLowerCase()
    if (!n || metrics.has(n)) problems.push(`metric "${m.name}" is unnamed or defined twice`)
    metrics.add(n)
  }
  return problems
}

/** Rename entity `index`; relations and children that named it follow. */
export function renameEntity(model: OntologyModel, index: number, name: string): OntologyModel {
  const old = model.entities[index]?.name
  if (old === undefined) return model
  const follow = (value: string | undefined) => (old && value === old ? name : value)
  return {
    ...model,
    entities: model.entities.map((e, i) => (i === index ? { ...e, name } : { ...e, parent: follow(e.parent) })),
    relations: model.relations.map((r) => ({ ...r, from: follow(r.from) ?? "", to: follow(r.to) ?? "" })),
  }
}
