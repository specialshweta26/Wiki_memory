import { describe, expect, it, vi } from "vitest"

vi.mock("@/web/shims/server", () => ({ serverJson: vi.fn() }))

import { activityQuery, clearDescription, clearRequest, conversations, saveRequest, summary, syncTable, type ActivityItem } from "./agent-activity"

const item = (over: Partial<ActivityItem>): ActivityItem => ({
  id: 1, at: "2026-12-16 10:00:00+00", ownerId: "usr_owner", keyId: "key_1", keyKind: "service", projectId: "prj_1", action: "context",
  userId: "cus_1002", agentId: "support-agent", runId: "", sessionId: "", conversationId: "", query: "", status: 200, latencyMs: 12,
  eventId: "", memoryIds: [], detail: {}, ...over,
})

describe("agent activity", () => {
  it("builds the query from the filter, leaving empty fields out", () => {
    expect(activityQuery({ userId: "cus 1", agentId: "" }, 40, 50)).toBe("userId=cus+1&before=40&limit=50")
  })

  it("summarises what each call did", () => {
    expect(summary(item({ detail: { counts: { memories: 3, commitments: 1, messages: 2, facts: 0 }, tokens: 410 } }))).toBe(
      "served 1 open commitment(s), 3 memories, 2 messages, 0 facts · 410 tokens",
    )
    expect(summary(item({ action: "capture", detail: { messages: 2, assistant: true, extraction: "PENDING" } }))).toBe("2 message(s) incl. the agent's reply → extracting…")
    expect(summary(item({ action: "capture", detail: { messages: 2, written: [{ id: 5, text: "x" }] } }))).toBe("2 message(s) → 1 memory written")
    expect(summary(item({ action: "search", status: 403, detail: { error: "This API key lacks the 'memory:read' scope" } }))).toContain("lacks")
  })

  it("clears everything, one agent or one user, never with nothing named", () => {
    expect(clearRequest("all", "")).toEqual({ all: true })
    expect(clearRequest("agent", " support-agent ")).toEqual({ agentId: "support-agent" })
    expect(clearRequest("user", "cus_1001")).toEqual({ userId: "cus_1001" })
    expect(clearRequest("user", "  ")).toBeNull()
    expect(clearDescription("agent", "bot")).toContain("agent “bot”")
    expect(clearRequest("all", "", { people: true, activity: true })).toEqual({ all: true, people: true, activity: true })
    expect(clearRequest("user", "usr_1", { people: false, activity: true })).toEqual({ userId: "usr_1", activity: true })
    expect(clearDescription("all", "", { people: true, activity: true })).toBe(
      "all memory and conversation history in your organisation: every end user's and every person's, yours included, and the matching agent activity log",
    )
    expect(summary(item({ action: "clear", userId: "", agentId: "bot", detail: { deleted: 4 } }))).toBe("cleared agent bot: 4 memories deleted")
    expect(summary(item({ action: "clear", userId: "", agentId: "", detail: { deleted: 0 } }))).toBe("cleared all end users: 0 memories deleted")
  })

  it("saves a conversation as one source document per conversation id", () => {
    expect(syncTable("Claude Code!")).toBe("claude-code")
    expect(syncTable("")).toBe("agents")
    const conv = {
      id: "a991",
      userIds: [],
      agentIds: ["claude-code"],
      turns: [
        { role: "user", content: "hi", at: "2026-12-16 12:00:00 UTC", agentId: "claude-code" },
        { role: "assistant", content: "hello", at: "2026-12-16 12:01:00 UTC", agentId: "claude-code" },
      ],
      source: "messages" as const,
      markdown: "# Conversation a991",
    }
    const body = saveRequest(conv)
    expect(body.table).toBe("claude-code")
    expect(body.upserts[0]).toMatchObject({ id: "a991", title: "Conversation (claude-code) · 2026-12-16", content: "# Conversation a991", updatedAt: "2026-12-16 12:01:00 UTC" })
  })

  it("groups calls into conversations, by conversation id or else session id", () => {
    const list = conversations([
      item({ id: 3, conversationId: "c1" }),
      item({ id: 2, conversationId: "c1" }),
      item({ id: 1, sessionId: "s9" }),
      item({ id: 0 }),
    ])
    expect(list.map((c) => [c.key, c.id, c.calls])).toEqual([["conversationId", "c1", 2], ["sessionId", "s9", 1]])
  })
})
