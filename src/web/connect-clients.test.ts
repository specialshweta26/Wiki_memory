import { describe, expect, it, vi } from "vitest"

vi.mock("@/web/shims/server", () => ({ serverJson: vi.fn() }))

import { CLIENTS, clientSetup } from "./connect-clients"

describe("connect a client", () => {
  const origin = "https://memoryx.example"

  it("points every client at this server's /mcp", () => {
    for (const c of CLIENTS.filter((c) => c.id !== "api")) {
      expect(clientSetup(c.id, origin).some((s) => s.code?.includes(`${origin}/mcp`))).toBe(true)
    }
  })

  it("fills a new capture key into the device setup, and never leaks a placeholder as a key", () => {
    const withKey = clientSetup("claude-code", origin, "lwk_abc")
    expect(withKey[1].code).toContain('"key": "lwk_abc"')
    expect(withKey[1].code).toContain(`${origin}/clients/memoryx-capture.py`)
    expect(clientSetup("claude-code", origin)[1].code).toContain("<create a capture key above>")
    const hook = JSON.parse(withKey[2].code ?? "{}")
    expect(hook.hooks.Stop[0].hooks[0]).toMatchObject({ type: "command", async: true })
    expect(hook.hooks.Stop[0].hooks[0].command).toContain("memoryx-capture.py\" claude-code")
  })

  it("gives Codex a notify line that passes the turn to the script", () => {
    const notify = clientSetup("codex", origin, "lwk_abc")[2].code ?? ""
    expect(notify.startsWith('notify = ["sh", "-c", ')).toBe(true)
    expect(notify).toContain('codex \\"$1\\"')
  })

  it("asks tools without hooks to call the capture tool", () => {
    for (const id of ["cursor", "chatgpt", "claude"] as const) {
      expect(clientSetup(id, origin).some((s) => s.code?.includes("llm_wiki_capture_turn"))).toBe(true)
    }
    expect(clientSetup("api", origin)[0].code).toContain(`${origin}/api/v1/agent/capture`)
  })
})
