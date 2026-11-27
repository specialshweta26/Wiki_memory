import { pickLocalFiles, pickLocalFolder } from "@/lib/local-files"

export async function open(options?: { directory?: boolean; multiple?: boolean }): Promise<string | string[] | null> {
  if (options?.directory) return pickLocalFolder()
  const files = await pickLocalFiles()
  if (files.length === 0) return null
  return options?.multiple ? files : files[0]
}

export async function save(): Promise<null> {
  return null
}

export async function message(text: string) {
  console.warn(text)
}
