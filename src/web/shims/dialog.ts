export async function open(): Promise<null> {
  console.warn("[web] Folder and file pickers are part of the desktop app.")
  return null
}

export async function save(): Promise<null> {
  return null
}

export async function message(text: string) {
  console.warn(text)
}
