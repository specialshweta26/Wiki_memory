import { describe, expect, it } from "vitest"
import { describeCsvImport, eachLimited, isCsvSource } from "./csv-records"

describe("csv records", () => {
  it("recognises CSV sources", () => {
    expect(isCsvSource("raw/sources/Customers.CSV")).toBe(true)
    expect(isCsvSource("raw/sources/notes.md")).toBe(false)
  })

  it("describes an import", () => {
    const base = { table: "t", rows: 12, facts: 48, added: 0, updated: 0, unchanged: 12, deleted: 0, errors: 0, written: [] }
    expect(describeCsvImport(base)).toBe("Table: 12 rows → 48 facts (unchanged)")
    expect(describeCsvImport({ ...base, updated: 3, deleted: 1 })).toBe("Table: 12 rows → 48 facts (3 updated, 1 removed)")
  })

  it("runs tasks with a limit", async () => {
    let running = 0
    let peak = 0
    const seen: number[] = []
    await eachLimited([1, 2, 3, 4, 5], 2, async (n) => {
      running++
      peak = Math.max(peak, running)
      await new Promise((r) => setTimeout(r, 5))
      seen.push(n)
      running--
    })
    expect(seen.sort()).toEqual([1, 2, 3, 4, 5])
    expect(peak).toBe(2)
  })
})
