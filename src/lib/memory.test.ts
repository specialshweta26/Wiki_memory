import { describe, expect, it } from "vitest"
import { filterMemories, memoryDay } from "./memory"
import type { AgentMemory } from "@/lib/memory"

const memory = (id: number, content: string, extra: Partial<AgentMemory> = {}): AgentMemory => ({
  id,
  content,
  kind: "fact",
  origin: "agent_inferred",
  userId: "",
  agentId: "",
  runId: "",
  quote: "",
  sessionId: "",
  confidence: 0.6,
  createdAt: "2026-12-03T00:00:00Z",
  updatedAt: "2026-12-03T00:00:00Z",
  ...extra,
})

describe("memory view filters", () => {
  const all = [
    memory(1, "Caroline works at Globex", { entities: ["caroline", "globex"] }),
    memory(2, "Always cite page numbers", { kind: "preference", origin: "user_stated" }),
    memory(3, "Met Priya at the fair", { kind: "event", quote: "I met Priya Nair yesterday", entities: ["priya"] }),
  ]

  it("matches every word in content, names or the source quote", () => {
    expect(filterMemories(all, "caroline globex", "all", "all").map((m) => m.id)).toEqual([1])
    expect(filterMemories(all, "nair", "all", "all").map((m) => m.id)).toEqual([3])
    expect(filterMemories(all, "", "all", "all")).toHaveLength(3)
    expect(filterMemories(all, "nothing here", "all", "all")).toHaveLength(0)
  })

  it("filters by kind and by who said it", () => {
    expect(filterMemories(all, "", "preference", "all").map((m) => m.id)).toEqual([2])
    expect(filterMemories(all, "", "all", "user_stated").map((m) => m.id)).toEqual([2])
    expect(filterMemories(all, "", "all", "agent_inferred").map((m) => m.id)).toEqual([1, 3])
  })

  it("shows dates as days and tolerates bad input", () => {
    expect(memoryDay(undefined)).toBe("")
    expect(memoryDay("2023-05-07T00:00:00Z")).toMatch(/2023/)
    expect(memoryDay("not a date")).toBe("not a date".slice(0, 10))
  })
})
