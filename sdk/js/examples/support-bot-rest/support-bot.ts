/**
 * Customer support agent on LangGraph.js, calling the Memoryx REST API directly (no SDK).
 *
 *   Organisation brain   SOP passages + approved support lessons
 *   Customer brain       this customer's memory (service key + userId)
 *   Company systems      customer, orders, returns (backend.ts: replace with your APIs)
 *
 *   START → recall ─▶ agent ⇄ tools ─▶ learn → END
 *
 *   MEMORYX_SERVICE_KEY=lwk_... SOP_PROJECT_ID=ws_... OPENAI_API_KEY=sk-... \
 *     npx tsx support-bot.ts --customer cus_1002 "My boots still haven't arrived. Where are they?"
 */
import { randomUUID } from "node:crypto"
import { createInterface } from "node:readline/promises"
import { parseArgs } from "node:util"
import { AIMessage, type BaseMessage, HumanMessage, SystemMessage } from "@langchain/core/messages"
import { tool } from "@langchain/core/tools"
import { Annotation, END, MemorySaver, MessagesAnnotation, START, StateGraph } from "@langchain/langgraph"
import { ToolNode, toolsCondition } from "@langchain/langgraph/prebuilt"
import { ChatOpenAI } from "@langchain/openai"
import { z } from "zod"
import { Backend } from "./backend.js"
import { MEMORYX_URL, Memoryx, MemoryxError, type SopHit } from "./memoryx.js"

const AGENT_ID = "support-bot"

const ROLE = `You are a customer support agent for Acme Outdoor.

Follow the company's SOPs exactly. The relevant SOP passages are below; call
search_sops when a case needs a rule you don't have. Quote the SOP id (e.g.
SOP-RET-01) when you apply a rule with a limit or a date. Never make up a
policy, limit or date: if the SOPs don't cover it, say you will check and escalate.

Before answering about an order or a return, call get_customer_details (the
customer's tier changes some rules), then get_order_status or
get_return_details. They give day counts (daysSinceLastScan, ...): compare
them with the SOP thresholds. Check every numbered rule of the matching SOP and
apply the most specific one that fits before a general rule. Escalate only when
an SOP says so.

The customer's memory is what they told us before. Use it so they never repeat
themselves; it is not policy. When they state a lasting preference or we promise
something, call remember_about_customer.

When a conversation shows a gap or a contradiction in the SOPs, call
propose_support_lesson; a supervisor approves it before other agents see it.`

const SupportState = Annotation.Root({
  ...MessagesAnnotation.spec,
  sops: Annotation<string>(),
  customerMemory: Annotation<string>(),
})
type State = typeof SupportState.State

const textOf = (message: BaseMessage): string =>
  typeof message.content === "string"
    ? message.content
    : message.content.map((part) => ("text" in part && typeof part.text === "string" ? part.text : "")).join("")

const lastQuestion = (messages: BaseMessage[]): string => {
  const human = [...messages].reverse().find((m) => m.getType() === "human")
  return human ? textOf(human) : ""
}

const formatSops = (hits: SopHit[]) => hits.map((h) => `[${h.path}]\n${h.snippet}`).join("\n\n")

