import { describe, expect, it, vi } from "vitest"

vi.mock("@/web/shims/server", () => ({ serverJson: vi.fn() }))

import { proposer } from "./org-proposals"

const people = [{ id: "usr_owner", email: "owner@example.com", name: "Ops Owner" }, { id: "usr_ravi", email: "ravi@example.com", name: "" }]

describe("who proposed an organisation memory", () => {
  it("names people, falling back to their email", () => {
    expect(proposer("usr_owner", people)).toBe("Ops Owner")
    expect(proposer("usr_ravi", people)).toBe("ravi@example.com")
  })

  it("names an end user of a service key, and whose key it was", () => {
    expect(proposer("eu:usr_owner:cus_1001", people)).toBe("cus_1001 (an end user, via Ops Owner's service key)")
    expect(proposer("eu:usr_gone:cus:with:colons", people)).toBe("cus:with:colons (an end user, via usr_gone's service key)")
  })

  it("copes with unknown or missing ids", () => {
    expect(proposer("usr_unknown", people)).toBe("usr_unknown")
    expect(proposer(undefined, people)).toBe("unknown")
  })
})
