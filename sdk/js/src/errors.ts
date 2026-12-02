export class LlmWikiError extends Error {
  readonly status?: number

  constructor(message: string, status?: number) {
    super(message)
    this.name = "LlmWikiError"
    this.status = status
  }
}
