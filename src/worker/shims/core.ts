import { serverCall } from "./runtime"

export async function invoke<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  const body = await serverCall<{ result: T }>("/api/v1/bridge", { body: { command, args: args ?? {} } })
  return body.result
}

export function convertFileSrc(path: string) {
  return path
}
