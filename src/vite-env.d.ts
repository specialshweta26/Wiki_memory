/// <reference types="vite/client" />

/** App version injected by Vite's `define` from package.json. */
declare const __APP_VERSION__: string

/** True in the build served by llm-wiki-server (`vite build --mode server`). */
declare const __LLM_WIKI_SERVER__: boolean
