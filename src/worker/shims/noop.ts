// Desktop-only plugins have no meaning in the worker.
export async function open() {
  return null
}
export async function save() {
  return null
}
export async function message() {}
export async function openUrl() {}
export async function openPath() {}
export async function isEnabled() {
  return false
}
export async function enable() {}
export async function disable() {}
export function getCurrentWindow() {
  return { async setTheme() {}, async setBackgroundColor() {} }
}
