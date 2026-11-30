import { SERVER_MODE } from "./server"

export async function openUrl(url: string) {
  window.open(url, "_blank", "noopener")
}

export async function openPath(path: string) {
  if (SERVER_MODE) {
    window.open(`/api/v1/file?path=${encodeURIComponent(path)}`, "_blank", "noopener")
    return
  }
  console.warn(`[web] Cannot open a local path in the browser: ${path}`)
}
