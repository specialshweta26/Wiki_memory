import { useState } from "react"
import { useTranslation } from "react-i18next"
import { ThumbsDown, ThumbsUp } from "lucide-react"
import { invoke } from "@tauri-apps/api/core"
import { useWikiStore } from "@/stores/wiki-store"
import { useChatStore, type DisplayMessage } from "@/stores/chat-store"

/**
 * Thumbs up / down under an answer. The rating is stored with the question,
 * the answer and the passages it used (see commands/feedback.rs): later
 * questions close in meaning rank those passages up or down, and editors
 * review the answers people disliked.
 */
export function AnswerFeedback({ message }: { message: DisplayMessage }) {
  const { t } = useTranslation()
  const projectPath = useWikiStore((s) => s.project?.path ?? null)
  const question = useChatStore((s) => {
    const index = s.messages.findIndex((m) => m.id === message.id)
    for (let i = index - 1; i >= 0; i--) {
      const m = s.messages[i]
      if (m.conversationId === message.conversationId && m.role === "user") return m.content
    }
    return ""
  })
  const [rating, setRating] = useState<number>(() => readStoredRating(message.id))
  const [asking, setAsking] = useState(false)
  const [comment, setComment] = useState("")
  const [error, setError] = useState<string | null>(null)

  if (!projectPath || !question) return null

  const send = async (value: number, note = "") => {
    setError(null)
    try {
      await invoke("submit_answer_feedback", {
        projectPath,
        feedback: {
          sessionId: message.conversationId,
          question,
          answer: message.content,
          rating: value,
          comment: note,
          references: (message.references ?? []).map((r) => ({
            kind: r.path.startsWith("raw/") ? "source" : r.kind ?? "wiki",
            path: r.path,
            title: r.title,
          })),
        },
      })
      setRating(value)
      storeRating(message.id, value)
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err))
    }
  }

  const button = (value: 1 | -1) => {
    const active = rating === value
    const Icon = value === 1 ? ThumbsUp : ThumbsDown
    return (
      <button
        type="button"
        title={value === 1 ? t("chat.feedbackGood", "Good answer") : t("chat.feedbackBad", "Bad answer")}
        aria-pressed={active}
        onClick={() => {
          if (active) return void send(0)
          if (value === -1) setAsking(true)
          void send(value)
        }}
        className={`inline-flex items-center rounded px-1.5 py-0.5 transition-colors hover:bg-primary/10 ${
          active ? (value === 1 ? "text-emerald-600" : "text-destructive") : "text-muted-foreground hover:text-primary"
        }`}
      >
        <Icon className="h-3 w-3" />
      </button>
    )
  }

  return (
    <span className="inline-flex items-center gap-0.5">
      {button(1)}
      {button(-1)}
      {asking && rating === -1 && (
        <form
          className="ml-1 inline-flex items-center gap-1"
          onSubmit={(e) => {
            e.preventDefault()
            void send(-1, comment.trim())
            setAsking(false)
          }}
        >
          <input
            autoFocus
            value={comment}
            onChange={(e) => setComment(e.target.value)}
            placeholder={t("chat.feedbackWhy", "What was wrong? (optional)")}
            className="h-6 w-56 rounded border bg-background px-2 text-[11px]"
          />
          <button type="submit" className="rounded px-1.5 py-0.5 text-[11px] text-muted-foreground hover:bg-primary/10 hover:text-primary">
            {t("chat.feedbackSend", "Send")}
          </button>
        </form>
      )}
      {error && <span className="ml-1 text-[11px] text-destructive">{error}</span>}
    </span>
  )
}

const STORAGE_KEY = "llm-wiki:answer-feedback"

function readStoredRating(id: string): number {
  try {
    return Number(JSON.parse(localStorage.getItem(STORAGE_KEY) ?? "{}")[id] ?? 0)
  } catch {
    return 0
  }
}

function storeRating(id: string, value: number) {
  try {
    const all = JSON.parse(localStorage.getItem(STORAGE_KEY) ?? "{}")
    if (value === 0) delete all[id]
    else all[id] = value
    localStorage.setItem(STORAGE_KEY, JSON.stringify(all))
  } catch {
    // ratings still reach the server; only the highlighted thumb is lost
  }
}
