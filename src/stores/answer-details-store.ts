import { create } from "zustand"
import type { MessageReference } from "@/stores/chat-store"

export type AnswerDetailsTab = "graph" | "sources" | "figures"

export interface AnswerDetails {
  references: MessageReference[]
  tab: AnswerDetailsTab
  /** Opens one reference in the reference preview (owned by the message). */
  openReference?: (reference: MessageReference) => void
}

interface AnswerDetailsState {
  details: AnswerDetails | null
  show: (details: AnswerDetails) => void
  setTab: (tab: AnswerDetailsTab) => void
  close: () => void
}

/**
 * The chat side pane for an answer's sources, evidence graph and figures.
 * Messages open it; the chat panel renders it beside the conversation.
 */
export const useAnswerDetailsStore = create<AnswerDetailsState>((set) => ({
  details: null,
  show: (details) => set({ details }),
  setTab: (tab) => set((state) => (state.details ? { details: { ...state.details, tab } } : state)),
  close: () => set({ details: null }),
}))
