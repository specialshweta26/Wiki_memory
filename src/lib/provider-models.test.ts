import { describe, expect, it } from "vitest"
import { modelsEndpoint, parseModelList, supportsModelDiscovery } from "./provider-models"

describe("provider model discovery", () => {
  it("resolves the models endpoint for OpenAI and custom base URLs", () => {
    expect(modelsEndpoint({ provider: "openai" })).toBe("https://api.openai.com/v1/models")
    expect(modelsEndpoint({ provider: "custom", baseUrl: "https://openrouter.ai/api/v1/" })).toBe(
      "https://openrouter.ai/api/v1/models",
    )
    expect(
      modelsEndpoint({ provider: "custom", baseUrl: "https://api.example.com/v1/chat/completions" }),
    ).toBe("https://api.example.com/v1/models")
    expect(modelsEndpoint({ provider: "custom", baseUrl: "" })).toBeNull()
    expect(modelsEndpoint({ provider: "anthropic" })).toBeNull()
    expect(supportsModelDiscovery("openai")).toBe(true)
    expect(supportsModelDiscovery("ollama")).toBe(false)
  })

  it("lists OpenAI chat models newest first and hides non-chat models", () => {
    const models = parseModelList(
      {
        data: [
          { id: "gpt-4o", created: 100 },
          { id: "text-embedding-3-large", created: 500 },
          { id: "gpt-5.2", created: 400 },
          { id: "whisper-1", created: 50 },
          { id: "gpt-image-1", created: 450 },
          { id: "gpt-5-mini", created: 300 },
          { id: "gpt-5.2", created: 400 },
        ],
      },
      "openai",
    )
    expect(models).toEqual(["gpt-5.2", "gpt-5-mini", "gpt-4o"])
  })

  it("keeps every model id for custom providers and tolerates bad payloads", () => {
    expect(parseModelList({ data: [{ id: "vendor/embedding-model" }, { id: "x" }] }, "custom")).toEqual([
      "vendor/embedding-model",
      "x",
    ])
    expect(parseModelList({ nope: true }, "openai")).toEqual([])
    expect(parseModelList(null, "openai")).toEqual([])
  })
})
