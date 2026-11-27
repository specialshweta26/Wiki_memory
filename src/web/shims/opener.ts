export async function openUrl(url: string) {
  window.open(url, "_blank", "noopener")
}

export async function openPath(path: string) {
  console.warn(`[web] Cannot open a local path in the browser: ${path}`)
}
