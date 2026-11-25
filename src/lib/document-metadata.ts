import JSZip from "jszip"

/**
 * Deterministic document metadata for ingested sources.
 *
 * LLM-written source summaries are lossy for exactly the facts people ask
 * about most directly ("who owns this?", "what version?", "when was it
 * written?"). This module extracts them without an LLM, from three places:
 *
 *  1. Labelled header fields stated in the document itself
 *     (`**Owner:** …`, `Version: 2.1`, `| Author | … |`), scanned from the
 *     opening section of the extracted text.
 *  2. Office core properties (`docProps/core.xml`) for DOCX/XLSX/PPTX.
 *  3. File facts (name, type, size, import date).
 *
 * The result is written into the source summary page's frontmatter and a
 * marker-delimited "Document metadata" section, so wiki search, chat, the
 * API and MCP clients can all retrieve it verbatim.
 */

export type MetadataOrigin = "document" | "file-properties" | "file"

export interface DocumentFact {
  key: string
  label: string
  value: string
  origin: MetadataOrigin
}

const METADATA_MARKER = "<!-- llm-wiki:document-metadata -->"
const HEADER_SCAN_CHARS = 8_000
const HEADER_SCAN_LINES = 120
const MAX_VALUE_CHARS = 240

/** Header labels (lowercase) mapped to a canonical key and display label. */
const LABELS: Record<string, { key: string; label: string }> = {}
function label(key: string, display: string, aliases: string[]) {
  for (const alias of aliases) LABELS[alias] = { key, label: display }
}
label("title", "Title", ["title", "document title"])
label("owner", "Owner", ["owner", "document owner", "product owner", "business owner", "owned by"])
label("authors", "Author", ["author", "authors", "written by", "prepared by", "created by", "drafted by"])
label("reviewed_by", "Reviewed by", ["reviewed by", "reviewer", "reviewers"])
label("approved_by", "Approved by", ["approved by", "approver", "sign-off", "signed off by"])
label("organization", "Organization", ["organization", "organisation", "company", "client", "issued by", "publisher"])
label("department", "Department", ["department", "team", "function", "division"])
label("date", "Date", ["date", "document date", "issue date", "dated", "published", "publication date"])
label("last_updated", "Last updated", ["last updated", "updated", "last modified", "revised", "revision date"])
label("effective_date", "Effective date", ["effective date", "effective from", "valid from"])
label("version", "Version", ["version", "revision", "rev", "document version", "release"])
label("status", "Status", ["status", "document status", "stage"])
label("classification", "Classification", [
  "classification",
  "document classification",
  "confidentiality",
  "security classification",
  "sensitivity",
])
label("audience", "Audience", ["audience", "intended audience", "distribution"])
label("scope", "Scope", ["scope"])
label("document_id", "Document ID", ["document id", "doc id", "document number", "reference", "ref", "document reference"])
label("project", "Project", ["project", "program", "programme", "product"])

function cleanValue(raw: string): string {
  return raw
    .replace(/\*\*|__/g, "")
    .replace(/^[\s:：\-–—|]+/, "")
    .replace(/[\s|]+$/, "")
    .replace(/\s+/g, " ")
    .trim()
    .slice(0, MAX_VALUE_CHARS)
}

/**
 * Extract labelled `Label: value` facts from the opening section of a
 * document. Only known labels are accepted so arbitrary prose lines with a
 * colon are not mistaken for metadata. The first occurrence of each key wins.
 */
