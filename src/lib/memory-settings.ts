import { load } from "@tauri-apps/plugin-store"
import { create } from "zustand"

/**
 * How chat uses memory (Settings → Memory). Saved with the other app
 * settings; on the web app that is per person on the server.
 *
 * - `learnFromChats`: after each answer, extract lasting facts about the
 *   person in the background. "Remember …" requests are always kept.
 * - `requireApproval`: what chat infers waits in the Review tab as a
 *   proposal instead of being used at once.
 */
export interface MemorySettings {
  learnFromChats: boolean
  requireApproval: boolean
}

export const DEFAULT_MEMORY_SETTINGS: MemorySettings = { learnFromChats: true, requireApproval: false }

const STORE_NAME = "app-state.json"
const MEMORY_SETTINGS_KEY = "memorySettings"

interface MemorySettingsState extends MemorySettings {
  loaded: boolean
  load: () => Promise<void>
  update: (patch: Partial<MemorySettings>) => Promise<void>
}

export const useMemorySettings = create<MemorySettingsState>((set, get) => ({
  ...DEFAULT_MEMORY_SETTINGS,
  loaded: false,
  load: async () => {
    try {
      const store = await load(STORE_NAME, { autoSave: true, defaults: {} })
      const saved = (await store.get<Partial<MemorySettings>>(MEMORY_SETTINGS_KEY)) ?? {}
      set({ ...DEFAULT_MEMORY_SETTINGS, ...saved, loaded: true })
    } catch {
      set({ loaded: true })
    }
  },
  update: async (patch) => {
    const next: MemorySettings = {
      learnFromChats: patch.learnFromChats ?? get().learnFromChats,
      requireApproval: patch.requireApproval ?? get().requireApproval,
    }
    set(next)
    const store = await load(STORE_NAME, { autoSave: true, defaults: {} })
    await store.set(MEMORY_SETTINGS_KEY, next)
  },
}))
