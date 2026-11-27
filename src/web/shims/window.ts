export type Theme = "light" | "dark"

export function getCurrentWindow() {
  return {
    async setTheme(_theme: Theme) {},
    async setBackgroundColor(_color: string) {},
  }
}