export function buildSupportBot(api: Memoryx, customerId: string, backend: Backend, model: ChatOpenAI) {
  // ── Company systems ───────────────────────────────────────────────────
  const getCustomerDetails = tool(async () => JSON.stringify({ ...backend.customer(), orders: backend.orders() }), {
    name: "get_customer_details",
    description: "The signed-in customer's profile (name, tier, city, last 4 card digits, recent contacts) and their orders.",
    schema: z.object({}),
  })
  const getOrderStatus = tool(async ({ orderId }) => JSON.stringify(backend.order(orderId)), {
    name: "get_order_status",
    description: "An order: items, shipping, dates, carrier, last scan, and day counts (daysSinceLastScan, daysPastPromisedDate).",
    schema: z.object({ orderId: z.string().describe("e.g. ORD-5003") }),
  })
  const getReturnDetails = tool(async ({ orderId }) => JSON.stringify(backend.returns(orderId ?? "")), {
    name: "get_return_details",
    description: "The customer's returns (all, or for one order): status, label scan, warehouse receipt, refund, daysSinceLabelScan.",
    schema: z.object({ orderId: z.string().optional() }),
  })
  const escalate = tool(
    async ({ reason }) => JSON.stringify({ ticket: `T2-${randomUUID().slice(0, 6).toUpperCase()}`, queue: "support-tier2", reason }), // demo
    { name: "escalate", description: "Open a tier-2 ticket (SOP-ESC-01); returns the reference to give the customer.", schema: z.object({ reason: z.string() }) },
  )

  // ── Organisation brain ────────────────────────────────────────────────
  const searchSops = tool(async ({ query }) => formatSops(await api.searchSops(query, 5)) || "No SOP passage found.", {
    name: "search_sops",
    description: "Search the support SOPs: exact passages with the SOP file.",
    schema: z.object({ query: z.string() }),
  })
  const proposeSupportLesson = tool(
    async ({ lesson }) => {
      try {
        const { results = [] } = await api.proposeLesson(lesson, customerId)
        return results.some((r) => r.event === "PROPOSE") ? "Sent for a supervisor's approval." : "Added to support knowledge."
      } catch (err) {
        return `Could not propose it: ${(err as Error).message}`
      }
    },
    {
      name: "propose_support_lesson",
      description: "Propose a lesson for every support agent (an SOP gap, a recurring issue). A supervisor approves it first.",
      schema: z.object({ lesson: z.string() }),
    },
  )

  // ── Customer brain ────────────────────────────────────────────────────
  const searchCustomerMemory = tool(
    async ({ query }) => (await api.searchMemory(query, customerId, AGENT_ID)).map((m) => `- ${m.content}`).join("\n") || "Nothing remembered about that.",
    { name: "search_customer_memory", description: "Search what this customer told us in earlier conversations.", schema: z.object({ query: z.string() }) },
  )
  const rememberAboutCustomer = tool(
    async ({ fact }) => {
      await api.remember(fact, customerId, AGENT_ID)
      return "Remembered."
    },
    {
      name: "remember_about_customer",
      description: "Remember one lasting thing about this customer: a preference, an open problem, or a promise we made.",
      schema: z.object({ fact: z.string() }),
    },
  )

  const tools = [getCustomerDetails, getOrderStatus, getReturnDetails, escalate, searchSops, proposeSupportLesson, searchCustomerMemory, rememberAboutCustomer]
  const llm = model.bindTools(tools)

  /** Load both brains for the latest question, before the model runs. */
  const recall = async (state: State) => {
    const question = lastQuestion(state.messages)
    const [hits, lessons, memory] = await Promise.all([
      api.searchSops(question),
      api.searchLessons(question, customerId),
      api.customerContext(question, customerId, AGENT_ID),
    ])
    let sops = formatSops(hits)
    if (lessons.length) sops += `\n\nApproved support lessons:\n${lessons.map((m) => `- ${m.content}`).join("\n")}`
    return { sops: sops || "(no SOP matched; use search_sops)", customerMemory: memory || "(first conversation with this customer)" }
  }

  const agent = async (state: State) => {
    const system = `${ROLE}\n\n## SOPs for this question\n${state.sops}\n\n## This customer's memory\n${state.customerMemory}`
    return { messages: [await llm.invoke([new SystemMessage(system), ...state.messages])] }
  }

  /** Store the finished turn; the server extracts lasting facts about the customer. */
  const learn = async (state: State) => {
    const reply = state.messages.at(-1)
    const question = lastQuestion(state.messages)
    if (reply instanceof AIMessage && !reply.tool_calls?.length && question) {
      await api.captureTurn(question, textOf(reply), customerId, AGENT_ID).catch((err: MemoryxError) => console.error(`(memory not saved: ${err.message})`))
    }
    return {}
  }

  return new StateGraph(SupportState)
    .addNode("recall", recall)
    .addNode("agent", agent)
    .addNode("tools", new ToolNode(tools))
    .addNode("learn", learn)
    .addEdge(START, "recall")
    .addEdge("recall", "agent")
    .addConditionalEdges("agent", toolsCondition, { tools: "tools", [END]: "learn" })
    .addEdge("tools", "agent")
    .addEdge("learn", END)
    .compile({ checkpointer: new MemorySaver() })
}

// ── Command line ──────────────────────────────────────────────────────────

const { values, positionals } = parseArgs({
  allowPositionals: true,
  options: {
    customer: { type: "string", default: "cus_1001" },
    model: { type: "string", default: process.env.OPENAI_MODEL ?? "gpt-4o-mini" },
    "via-server": { type: "boolean", default: false },
    "show-brains": { type: "boolean", default: false },
  },
})

// --via-server: the Memoryx server's chat model (MEMORYX_MODEL_TOKEN: a personal full-access key).
const model = values["via-server"]
  ? new ChatOpenAI({ model: "server", apiKey: process.env.MEMORYX_MODEL_TOKEN, configuration: { baseURL: `${MEMORYX_URL}/api/v1/llm` } })
  : new ChatOpenAI({ model: values.model })
const bot = buildSupportBot(new Memoryx(), values.customer!, new Backend(values.customer!), model)
const config = { configurable: { thread_id: randomUUID() } }

async function ask(text: string) {
  const result = await bot.invoke({ messages: [new HumanMessage(text)] }, config)
  if (values["show-brains"]) console.log(`--- SOPs ---\n${result.sops}\n--- customer memory ---\n${result.customerMemory}\n---`)
  console.log(textOf(result.messages.at(-1)!))
}

if (positionals.length) {
  await ask(positionals.join(" "))
} else {
  const rl = createInterface({ input: process.stdin, output: process.stdout })
  for (;;) {
    const text = (await rl.question("customer> ")).trim()
    if (!text || text === "exit" || text === "quit") break
    await ask(text)
  }
  rl.close()
}
