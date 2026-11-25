import { describe, expect, it } from "vitest"
import JSZip from "jszip"
import {
  applyDocumentMetadata,
  extractHeaderFacts,
  extractOfficeCoreFacts,
  fileFacts,
  mergeFacts,
  parseOfficeCoreXml,
} from "./document-metadata"

const PRD_HEADER = `**AGILITAS SPORTS**

**Growth Intelligence Platform**

Enterprise Product Requirements Document

**Document classification:** Internal — Confidential

**Version:** 2.1

**Date:** 13 July 2026

**Owner:** Gouri — Chief Digital & Technology Officer

**Audience:** CEO, CMO, CFO, D2C leadership

# **1. Document Control & Purpose**

This document is the complete product requirements definition: it covers scope.
`

describe("document metadata", () => {
  it("extracts labelled header facts verbatim", () => {
    const facts = extractHeaderFacts(PRD_HEADER)
    const byKey = Object.fromEntries(facts.map((f) => [f.key, f.value]))
    expect(byKey.owner).toBe("Gouri — Chief Digital & Technology Officer")
    expect(byKey.version).toBe("2.1")
    expect(byKey.date).toBe("13 July 2026")
    expect(byKey.classification).toBe("Internal — Confidential")
    expect(byKey.audience).toBe("CEO, CMO, CFO, D2C leadership")
    // Prose containing a colon is not metadata.
    expect(facts.every((f) => f.origin === "document")).toBe(true)
    expect(byKey.scope).toBeUndefined()
  })

  it("reads two-column table metadata and keeps the first occurrence", () => {
    const facts = extractHeaderFacts("| Author | Priya Shah |\n| Status | Draft |\nAuthor: Someone Else\n| ID | Decision | Options | Owner |")
    const byKey = Object.fromEntries(facts.map((f) => [f.key, f.value]))
    expect(byKey.authors).toBe("Priya Shah")
    expect(byKey.status).toBe("Draft")
    expect(byKey.owner).toBeUndefined()
  })

  it("parses Office core properties", async () => {
    const xml = `<cp:coreProperties><dc:title>GIP PRD</dc:title><dc:creator>Gouri &amp; Team</dc:creator><dcterms:created xsi:type="dcterms:W3CDTF">2026-07-13T10:00:00Z</dcterms:created></cp:coreProperties>`
    const facts = parseOfficeCoreXml(xml)
    expect(facts).toContainEqual({ key: "authors", label: "Author", value: "Gouri & Team", origin: "file-properties" })
    expect(facts).toContainEqual({ key: "created", label: "Created", value: "2026-07-13", origin: "file-properties" })

    const zip = new JSZip()
    zip.file("docProps/core.xml", xml)
    const base64 = await zip.generateAsync({ type: "base64" })
    expect((await extractOfficeCoreFacts(base64)).map((f) => f.key)).toContain("title")
  })

  it("prefers document statements over file properties when merging", () => {
    const merged = mergeFacts(
      [{ key: "title", label: "Title", value: "Stated", origin: "document" }],
      [{ key: "title", label: "Title", value: "From props", origin: "file-properties" }],
      fileFacts("prd.docx", 2048, "2026-11-25"),
    )
    expect(merged.find((f) => f.key === "title")?.value).toBe("Stated")
    expect(merged.find((f) => f.key === "file_type")?.value).toBe("DOCX")
    expect(merged.find((f) => f.key === "file_size")?.value).toBe("2 KB")
  })

  it("writes frontmatter and a replaceable section into the summary page", () => {
    const page = `---\ntype: source\ntitle: "PRD"\nauthors: []\nsources: ["prd.docx"]\n---\n\n# PRD\n\nSummary text.\n`
    const facts = mergeFacts(
      extractHeaderFacts(PRD_HEADER),
      [{ key: "authors", label: "Author", value: "Template Maker", origin: "file-properties" }],
      fileFacts("prd.docx", null, "2026-11-25"),
    )
    const once = applyDocumentMetadata(page, facts)
    expect(once).toContain('owner: "Gouri — Chief Digital & Technology Officer"')
    expect(once).toContain('version: "2.1"')
    expect(once).toContain('document_date: "13 July 2026"')
    // File-property authors stay out of frontmatter.
    expect(once).toContain("authors: []")
    expect(once).toContain("| Owner | Gouri — Chief Digital & Technology Officer | Stated in document |")
    expect(once).toContain("| Author | Template Maker | File properties |")
    expect(once.indexOf("## Document metadata")).toBeGreaterThan(once.indexOf("# PRD"))
    expect(once.indexOf("## Document metadata")).toBeLessThan(once.indexOf("Summary text."))

    const twice = applyDocumentMetadata(once, facts)
    expect(twice).toBe(once)
    expect(twice.match(/## Document metadata/g)).toHaveLength(1)
  })

  it("leaves pages untouched when there are no facts", () => {
    expect(applyDocumentMetadata("# Page\n", [])).toBe("# Page\n")
  })
})
