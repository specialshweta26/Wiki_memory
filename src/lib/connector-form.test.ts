import { describe, expect, it } from "vitest"
import { applySuggestions, buildPayload, byCategory, fieldVisible, initialConfig, migrateLegacy, recordsForTables, splitList, type KindSpec } from "./connector-form"

const sql: KindSpec = {
  id: "sql_database",
  label: "SQL database",
  description: "",
  category: "Databases",
  defaultMode: "records",
  modes: ["documents", "messages", "records"],
  probes: ["browse", "discover", "test"],
  fields: [
    { name: "engine", label: "Database", type: "select", required: true, default: "postgres", options: [{ value: "postgres", label: "PostgreSQL" }, { value: "url", label: "URL" }] },
    { name: "host", label: "Host", type: "text", required: true, showIf: { field: "engine", values: ["postgres"] } },
    { name: "port", label: "Port", type: "number", showIf: { field: "engine", values: ["postgres"] } },
    { name: "password", label: "Password", type: "secret", showIf: { field: "engine", values: ["postgres"] } },
    { name: "url", label: "Connection URL", type: "secret", required: true, showIf: { field: "engine", values: ["url"] } },
    { name: "ssl", label: "SSL", type: "toggle", advanced: true },
    { name: "tables", label: "Tables", type: "tables" },
    { name: "records", label: "Records", type: "records" },
  ],
}

describe("connector forms from the catalog", () => {
  it("starts from defaults and shows fields by condition", () => {
    const config = initialConfig(sql)
    expect(config).toEqual({ engine: "postgres" })
    expect(fieldVisible(sql.fields[1], config)).toBe(true)
    expect(fieldVisible(sql.fields[4], config)).toBe(false)
    expect(fieldVisible(sql.fields[1], { engine: "url" })).toBe(false)
  })

  it("sends visible values and typed secrets apart", () => {
    expect(buildPayload(sql, { engine: "postgres", host: " db ", port: "5433", url: "stale" }, { password: "pw", url: "ignored" })).toEqual({
      config: { engine: "postgres", host: " db ", port: 5433 },
      secrets: { password: "pw" },
    })
    expect(buildPayload(sql, { engine: "postgres" }, {})).toEqual({ error: "Host is required" })
    expect(buildPayload(sql, { engine: "postgres", host: "db", port: "x" }, {})).toEqual({ error: "Port must be a number" })
    expect(buildPayload(sql, { engine: "url" }, {})).toEqual({ error: "Connection URL is required" })
    expect(buildPayload(sql, { engine: "url" }, {}, ["url"])).toEqual({ config: { engine: "url" }, secrets: {} })
    expect(buildPayload(sql, { engine: "url", url: "env:SHOP_DB" }, {})).toEqual({ config: { engine: "url", url: "env:SHOP_DB" }, secrets: {} })
    expect(buildPayload(sql, { engine: "postgres", host: "db", ssl: false, mapping: { title_column: "t" } }, {})).toEqual({
      config: { engine: "postgres", host: "db", ssl: false, mapping: { title_column: "t" } },
      secrets: {},
    })
  })

  it("fills empty fields from what the runner discovered", () => {
    const discovered = {
      tables: [
        { name: "customers", columns: [], primaryKey: ["id"], foreignKeys: [], rows: 3, suggest: { nameColumn: "name", valueColumns: ["country"] } },
        { name: "orders", columns: [], primaryKey: ["id"], foreignKeys: [], rows: 3, suggest: { nameColumn: "title", valueColumns: [] } },
      ],
    }
    const config = applySuggestions(sql, { engine: "postgres", records: { orders: { name_column: "ref" } } }, discovered)
    expect(config.records).toEqual({ orders: { name_column: "ref" }, customers: { name_column: "name", value_columns: ["country"] } })
    expect(recordsForTables(config.records as never, ["customers"], ["customers", "orders"])).toEqual({ customers: { name_column: "name", value_columns: ["country"] } })
    const rest: KindSpec = { ...sql, fields: [{ name: "title_column", label: "Title", type: "text" }] }
    expect(applySuggestions(rest, {}, { suggest: { title_column: "title", other: "x" } })).toEqual({ title_column: "title" })
    expect(applySuggestions(rest, { title_column: "name" }, { suggest: { title_column: "title" } })).toEqual({ title_column: "name" })
  })

  it("reads connectors saved before kinds had forms", () => {
    expect(migrateLegacy("sql_database", { connection: "env:CRM_DB", tables: ["a"] })).toEqual({ engine: "url", url: "env:CRM_DB", tables: ["a"] })
    expect(migrateLegacy("rest_api", { client: { base_url: "x" }, resources: [], mapping: { title_column: "t" } })).toEqual({
      raw_config: { client: { base_url: "x" }, resources: [] },
      title_column: "t",
    })
    expect(migrateLegacy("folder", { path: "/x" })).toEqual({ path: "/x" })
  })

  it("groups kinds and splits lists", () => {
    expect(byCategory([sql, { ...sql, id: "f", category: "Files" }, { ...sql, id: "g" }]).map(([c, l]) => [c, l.length])).toEqual([["Databases", 2], ["Files", 1]])
    expect(splitList("issues\n users ,, pulls")).toEqual(["issues", "users", "pulls"])
  })
})
