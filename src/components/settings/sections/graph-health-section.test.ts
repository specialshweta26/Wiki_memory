import { describe, expect, it } from "vitest"
import { coverageTone } from "./graph-health-section"

describe("graph health", () => {
  it("colours source coverage", () => {
    expect(coverageTone(100)).toBe("good")
    expect(coverageTone(95)).toBe("good")
    expect(coverageTone(90)).toBe("warn")
    expect(coverageTone(40)).toBe("bad")
  })
})
