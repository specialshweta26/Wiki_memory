// Bundles the server-side ingest worker (src/worker/ingest-worker.ts) for
// Node: the app's ingest code with desktop APIs replaced by server calls.
//   npx vite build --config vite.worker.config.ts
import path from "path"
import { readFileSync } from "fs"
import { defineConfig } from "vite"

const pkg = JSON.parse(readFileSync(path.resolve(__dirname, "package.json"), "utf-8"))
const shim = (name: string) => path.resolve(__dirname, "src/worker/shims", name)

export default defineConfig({
  resolve: {
    alias: [
      { find: "@tauri-apps/api/core", replacement: shim("core.ts") },
      { find: "@tauri-apps/api/event", replacement: shim("event.ts") },
      { find: "@tauri-apps/api/window", replacement: shim("noop.ts") },
      { find: "@tauri-apps/plugin-dialog", replacement: shim("noop.ts") },
      { find: "@tauri-apps/plugin-store", replacement: shim("store.ts") },
      { find: "@tauri-apps/plugin-opener", replacement: shim("noop.ts") },
      { find: "@tauri-apps/plugin-autostart", replacement: shim("noop.ts") },
      { find: "@tauri-apps/plugin-http", replacement: shim("http.ts") },
      { find: "@", replacement: path.resolve(__dirname, "src") },
    ],
  },
  define: {
    __APP_VERSION__: JSON.stringify(pkg.version),
    __LLM_WIKI_SERVER__: "false",
  },
  build: {
    ssr: "src/worker/ingest-worker.ts",
    outDir: "dist-worker",
    target: "node20",
    emptyOutDir: true,
    rollupOptions: { output: { format: "esm", entryFileNames: "ingest-worker.mjs" } },
  },
  ssr: { noExternal: true },
})
