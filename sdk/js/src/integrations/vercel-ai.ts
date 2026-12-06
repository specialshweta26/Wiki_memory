/**
 * Vercel AI SDK middleware: before each model call, put the memory context
 * for the latest user message in a system message.
 *
 *   import { wrapLanguageModel } from "ai"
 *   const model = wrapLanguageModel({ model: openai("gpt-4o"), middleware: memoryMiddleware({ client, userId }) })
 *
 * Duck-typed against the middleware's `transformParams({ params })` shape, so
 * this package does not depend on `ai`. A failed lookup leaves the call as it was.
 */
import type { MemoryClient } from "../client.js"
import type { ContextInput } from "../types.js"

export interface MemoryMiddlewareOptions extends ContextInput {
  client: MemoryClient
  /** Heading above the block in the system message. */
  heading?: string
  /** Called when the lookup fails (the model call goes ahead without memory). */
  onError?: (error: unknown) => void
}

interface PromptMessage {
  role: string
  content: unknown
}

function textOf(content: unknown): string {
  if (typeof content === "string") return content
  if (Array.isArray(content)) {
    return content
      .map((part) => (part && typeof part === "object" && (part as { type?: string }).type === "text" ? String((part as { text?: unknown }).text ?? "") : ""))
      .join(" ")
  }
  return ""
}

/** The latest user message's text in a prompt (AI SDK message list). */
export function latestUserText(prompt: unknown): string {
  if (!Array.isArray(prompt)) return ""
  for (let i = prompt.length - 1; i >= 0; i--) {
    const message = prompt[i] as PromptMessage
    if (message && message.role === "user") {
      const text = textOf(message.content).trim()
      if (text) return text
    }
  }
  return ""
}

export function memoryMiddleware(options: MemoryMiddlewareOptions) {
  const { client, heading = "What you know about this user and topic", onError, ...context } = options
  return {
    async transformParams({ params }: { params: Record<string, unknown> & { prompt?: unknown } }) {
      const query = latestUserText(params.prompt)
      if (!query) return params
      try {
        const found = await client.context(query, context)
        if (!found.context) return params
        const system: PromptMessage = { role: "system", content: `# ${heading}\n${found.context}` }
        return { ...params, prompt: [system, ...(params.prompt as PromptMessage[])] }
      } catch (error) {
        onError?.(error)
        return params
      }
    },
  }
}
