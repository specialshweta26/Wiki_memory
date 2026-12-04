import { describe, expect, it } from "vitest"
import { folderParts } from "./upload-folder"
import { shouldProxy } from "./shims/http"

describe("folder upload", () => {
  it("keeps subfolders and skips hidden or unsafe paths", () => {
    expect(folderParts("notes/hr/leave.md")).toEqual({ dirs: ["notes", "hr"], name: "leave.md" })
    expect(folderParts("notes/readme.txt")).toEqual({ dirs: ["notes"], name: "readme.txt" })
    expect(folderParts("notes/.DS_Store")).toBeNull()
    expect(folderParts("notes/.git/config")).toBeNull()
    expect(folderParts("notes/../escape.md")).toBeNull()
  })
})

describe("web fetch routing", () => {
  const origin = "http://127.0.0.1:8080"
  it("sends only cross-origin GETs through the server", () => {
    expect(shouldProxy("https://example.com/page", "GET", origin)).toBe(true)
    expect(shouldProxy("https://example.com/page", "get", origin)).toBe(true)
    expect(shouldProxy("/api/v1/auth/me", "GET", origin)).toBe(false)
    expect(shouldProxy("http://127.0.0.1:8080/api/v1/llm/chat/completions", "GET", origin)).toBe(false)
    expect(shouldProxy("https://api.openai.com/v1/chat/completions", "POST", origin)).toBe(false)
    expect(shouldProxy("data:text/plain,hi", "GET", origin)).toBe(false)
  })
})

describe("importing an uploaded folder", () => {
  it("allows staged uploads inside the Personal project, nothing else inside it", async () => {
    const { isProjectScopedImport } = await import("@/lib/source-lifecycle")
    const pp = "/data/users/u1/Personal"
    expect(isProjectScopedImport(pp, `${pp}/.uploads/1733/handbook`)).toBe(false)
    expect(isProjectScopedImport(pp, `${pp}/.uploads`)).toBe(true)
    expect(isProjectScopedImport(pp, `${pp}/raw/sources`)).toBe(true)
    expect(isProjectScopedImport(pp, pp)).toBe(true)
    expect(isProjectScopedImport(pp, "/data/users/u1")).toBe(true)
    expect(isProjectScopedImport(pp, "/elsewhere/handbook")).toBe(false)
  })
})
