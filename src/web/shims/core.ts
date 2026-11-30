const SAFE: Record<string, unknown> = {
  clip_server_status: "stopped",
  api_server_reload_config: "ok",
  set_close_behavior: "ok",
}

const BRIDGE = "http://127.0.0.1:19828/api/v1/bridge"

export async function invoke<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  if (command in SAFE) return SAFE[command] as T
  let response: Response
  try {
    response = await fetch(BRIDGE, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ command, args: args ?? {} }),
    })
  } catch {
    throw new Error("The desktop backend is not running. Start it, then retry.")
  }
  const body = await response.json().catch(() => ({}))
  if (!response.ok || body.ok === false) {
    throw new Error(body.error || `${command} failed`)
  }
  return body.result as T
}

export function convertFileSrc(path: string) {
  return path
}
