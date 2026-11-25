import { getHttpFetch } from "@/lib/tauri-fetch"

/**
 * Live model discovery for OpenAI and OpenAI-compatible providers.
 *
 * Static `suggestedModels` lists go stale as vendors ship new models, so the
 * settings model picker can ask the provider's `GET /models` endpoint for the
 * models this API key can actually use.
 */

export interface ProviderModelQuery {
  provider: string
  /** Base URL such as https://api.example.com/v1 (custom providers). */
  baseUrl?: string
  apiKey?: string
}

// OpenAI's /models also lists embedding, audio, image and moderation models
// that cannot serve chat completions; hide them from the chat model picker.
const NON_CHAT_MODEL_PATTERN =
  /(embedding|whisper|tts|dall-e|davinci|babbage|moderation|transcribe|audio|realtime|image|sora|search-preview|computer-use)/i

export function supportsModelDiscovery(provider: string): boolean {
  return provider === "openai" || provider === "custom"
}

export function modelsEndpoint(query: ProviderModelQuery): string | null {
  if (query.provider === "openai") return "https://api.openai.com/v1/models"
  if (query.provider === "custom") {
    const base = (query.baseUrl ?? "").trim().replace(/\/+$/, "")
    if (!/^https?:\/\//i.test(base)) return null
    const root = base.replace(/\/chat\/completions$/i, "").replace(/\/responses$/i, "")
    return `${root}/models`
  }
  return null
}

/**
 * Parse an OpenAI-style `{ data: [{ id, created }] }` response into chat
 * model ids, newest first.
 */
export function parseModelList(json: unknown, provider: string): string[] {
  const data = (json as { data?: unknown })?.data
  if (!Array.isArray(data)) return []
  const models = data
    .map((item) => {
      const obj = item as { id?: unknown; created?: unknown }
      return {
        id: typeof obj.id === "string" ? obj.id.trim() : "",
        created: typeof obj.created === "number" ? obj.created : 0,
      }
    })
    .filter((item) => item.id.length > 0)
    .filter((item) => provider !== "openai" || !NON_CHAT_MODEL_PATTERN.test(item.id))
  const seen = new Set<string>()
  return models
    .sort((a, b) => b.created - a.created || a.id.localeCompare(b.id))
    .map((item) => item.id)
    .filter((id) => (seen.has(id) ? false : (seen.add(id), true)))
}

export async function fetchProviderModels(query: ProviderModelQuery): Promise<string[]> {
  const url = modelsEndpoint(query)
  if (!url) throw new Error("This provider does not support listing models. Enter a base URL first.")
  if (query.provider === "openai" && !query.apiKey?.trim()) {
    throw new Error("Enter your API key first.")
  }
  const httpFetch = await getHttpFetch()
  const headers: Record<string, string> = { Accept: "application/json" }
  if (query.apiKey?.trim()) headers.Authorization = `Bearer ${query.apiKey.trim()}`
  const response = await httpFetch(url, { method: "GET", headers })
  if (!response.ok) {
    const detail = response.status === 401 ? "invalid API key" : `HTTP ${response.status}`
    throw new Error(`Could not load models (${detail}).`)
  }
  const models = parseModelList(await response.json(), query.provider)
  if (models.length === 0) throw new Error("The provider returned no chat models.")
  return models
}
