import { describe, expect, it } from "vitest"
import { REST_EXAMPLE, SCHEDULES, draftConfig } from "./connectors-section"

describe("connector form", () => {
  const base = { name: "Handbook", mode: "documents" as const, scheduleMinutes: 0, enabled: true, path: "", restConfig: REST_EXAMPLE, sqlEnv: "", sqlTables: "", sqlSchema: "" }

  it("builds a folder config from the path", () => {
    expect(draftConfig({ ...base, kind: "folder", path: "  /srv/handbook  " })).toEqual({ config: { path: "/srv/handbook" } })
  })

  it("parses REST configs and reports bad JSON", () => {
    const parsed = draftConfig({ ...base, kind: "rest_api" })
    expect("config" in parsed && (parsed.config.client as { auth: { token: string } }).auth.token).toBe("env:GITHUB_TOKEN")
    expect("error" in draftConfig({ ...base, kind: "rest_api", restConfig: "{ nope" })).toBe(true)
    expect(draftConfig({ ...base, kind: "rest_api", restConfig: "[1]" })).toEqual({ error: "config must be a JSON object" })
  })

  it("keeps SQL connection strings in the worker's environment", () => {
    expect(draftConfig({ ...base, kind: "sql_database", sqlEnv: " env:CRM_DB_URL ", sqlTables: "customers, orders,", sqlSchema: "public" })).toEqual({
      config: { connection: "env:CRM_DB_URL", tables: ["customers", "orders"], schema: "public" },
    })
    expect(draftConfig({ ...base, kind: "sql_database", sqlEnv: "CRM_DB_URL" })).toEqual({ config: { connection: "env:CRM_DB_URL" } })
    expect("error" in draftConfig({ ...base, kind: "sql_database", sqlEnv: "postgresql://u:p@h/db" })).toBe(true)
  })

  it("offers manual and periodic schedules", () => {
    expect(SCHEDULES[0]).toBe(0)
    expect([...SCHEDULES]).toContain(1440)
  })
})
