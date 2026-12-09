import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import { createTempProject, readFileRaw, realFs, writeFileRaw } from "@/test-helpers/fs-temp"

vi.mock("@/commands/fs", () => realFs)
const invoke = vi.fn(async (..._args: unknown[]) => 0)
vi.mock("@tauri-apps/api/core", () => ({ invoke: (...args: unknown[]) => invoke(...args) }))

import { deleteSourceFolder } from "./source-lifecycle"
import { parseSources, writeSources } from "./sources-merge"

const exists = (p: string) => readFileRaw(p).then(() => true, () => false)

/** A page as models sometimes write it: Markdown line breaks after every line, fences included. */
const padded = (sources: string, title: string) =>
  ["---  ", "type: concept  ", `title: ${title}  `, `sources: ${sources}  `, "---  ", `# ${title}`].join("\n")

describe("deleting sources cleans up what was built from them", () => {
  let tmp: { path: string; cleanup: () => Promise<void> } | undefined

  beforeEach(async () => {
    invoke.mockClear()
    tmp = await createTempProject("source-delete-cleanup")
    await writeFileRaw(`${tmp.path}/raw/sources/batch/a.pdf`, "pdf a")
    await writeFileRaw(`${tmp.path}/raw/sources/batch/b.pdf`, "pdf b")
    await writeFileRaw(`${tmp.path}/raw/sources/keep.pdf`, "pdf keep")
    await writeFileRaw(`${tmp.path}/wiki/log.md`, "# Wiki Log\n")
    await writeFileRaw(`${tmp.path}/wiki/index.md`, "# Index\n")
    await writeFileRaw(`${tmp.path}/wiki/concepts/only-batch.md`, padded('["batch/a.pdf", "batch/b.pdf"]', "Only Batch"))
    await writeFileRaw(`${tmp.path}/wiki/concepts/mixed.md`, padded('["batch/a.pdf", "keep.pdf"]', "Mixed"))
    await writeFileRaw(`${tmp.path}/wiki/concepts/unrelated.md`, ["---", 'sources: ["keep.pdf"]', "---", "# Unrelated"].join("\n"))
  })

  afterEach(async () => {
    await tmp?.cleanup()
    tmp = undefined
  })

  it("reads sources behind padded fences, a byte-order mark or leading blank lines", () => {
    expect(parseSources(padded('["batch/a.pdf"]', "x"))).toEqual(["batch/a.pdf"])
    expect(parseSources('﻿\n---\r\nsources: ["a.pdf"]\r\n---\r\n# x')).toEqual(["a.pdf"])
    expect(parseSources("# no frontmatter\nsources: [\"a.pdf\"]")).toEqual([])
    const rewritten = writeSources(padded('["batch/a.pdf", "keep.pdf"]', "x"), ["keep.pdf"])
    expect(parseSources(rewritten)).toEqual(["keep.pdf"])
    expect(rewritten.startsWith("---  \n")).toBe(true)
  })

  it("lists a folder from disk when the tree node has no children loaded", async () => {
    if (!tmp) throw new Error("missing temp project")
    // The hosted Sources tree can hand over a folder node without children.
    const result = await deleteSourceFolder(tmp.path, { name: "batch", path: `${tmp.path}/raw/sources/batch`, is_dir: true })

    expect(await exists(`${tmp.path}/raw/sources/batch/a.pdf`)).toBe(false)
    expect(await exists(`${tmp.path}/wiki/concepts/only-batch.md`)).toBe(false)
    expect(result.deletedWikiPaths.some((p) => p.endsWith("only-batch.md"))).toBe(true)
    // A page that also cites a kept source stays, citing only that one.
    expect(parseSources(await readFileRaw(`${tmp.path}/wiki/concepts/mixed.md`))).toEqual(["keep.pdf"])
    expect(await exists(`${tmp.path}/wiki/concepts/unrelated.md`)).toBe(true)
    expect(await exists(`${tmp.path}/raw/sources/keep.pdf`)).toBe(true)
  })

  it("removes deleted pages from the search index too", async () => {
    if (!tmp) throw new Error("missing temp project")
    await deleteSourceFolder(tmp.path, { name: "batch", path: `${tmp.path}/raw/sources/batch`, is_dir: true })

    const removals = invoke.mock.calls.filter(([command]) => command === "source_index_remove_wiki_pages")
    const paths = removals.flatMap(([, args]) => (args as { paths: string[] }).paths)
    expect(paths).toContain("wiki/concepts/only-batch.md")
    expect(paths).not.toContain("wiki/concepts/mixed.md")
  })
})
