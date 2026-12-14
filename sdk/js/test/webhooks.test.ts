import assert from "node:assert/strict"
import { createHmac } from "node:crypto"
import test from "node:test"
import { LlmWikiError, verifyWebhook, webhookSignature } from "../src/index.js"

const body = JSON.stringify({ webhookId: "wh_1", projectId: "p", type: "memory.changes", events: [{ type: "memory.added", userId: "alice" }] })

test("a valid delivery verifies and parses", () => {
  const sig = webhookSignature("whsec_x", 1000, body)
  assert.equal(verifyWebhook("whsec_x", body, sig, { now: 1010 }).events[0]?.userId, "alice")
})

test("same framing as the server: HMAC-SHA256 of '<t>.<body>'", () => {
  const mac = createHmac("sha256", "Jefe").update("0.what do ya want for nothing?").digest("hex")
  assert.equal(webhookSignature("Jefe", 0, "what do ya want for nothing?"), `t=0,v1=${mac}`)
})

test("tampered, wrongly signed, old and malformed deliveries are refused", () => {
  const sig = webhookSignature("whsec_x", 1000, body)
  assert.throws(() => verifyWebhook("whsec_x", body + " ", sig, { now: 1000 }), LlmWikiError)
  assert.throws(() => verifyWebhook("whsec_other", body, sig, { now: 1000 }), LlmWikiError)
  assert.throws(() => verifyWebhook("whsec_x", body, sig, { now: 1301 }), LlmWikiError)
  assert.throws(() => verifyWebhook("whsec_x", body, "nonsense", { now: 1000 }), LlmWikiError)
})
