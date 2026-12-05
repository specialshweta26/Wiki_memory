import { describe, expect, it, vi } from "vitest"

const calls: { command: string; args: Record<string, unknown> }[] = []
let answers: Record<string, unknown>[] = []
vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(async (command: string, args: Record<string, unknown>) => {
    calls.push({ command, args })
    if (command === "connector_probe") return { id: "prb_1" }
    return answers.shift()
  }),
}))

import { SCHEDULES, runProbe } from "./connectors-section"

describe("connectors section", () => {
  it("offers manual and periodic schedules", () => {
    expect(SCHEDULES[0]).toBe(0)
    expect([...SCHEDULES]).toContain(1440)
  })

  it("asks the runner and waits for its answer", async () => {
    answers = [{ status: "pending" }, { status: "running" }, { status: "ok", result: { message: "Connected" } }]
    const answer = await runProbe("/p", { kind: "sql_database", action: "test", config: { engine: "postgres" }, secrets: { password: "x" } }, async () => {})
    expect(answer).toEqual({ status: "ok", result: { message: "Connected" } })
    expect(calls[0]).toEqual({ command: "connector_probe", args: { projectPath: "/p", probe: { kind: "sql_database", action: "test", config: { engine: "postgres" }, secrets: { password: "x" } } } })
    expect(calls.filter((c) => c.command === "connector_probe_result")).toHaveLength(3)
  })
})
