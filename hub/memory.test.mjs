import test from "node:test"
import assert from "node:assert/strict"
import { answerFromMemories, searchMemories, seedStore, verifyPassword } from "./memory.mjs"

test("org memory is visible to a member and other people's notes are not", () => {
  const store = seedStore()
  store.memories.push({
    id: "rina-note",
    scope: "personal",
    ownerId: "rina",
    title: "Rina store visit",
    body: "Delhi flagship inventory was short on One8 tees.",
    updatedAt: "2026-11-27T00:00:00.000Z",
  })
  const rina = store.users.find((user) => user.id === "rina")
  const arun = store.users.find((user) => user.id === "arun")
  const rinaHits = searchMemories(store.memories, rina, "short on tees").results
  const arunHits = searchMemories(store.memories, arun, "short on tees").results
  assert.equal(rinaHits[0].id, "rina-note")
  assert.equal(arunHits.length, 0)
  const org = searchMemories(store.memories, arun, "organization feed rule").results
  assert.equal(org[0].scope, "org")
})

test("seeded passwords verify and answers name the space", () => {
  const store = seedStore()
  const admin = store.users[0]
  assert.equal(verifyPassword("admin-hub-2026", admin.passwordHash), true)
  assert.equal(verifyPassword("nope", admin.passwordHash), false)
  const { results } = searchMemories(store.memories, admin, "What Agilitas Intelligence does")
  const answer = answerFromMemories(admin, results, "What Agilitas Intelligence does")
  assert.match(answer, /organization/)
})
