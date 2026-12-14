import { createHmac, timingSafeEqual } from "node:crypto"
import { LlmWikiError } from "./errors.js"

/**
 * Check that a webhook delivery came from your Memoryx server.
 *
 * Each delivery carries `X-Memoryx-Signature: t=<unix seconds>,v1=<hex>`, where
 * `v1` is HMAC-SHA256 of `"<t>.<raw body>"` with the webhook's secret.
 * Pass the raw body exactly as received.
 */
export const DEFAULT_TOLERANCE_SECONDS = 300

export interface WebhookEvent {
  id: string
  type: string
  createdAt: string
  memoryId: number | null
  actor: string
  /** The end user's id for service-key memories, else the owner's user id. */
  userId: string
  endUser: boolean
  visibility: string | null
  agentId: string | null
  runId: string | null
  kind: string | null
  /** Null for deletions and erased memories. */
  content: string | null
  status: string | null
}

export interface WebhookDelivery {
  webhookId: string
  deliveryId?: string
  projectId: string
  type: "memory.changes" | "ping"
  events: WebhookEvent[]
}

export function webhookSignature(secret: string, timestamp: number, body: string | Uint8Array): string {
  const mac = createHmac("sha256", secret).update(`${timestamp}.`).update(body).digest("hex")
  return `t=${timestamp},v1=${mac}`
}

export function verifyWebhook(
  secret: string,
  body: string | Uint8Array,
  signature: string,
  options: { toleranceSeconds?: number; now?: number } = {},
): WebhookDelivery {
  const parts = Object.fromEntries(
    (signature ?? "")
      .split(",")
      .filter((p) => p.includes("="))
      .map((p) => [p.slice(0, p.indexOf("=")), p.slice(p.indexOf("=") + 1)]),
  )
  const timestamp = Number(parts.t)
  if (!Number.isInteger(timestamp) || !parts.v1) throw new LlmWikiError("webhook signature header is malformed")
  const tolerance = options.toleranceSeconds ?? DEFAULT_TOLERANCE_SECONDS
  const now = options.now ?? Date.now() / 1000
  if (tolerance && Math.abs(now - timestamp) > tolerance) throw new LlmWikiError("webhook signature is too old")
  const expected = Buffer.from(webhookSignature(secret, timestamp, body).split("v1=")[1] ?? "")
  const given = Buffer.from(String(parts.v1))
  if (expected.length !== given.length || !timingSafeEqual(expected, given)) throw new LlmWikiError("webhook signature does not match")
  return JSON.parse(typeof body === "string" ? body : Buffer.from(body).toString("utf8")) as WebhookDelivery
}
