const SAFE: Record<string, unknown> = {
  clip_server_status: "stopped",
  api_server_status: "stopped",
  api_server_reload_config: "stopped",
}

export async function invoke<T>(command: string, _args?: Record<string, unknown>): Promise<T> {
  if (command in SAFE) return SAFE[command] as T
  console.warn(`[web] ${command} is not available in the browser. It still runs inside the desktop app.`)
  return undefined as T
}

export function convertFileSrc(path: string) {
  return path
}