export function extractHeaderFacts(text: string): DocumentFact[] {
  const head = text.slice(0, HEADER_SCAN_CHARS).split(/\r?\n/).slice(0, HEADER_SCAN_LINES)
  const facts = new Map<string, DocumentFact>()
  for (const rawLine of head) {
    const line = rawLine.replace(/\*\*|__/g, "").replace(/^\s*(?:[-*•]\s+|#+\s+)/, "").trim()
    if (!line || line.length > 400) continue
    let labelText: string | undefined
    let value: string | undefined
    const table = line.match(/^\|\s*([^|]{2,40}?)\s*\|\s*([^|]+?)\s*\|?\s*$/)
    if (table) {
      labelText = table[1]
      value = table[2]
    } else {
      const pair = line.match(/^([A-Za-z][A-Za-z /&()\-]{0,38}?)\s*[:：]\s*(.+)$/)
      if (pair) {
        labelText = pair[1]
        value = pair[2]
      }
    }
    if (!labelText || value === undefined) continue
    const match = LABELS[labelText.trim().toLowerCase().replace(/\s+/g, " ")]
    if (!match || facts.has(match.key)) continue
    const cleaned = cleanValue(value)
    if (!cleaned || /^-+$/.test(cleaned)) continue
    facts.set(match.key, { key: match.key, label: match.label, value: cleaned, origin: "document" })
  }
  return [...facts.values()]
}

const CORE_PROPS: Array<{ tag: string; key: string; label: string }> = [
  { tag: "dc:title", key: "title", label: "Title" },
  { tag: "dc:creator", key: "authors", label: "Author" },
  { tag: "cp:lastModifiedBy", key: "last_modified_by", label: "Last modified by" },
  { tag: "dcterms:created", key: "created", label: "Created" },
  { tag: "dcterms:modified", key: "modified", label: "Modified" },
  { tag: "dc:subject", key: "subject", label: "Subject" },
  { tag: "cp:keywords", key: "keywords", label: "Keywords" },
  { tag: "cp:category", key: "category", label: "Category" },
]

function decodeXml(value: string): string {
  return value
    .replace(/&lt;/g, "<")
    .replace(/&gt;/g, ">")
    .replace(/&quot;/g, '"')
    .replace(/&apos;/g, "'")
    .replace(/&amp;/g, "&")
}

/** Parse Office `docProps/core.xml` into facts. */
export function parseOfficeCoreXml(xml: string): DocumentFact[] {
  const facts: DocumentFact[] = []
  for (const prop of CORE_PROPS) {
    const match = xml.match(new RegExp(`<${prop.tag}(?:\\s[^>]*)?>([\\s\\S]*?)</${prop.tag}>`))
    const value = match ? cleanValue(decodeXml(match[1])) : ""
    if (!value) continue
    const display = /^(created|modified)$/.test(prop.key) ? value.replace(/T.*$/, "") : value
    facts.push({ key: prop.key, label: prop.label, value: display, origin: "file-properties" })
  }
  return facts
}

export async function extractOfficeCoreFacts(base64: string): Promise<DocumentFact[]> {
  const zip = await JSZip.loadAsync(base64, { base64: true })
  const core = zip.file("docProps/core.xml")
  if (!core) return []
  return parseOfficeCoreXml(await core.async("string"))
}

export function fileFacts(fileName: string, sizeBytes: number | null, importedDate: string): DocumentFact[] {
  const ext = fileName.includes(".") ? fileName.split(".").pop()!.toUpperCase() : ""
  const facts: DocumentFact[] = [
    { key: "file_name", label: "File name", value: fileName, origin: "file" },
  ]
  if (ext) facts.push({ key: "file_type", label: "File type", value: ext, origin: "file" })
  if (sizeBytes !== null && sizeBytes >= 0) {
    const size = sizeBytes >= 1024 * 1024
      ? `${(sizeBytes / (1024 * 1024)).toFixed(1)} MB`
      : `${Math.max(1, Math.round(sizeBytes / 1024))} KB`
    facts.push({ key: "file_size", label: "File size", value: size, origin: "file" })
  }
  facts.push({ key: "imported", label: "Imported", value: importedDate, origin: "file" })
  return facts
}

/**
 * Merge facts. Statements in the document win over file properties (a DOCX
 * `dc:creator` is often whoever made the template), but file properties are
 * still kept under their own label when the document does not state one.
 */
export function mergeFacts(...groups: DocumentFact[][]): DocumentFact[] {
  const merged = new Map<string, DocumentFact>()
  for (const group of groups) {
    for (const fact of group) {
      if (!merged.has(fact.key)) merged.set(fact.key, fact)
    }
  }
  return [...merged.values()]
}

const ORIGIN_LABEL: Record<MetadataOrigin, string> = {
  document: "Stated in document",
  "file-properties": "File properties",
  file: "File",
}

function escapeCell(value: string): string {
  return value.replace(/\|/g, "\\|")
}

export function renderMetadataSection(facts: DocumentFact[]): string {
  const rows = facts.map((fact) => `| ${fact.label} | ${escapeCell(fact.value)} | ${ORIGIN_LABEL[fact.origin]} |`)
  return [
    METADATA_MARKER,
    "## Document metadata",
    "",
    "Extracted automatically from the source file at import time.",
    "",
    "| Field | Value | Origin |",
    "| --- | --- | --- |",
    ...rows,
    METADATA_MARKER,
  ].join("\n")
}

/** Frontmatter keys written from facts, in order. */
const FRONTMATTER_KEYS: Array<{ key: string; field: string; list?: boolean }> = [
  { key: "owner", field: "owner" },
  { key: "authors", field: "authors", list: true },
  { key: "organization", field: "organization" },
  { key: "date", field: "document_date" },
  { key: "last_updated", field: "document_updated" },
  { key: "version", field: "version" },
  { key: "status", field: "status" },
  { key: "classification", field: "classification" },
  { key: "document_id", field: "document_id" },
]

function yamlScalar(value: string): string {
  return JSON.stringify(value)
}

function setFrontmatterField(payload: string, field: string, value: string): string {
  const line = `${field}: ${value}`
  const re = new RegExp(`^${field}:.*$`, "m")
  return re.test(payload) ? payload.replace(re, line) : `${payload.replace(/\s+$/, "")}\n${line}`
}

/**
 * Write facts into a source summary page: frontmatter fields plus a
 * marker-delimited section placed after the first heading. Re-applying
 * replaces the previous section, so re-ingest never duplicates it.
 */
export function applyDocumentMetadata(content: string, facts: DocumentFact[]): string {
  if (facts.length === 0) return content
  const byKey = new Map(facts.map((fact) => [fact.key, fact]))
  let page = content.replace(
    new RegExp(`\\n*${METADATA_MARKER}[\\s\\S]*?${METADATA_MARKER}\\n*`, "g"),
    "\n\n",
  )

  const fm = page.match(/^(---\s*\r?\n)([\s\S]*?)(\r?\n---\s*(?:\r?\n|$))/)
  let body = page
  let frontmatter = ""
  if (fm) {
    let payload = fm[2]
    for (const { key, field, list } of FRONTMATTER_KEYS) {
      const fact = byKey.get(key)
      // Only facts the document itself states become frontmatter; file
      // properties stay in the section table where their origin is shown.
      if (!fact || fact.origin !== "document") continue
      const value = list
        ? `[${fact.value.split(/\s*[;,]\s*|\s+and\s+/).filter(Boolean).map(yamlScalar).join(", ")}]`
        : yamlScalar(fact.value)
      payload = setFrontmatterField(payload, field, value)
    }
    frontmatter = `${fm[1]}${payload}${fm[3]}`
    body = page.slice(fm[0].length)
  }

  const section = renderMetadataSection(facts)
  const heading = body.match(/^#\s+.*$/m)
  if (heading && heading.index !== undefined) {
    const end = heading.index + heading[0].length
    body = `${body.slice(0, end).replace(/\s+$/, "")}\n\n${section}\n\n${body.slice(end).replace(/^\s+/, "")}`
  } else {
    body = `${section}\n\n${body.replace(/^\s+/, "")}`
  }
  page = `${frontmatter}${body}`
  return page.replace(/\n{3,}/g, "\n\n").replace(/\s*$/, "\n")
}

export function isOfficeOpenXml(fileName: string): boolean {
  return /\.(docx|docm|xlsx|xlsm|pptx|pptm)$/i.test(fileName)
}
