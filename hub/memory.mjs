import { randomBytes, scryptSync, timingSafeEqual } from "node:crypto"

export const ORG_NAME = "Agilitas Intelligence"

export function hashPassword(password, salt = randomBytes(16).toString("hex")) {
  const hash = scryptSync(password, salt, 32).toString("hex")
  return `${salt}:${hash}`
}

export function verifyPassword(password, stored) {
  const [salt, hash] = stored.split(":")
  if (!salt || !hash) return false
  const next = scryptSync(password, salt, 32)
  const prev = Buffer.from(hash, "hex")
  if (next.length !== prev.length) return false
  return timingSafeEqual(next, prev)
}

export function seedStore() {
  return {
    users: [
      user("admin", "Asha Menon", "admin@agilitas.local", "admin-hub-2026", "admin"),
      user("rina", "Rina Shah", "rina@agilitas.local", "rina-hub-2026", "member"),
      user("arun", "Arun Iyer", "arun@agilitas.local", "arun-hub-2026", "member"),
    ],
    memories: [
      memory("org", "org-positioning", null, "What Agilitas Intelligence does", "Agilitas Intelligence builds operational knowledge systems for retail and sportswear brands. The company knowledge hub is the shared memory for product, store, and planning decisions."),
      memory("org", "org-feed-rule", null, "Organization feed rule", "Organization memory is visible to every signed-in Agilitas user. Personal memory is visible only to its owner. Answers must cite which space a fact came from."),
      memory("org", "org-brands", null, "Brand coverage", "The shared feed covers One8 and partner store operations: inventory, sell-through, and store execution. Figures in the org feed are the source of truth for company-wide questions."),
    ],
  }
}

function user(id, name, email, password, role) {
  return { id, name, email, passwordHash: hashPassword(password), role }
}

function memory(scope, id, ownerId, title, body) {
  return { id, scope, ownerId, title, body, updatedAt: "2026-11-27T00:00:00.000Z" }
}

export function tokenize(text) {
  return [...new Set(
    text.toLowerCase().split(/[^a-z0-9]+/).filter((token) => token.length > 1 && !STOP.has(token)),
  )]
}

const STOP = new Set(["the", "is", "a", "an", "what", "how", "of", "to", "and", "in", "for", "on"])

export function searchMemories(memories, user, question) {
  const tokens = tokenize(question)
  const visible = memories.filter((item) => item.scope === "org" || item.ownerId === user.id)
  const ranked = visible.map((item) => {
    const titleTokens = tokenize(item.title)
    const bodyTokens = tokenize(item.body)
    let score = 0
    for (const token of tokens) {
      if (titleTokens.includes(token)) score += 5
      if (bodyTokens.includes(token)) score += 1
      if (item.title.toLowerCase() === question.trim().toLowerCase()) score += 20
    }
    return { ...item, score }
  }).filter((item) => item.score > 0)
  ranked.sort((a, b) => b.score - a.score || a.title.localeCompare(b.title))
  return { tokens, results: ranked.slice(0, 8) }
}

export function answerFromMemories(user, results, question) {
  if (results.length === 0) {
    return `${user.name}, nothing in the Agilitas organization feed or your personal memory matches “${question}”.`
  }
  const lines = results.map((item, index) => {
    const space = item.scope === "org" ? "organization" : "personal"
    return `[${index + 1}] ${item.title} (${space})\n${item.body}`
  })
  return lines.join("\n\n")
}
