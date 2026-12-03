import { describe, expect, it } from "vitest"
import { isRecordSource } from "./record-source"

describe("isRecordSource", () => {
  it("reads the frontmatter marker only", () => {
    expect(isRecordSource('---\ntitle: "Acme"\nsource_connector: crm\nsource_table: customers\nsource_mode: records\n---\n\n# Acme\n')).toBe(true)
    expect(isRecordSource('---\ntitle: "Notes"\nsource_connector: crm\n---\n\nsource_mode: records\n')).toBe(false)
    expect(isRecordSource("# Plain file\n\nsource_mode: records")).toBe(false)
  })
})
