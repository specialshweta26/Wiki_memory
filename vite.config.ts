import path from "path"
import { readFileSync } from "fs"
import { defineConfig } from "vite"
import react from "@vitejs/plugin-react"
import tailwindcss from "@tailwindcss/vite"

const host = process.env.TAURI_DEV_HOST
const serverTarget = process.env.LLM_WIKI_SERVER_URL || "http://127.0.0.1:8080"

// Read version from package.json at config-load time so the Settings
// UI can show the running app version without duplicating the string.
const pkgJson = JSON.parse(readFileSync(path.resolve(__dirname, "package.json"), "utf-8"))

// https://vitejs.dev/config/
export default defineConfig(async ({ mode }) => ({
  plugins: [react(), tailwindcss()],

  resolve: {
    alias: {
      // Hosted app: the server owns the ingest queue (see src/web/server-ingest-queue.ts).
      ...(mode === "server"
        ? { "@/lib/ingest-queue": path.resolve(__dirname, "./src/web/server-ingest-queue.ts") }
        : {}),
      "@": path.resolve(__dirname, "./src"),
      ...(mode === "web" || mode === "server"
        ? {
            "@tauri-apps/api/core": path.resolve(__dirname, "./src/web/shims/core.ts"),
            "@tauri-apps/api/event": path.resolve(__dirname, "./src/web/shims/event.ts"),
            "@tauri-apps/api/window": path.resolve(__dirname, "./src/web/shims/window.ts"),
            "@tauri-apps/plugin-dialog": path.resolve(__dirname, "./src/web/shims/dialog.ts"),
            "@tauri-apps/plugin-store": path.resolve(__dirname, "./src/web/shims/store.ts"),
            "@tauri-apps/plugin-opener": path.resolve(__dirname, "./src/web/shims/opener.ts"),
            "@tauri-apps/plugin-autostart": path.resolve(__dirname, "./src/web/shims/autostart.ts"),
            "@tauri-apps/plugin-http": path.resolve(__dirname, "./src/web/shims/http.ts"),
          }
        : {}),
    },
  },

  define: {
    __APP_VERSION__: JSON.stringify(pkgJson.version),
    // Web app served by llm-wiki-server (no desktop app); see plans/standalone-server.md.
    __LLM_WIKI_SERVER__: JSON.stringify(mode === "server"),
  },

  // Vite options tailored for Tauri development and only applied in `tauri dev` or `tauri build`
  //
  // 1. prevent vite from obscuring rust errors
  clearScreen: false,
  // 2. tauri expects a fixed port, fail if that port is not available
  server: {
    port: mode === "web" || mode === "server" ? 5173 : 1420,
    strictPort: mode !== "web",
    // `npm run dev:server`: API calls go to a running llm-wiki-server.
    proxy: mode === "server" ? { "/api": serverTarget, "/mcp": serverTarget } : undefined,
    host: host || false,
    hmr: host
      ? {
          protocol: "ws",
          host,
          port: 1421,
        }
      : undefined,
    watch: {
      // 3. tell vite to ignore watching `src-tauri`
      ignored: ["**/src-tauri/**"],
    },
  },

  test: {
    environment: "node",
    exclude: ["**/node_modules/**", "**/dist/**", "hub/**"],
    // Loads .env.test.local into process.env for real-LLM tests.
    // The loader itself is a no-op if the file is absent, so this is
    // safe to keep on for every test run.
    setupFiles: ["./src/test-helpers/load-test-env.ts"],
  },
}))
