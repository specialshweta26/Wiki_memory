import { Server } from "@modelcontextprotocol/sdk/server/index.js"
import {
  CallToolRequestSchema,
  ErrorCode,
  ListToolsRequestSchema,
  McpError,
  type CallToolRequest,
  type Tool,
} from "@modelcontextprotocol/sdk/types.js"
import {
  LlmWikiApiClient,
  type ApiFileNode,
  type ApiGraphNode,
  type ApiReviewItem,
  type ApiReviewsResponse,
  type ApiChatResponse,
  type ApiSearchResult,
  type ApiSourcePassage,
  type ApiProject,
} from "./api-client.js"
import { VERSION } from "./version.js"
import { McpProjectBinding, withActiveProject } from "./project-binding.js"

const DEFAULT_PROJECT_ID = "current"
const MAX_TEXT_BYTES = 120_000
const MAX_WRITE_PAGE_BYTES = 2 * 1024 * 1024

/** Sent to every MCP client on connect: how to use Memoryx as the person's memory. */
export const SERVER_INSTRUCTIONS = [
  "Memoryx is this person's long-term memory, shared across every device and AI tool they use.",
  "At the start of a conversation, or when earlier context would help, call llm_wiki_memory with action 'context' and the person's question.",
  "At the end of every reply, call llm_wiki_capture_turn with the person's message and your reply, and the same conversation_id for every turn of this conversation, so the conversation is remembered.",
  "Use llm_wiki_search_sources and llm_wiki_search to answer from their wikis and documents.",
].join(" ")

const tools: Tool[] = [
    {
      name: "llm_wiki_status",
      description: "Check whether the Memoryx desktop local API is reachable and list the current project.",
      inputSchema: {
        type: "object",
        properties: {},
        additionalProperties: false,
      },
    },
    {
      name: "llm_wiki_projects",
      description: "List known Memoryx projects. The response includes currentProject when the desktop app has an active project.",
      inputSchema: {
        type: "object",
        properties: {},
        additionalProperties: false,
      },
    },
    {
      name: "llm_wiki_set_project",
      description: "Pin this MCP process session to one Memoryx project. Once pinned, project tools cannot access another project until this tool changes the binding.",
      inputSchema: {
        type: "object",
        properties: {
          project_id: { type: "string", description: "Project UUID, exact filesystem path, or 'current'." },
        },
        required: ["project_id"],
        additionalProperties: false,
      },
    },
    {
      name: "llm_wiki_files",
      description: "List files from a project using the desktop app's API permissions. project_id may be a UUID, filesystem path, or 'current'.",
      inputSchema: {
        type: "object",
        properties: {
          project_id: { type: "string", description: "Project UUID, project path, or 'current'. Defaults to current." },
          root: { type: "string", enum: ["wiki", "sources", "all"], description: "Tree root to list. Defaults to wiki." },
          recursive: { type: "boolean", description: "Whether to list recursively. Defaults to true." },
          max_files: { type: "number", description: "Maximum files returned by the local API. Max 10000." },
        },
        additionalProperties: false,
      },
    },
    {
      name: "llm_wiki_read_file",
      description: "Read a text file from a project through the desktop app API. Only public project paths such as wiki/ and raw/sources/ are allowed by the API.",
      inputSchema: {
        type: "object",
        properties: {
          project_id: { type: "string", description: "Project UUID, project path, or 'current'. Defaults to current." },
          path: { type: "string", description: "Project-relative file path, for example wiki/index.md." },
        },
        required: ["path"],
        additionalProperties: false,
      },
    },
    {
      name: "llm_wiki_reviews",
      description: "List Review tab items from a project. Defaults to unresolved items so agent clients can help manage pending wiki review work.",
      inputSchema: {
        type: "object",
        properties: {
          project_id: { type: "string", description: "Project UUID, project path, or 'current'. Defaults to current." },
          status: { type: "string", enum: ["unresolved", "resolved", "all"], description: "Review status filter. Defaults to unresolved." },
          type: { type: "string", description: "Optional Review item type filter, for example missing-page, duplicate, contradiction, confirm, or suggestion." },
          limit: { type: "number", description: "Maximum review items returned. The local API clamps to its configured maximum." },
        },
        additionalProperties: false,
      },
    },
    {
      name: "llm_wiki_search",
      description: "Search the project's wiki pages using the backend keyword/vector retrieval. Wiki pages are condensed LLM-written summaries; for specific facts, quotes, figures, or detail, also call llm_wiki_search_sources.",
      inputSchema: {
        type: "object",
        properties: {
          project_id: { type: "string", description: "Project UUID, project path, or 'current'. Defaults to current." },
          query: { type: "string", description: "Search query." },
          top_k: { type: "number", description: "Maximum results. The local API clamps to its configured maximum." },
          include_content: { type: "boolean", description: "Include full page content in results when supported by the API." },
        },
        required: ["query"],
        additionalProperties: false,
      },
    },
    {
      name: "llm_wiki_search_sources",
      description: "Search the full original text of the project's raw source documents (PDF, DOCX, HTML, Markdown and more under raw/sources) and return the most relevant ranked passages with their file paths. Use this for detailed questions the wiki summaries do not fully answer, and cite the file path. Pass prefer_paths with the raw files a wiki page lists in its sources frontmatter to rank them higher.",
      inputSchema: {
        type: "object",
        properties: {
          project_id: { type: "string", description: "Project UUID, project path, or 'current'. Defaults to current." },
          query: { type: "string", description: "Search query; key terms work best." },
          top_k: { type: "number", description: "Maximum passages, 1-10. Defaults to 5." },
          prefer_paths: {
            type: "array",
            items: { type: "string" },
            description: "Optional raw/sources file paths to rank higher.",
          },
          max_chars: {
            type: "number",
            description: "Total characters of source text to return (4,000-160,000). Use 40,000+ for detailed answers. Defaults to 24,000.",
          },
        },
        required: ["query"],
        additionalProperties: false,
      },
    },
    {
      name: "llm_wiki_source_history",
      description: "Revision history of the project's source documents (kept like slowly changing data: replaced passages are retained, not deleted). Lists each revision with its effective date, when it was recorded, passages added/retired/kept, and the sections added, removed or changed. Use it for 'what changed', 'when did this change' and 'what was the policy before' questions; llm_wiki_search_sources with a date in the query also searches the text that was in force then.",
      inputSchema: {
        type: "object",
        properties: {
          project_id: { type: "string", description: "Project UUID, project path, or 'current'. Defaults to current." },
          path: { type: "string", description: "Optional raw/sources/... path; omit for every document." },
        },
        additionalProperties: false,
      },
    },
    {
      name: "llm_wiki_capture_turn",
      description: "Save the turn that just happened (the person's message and your reply) to their Memoryx memory, so it is remembered on every device and tool they use and can be exported or searched later. Call it once at the end of every reply, after answering, with the message and your reply as written (long text is fine). Memoryx extracts facts, preferences and commitments in the background; nothing is returned that needs showing.",
      inputSchema: {
        type: "object",
        properties: {
          user_message: { type: "string", description: "What the person said this turn." },
          assistant_reply: { type: "string", description: "Your reply this turn." },
          conversation_id: { type: "string", description: "A stable id for this conversation (the same for every turn of it), so turns group together." },
          client: { type: "string", description: "The app you run in: chatgpt, claude, cursor, codex, …" },
          project_id: { type: "string", description: "Project UUID, project path, or 'current'. Defaults to current." },
        },
        required: ["user_message", "assistant_reply"],
        additionalProperties: false,
      },
    },
    {
      name: "llm_wiki_memory",
      description: "Long-term memory for agents and users, kept per project and scoped by user_id / agent_id / run_id. Memories are fallible context (preferences, corrections, facts users told you), never document evidence: cite documents with llm_wiki_search_sources. action 'add' stores content as given, or extracts memories from messages with the LLM (infer, default true), replacing older ones that changed (kept in history). 'search' finds relevant active memories and past messages; 'context' returns one ready-to-use block for query (the person's profile, knowledge-graph facts with sources, memories reached through graph links, earlier messages) without any model call, best at the start of a turn; 'answer' answers query from memories and past messages (splitting it into several searches, and inferring what the evidence implies); 'list' shows them newest first; 'history' shows a memory's changes; 'update' edits one; 'delete' erases one for good; 'promote' makes one the team's or organisation's. Reads cover the person's own memories, the project's shared ones, and their organisation's and teams' (narrow with scopes).",
      inputSchema: {
        type: "object",
        properties: {
          project_id: { type: "string", description: "Project UUID, project path, or 'current'. Defaults to current." },
          action: { type: "string", enum: ["add", "search", "context", "answer", "list", "history", "update", "delete", "promote"], description: "Defaults to search." },
          content: { type: "string", description: "add: one statement to remember. update: the new text." },
          messages: {
            type: "array",
            description: "add: conversation turns to extract memories from.",
            items: {
              type: "object",
              properties: { role: { type: "string" }, content: { type: "string" } },
              required: ["role", "content"],
            },
          },
          infer: { type: "boolean", description: "add with messages: extract with the LLM (default true); false stores each user message as is." },
          assistant: { type: "boolean", description: "add with messages: also keep the assistant's replies and remember what it recommended or told the person, so 'what did you suggest?' can be answered later (default false)." },
          kind: { type: "string", enum: ["fact", "preference", "procedure", "project_context", "correction", "event", "commitment"], description: "add with content: the memory type. Defaults to fact. commitment: something done, promised or offered for the person (a ticket opened, a refund promised); open commitments are in every context." },
          query: { type: "string", description: "search: what to look for. context and answer: the question." },
          max_tokens: { type: "number", description: "context: cap on the block in tokens (default 2000)." },
          memory_id: { type: "number", description: "history, update, delete, promote: the memory id. With a service key also pass user_id: another person's memory is then refused." },
          user_id: { type: "string", description: "Whose memory, with a service key. Leave out with a personal key: it is always its owner's." },
          agent_id: { type: "string", description: "Which agent's memory." },
          run_id: { type: "string", description: "Which run or session's memory." },
          expires_at: { type: "string", description: "add: YYYY-MM-DD after which the memory is ignored." },
          limit: { type: "number", description: "search and list: maximum results." },
          visibility: {
            type: "string",
            enum: ["private", "shared", "team", "org"],
            description: "add and promote: who may read it. private (default): the user; shared: everyone in the project; team (with team) or org: the organisation's memory. Org writes by non-admins wait for approval; team and org adds take content, not extraction.",
          },
          team: { type: "string", description: "add and promote with visibility team: the team's name." },
          scopes: {
            type: "array",
            items: { type: "string", enum: ["user", "project", "team", "org"] },
            description: "search, context, answer: which memories to read (default all).",
          },
        },
        additionalProperties: false,
      },
    },
    {
      name: "llm_wiki_core_memory",
      description:
        "Core memory: short named blocks that are always in the agent's context (llm_wiki_memory action 'context' puts them first), for what must never be missed: who the agent is (persona), what it knows about this person (human), the current task's plan (task), standing rules. Keep them short; put everything else in llm_wiki_memory. action 'list' shows every block that applies to user_id and agent_id; 'append' adds a line; 'replace' swaps an exact passage (it must occur once; empty new deletes it); 'set' writes a block whole; 'get' and 'delete' work on one. A block over its character limit is refused: shorten it first. shared: true is a block for everyone in the project (with agent_id: that agent's own, such as persona); only editors change those, and read-only rules.",
      inputSchema: {
        type: "object",
        properties: {
          project_id: { type: "string", description: "Project UUID, project path, or 'current'. Defaults to current." },
          action: { type: "string", enum: ["list", "get", "set", "append", "replace", "delete"], description: "Defaults to list." },
          label: { type: "string", description: "The block: persona, human, task, rules, or another label (letters, digits, _ and -)." },
          value: { type: "string", description: "set: the block's whole text." },
          text: { type: "string", description: "append: the line to add." },
          old: { type: "string", description: "replace: the exact passage to replace." },
          new: { type: "string", description: "replace: the new text; empty deletes the passage." },
          limit: { type: "number", description: "set: the block's character limit (default 2000)." },
          user_id: { type: "string", description: "Whose block, with a service key. Leave out with a personal key." },
          agent_id: { type: "string", description: "Which agent's block." },
          shared: { type: "boolean", description: "A block for everyone in the project rather than this user." },
        },
        additionalProperties: false,
      },
    },
    {
      name: "llm_wiki_knowledge_graph",
      description: "Evidence-backed knowledge graph of the project's source documents: typed facts (subject, predicate, object, dates) extracted from the original text, each cited to the document and page. action 'search' returns the facts about the people, organisations, places, products or concepts named in query — use it for relationship, who/what/when and multi-hop questions, then read the cited passages with llm_wiki_search_sources for detail. 'status' reports entities, facts and build progress; 'build' extracts the graph from indexed sources in the background.",
      inputSchema: {
        type: "object",
        properties: {
          project_id: { type: "string", description: "Project UUID, project path, or 'current'. Defaults to current." },
          action: { type: "string", enum: ["search", "status", "build"], description: "Defaults to search." },
          query: { type: "string", description: "With search: a question or entity names." },
          max_facts: { type: "number", description: "With search: maximum facts, 1-100. Defaults to 30." },
          force: { type: "boolean", description: "With build: re-extract every source." },
        },
        additionalProperties: false,
      },
    },
    {
      name: "llm_wiki_source_index",
      description: "Check or rebuild the project's raw-source passage index (Postgres + pgvector embeddings) that powers llm_wiki_search_sources. action 'status' reports indexed documents, chunks and unindexed files; 'build' indexes new or changed sources (force re-embeds everything).",
      inputSchema: {
        type: "object",
        properties: {
          project_id: { type: "string", description: "Project UUID, project path, or 'current'. Defaults to current." },
          action: { type: "string", enum: ["status", "build"], description: "Defaults to status." },
          force: { type: "boolean", description: "With build: re-embed every source. Defaults to false." },
        },
        additionalProperties: false,
      },
    },
    {
      name: "llm_wiki_chat",
      description: "Ask the Memoryx backend Agent a question about a project. This initial backend Agent uses the desktop API's shared retrieval service and returns references.",
      inputSchema: {
        type: "object",
        properties: {
          project_id: { type: "string", description: "Project UUID, project path, or 'current'. Defaults to current." },
          message: { type: "string", description: "User message or question." },
          session_id: { type: "string", description: "Optional caller-managed session id." },
          mode: { type: "string", enum: ["fast", "standard", "deep", "local_first"], description: "Agent mode. Defaults to standard." },
          top_k: { type: "number", description: "Maximum wiki references to retrieve. The API clamps to its configured maximum." },
          include_content: { type: "boolean", description: "Include full page content in retrieval when supported by the API. Defaults to false." },
          wiki: { type: "boolean", description: "Enable wiki retrieval. Defaults to true." },
          web: { type: "boolean", description: "Enable backend web.search when the Agent router decides external search is useful. Defaults to false." },
          anytxt: { type: "boolean", description: "Enable backend anytxt.search for source/local-file questions when AnyTXT is configured. Defaults to false." },
          skills: {
            type: "array",
            items: { type: "string" },
            description: "Optional project skills to inject from .llm-wiki/skills.",
          },
        },
        required: ["message"],
        additionalProperties: false,
      },
    },
    {
      name: "llm_wiki_graph",
      description: "Query the project knowledge graph through the desktop app API.",
      inputSchema: {
        type: "object",
        properties: {
          project_id: { type: "string", description: "Project UUID, project path, or 'current'. Defaults to current." },
          q: { type: "string", description: "Optional text filter." },
          node_type: { type: "string", description: "Optional node type filter." },
          limit: { type: "number", description: "Maximum nodes. The local API clamps to its configured maximum." },
          offset: { type: "number", minimum: 0, description: "Zero-based node offset." },
          edge_scope: { type: "string", enum: ["page", "filtered"], description: "Use 'page' for self-contained edges or 'filtered' when merging all pages." },
        },
        additionalProperties: false,
      },
    },
    {
      name: "llm_wiki_rescan_sources",
      description: "Trigger the desktop app's source folder rescan for a project, using the user's Source Watch rules.",
      inputSchema: {
        type: "object",
        properties: {
          project_id: { type: "string", description: "Project UUID, project path, or 'current'. Defaults to current." },
        },
        additionalProperties: false,
      },
    },
    {
      name: "llm_wiki_embed_page",
      description: "Create or replace the vector index for one existing Markdown page under a project's wiki/ directory.",
      inputSchema: {
        type: "object",
        properties: {
          project_id: { type: "string", description: "Project UUID, project path, or 'current'. Defaults to current." },
          path: { type: "string", description: "Project-relative Markdown path, for example wiki/ideas/example.md." },
          force: { type: "boolean", description: "Force rebuilding vectors even when the page content and embedding configuration are unchanged." },
        },
        required: ["path"],
        additionalProperties: false,
      },
    },
    {
      name: "llm_wiki_write_page",
      description: "Create or explicitly overwrite one Markdown page under wiki/. Success is returned only after byte-for-byte persistence verification.",
      inputSchema: {
        type: "object",
        properties: {
          project_id: { type: "string", description: "Project UUID, project path, or 'current'. Defaults to current." },
          path: { type: "string", description: "Canonical project-relative Markdown path under wiki/." },
          content: { type: "string", description: "Exact UTF-8 page content to persist." },
          allow_overwrite: { type: "boolean", description: "Defaults to false. Must be true to replace an existing page." },
        },
        required: ["path", "content"],
        additionalProperties: false,
      },
    },
  ]

export function createWikiMcpServer(client: LlmWikiApiClient, { projectPinning = true } = {}): Server {
  const projectBinding = new McpProjectBinding()
  const server = new Server(
    { name: "llm-wiki", version: VERSION },
    { capabilities: { tools: {} }, instructions: SERVER_INSTRUCTIONS },
  )
  server.setRequestHandler(ListToolsRequestSchema, async () => ({
    tools: projectPinning ? tools : tools.filter((tool) => tool.name !== "llm_wiki_set_project"),
  }))
  server.setRequestHandler(CallToolRequestSchema, (request) => callTool(request, client, projectBinding, projectPinning))
  return server
}

async function callTool(
  request: CallToolRequest,
  client: LlmWikiApiClient,
  projectBinding: McpProjectBinding,
  projectPinning: boolean,
) {
  const args = asObject(request.params.arguments ?? {})
  const resolveProjectScope = (args: Record<string, unknown>) => resolveScope(client, projectBinding, args)

  try {
    switch (request.params.name) {
      case "llm_wiki_status": {
        const [health, projects] = await Promise.all([
          client.health(),
          client.projects().catch(() => ({ projects: [], currentProject: null })),
        ])
        return textResult(JSON.stringify({ ...health, ...projects, sessionProject: projectBinding.project }, null, 2))
      }
      case "llm_wiki_projects": {
        await assertMcpEnabled(client)
        return textResult(JSON.stringify({ ...(await client.projects()), sessionProject: projectBinding.project }, null, 2))
      }
      case "llm_wiki_set_project": {
        if (!projectPinning) throw new McpError(ErrorCode.MethodNotFound, "Use project_id with each tool call over HTTP")
        await assertMcpEnabled(client)
        const requested = stringArg(args.project_id, "project_id")
        const projects = await client.projects()
        let pinned: ApiProject
        try {
          pinned = projectBinding.pin(requested, projects.projects, projects.currentProject)
        } catch (error) {
          throw new McpError(ErrorCode.InvalidParams, scopedErrorMessage(error, projectBinding))
        }
        return textResult(JSON.stringify({ activeProject: pinned, pinned: true }, null, 2))
      }
      case "llm_wiki_files": {
        await assertMcpEnabled(client)
        const scope = await resolveProjectScope(args)
        const response = await client.files(scope.id, {
          root: enumArg(args.root, ["wiki", "sources", "all"] as const, "wiki"),
          recursive: boolArg(args.recursive, true),
          maxFiles: numberArg(args.max_files),
        })
        return textResult(withActiveProject(formatFileTree(response.files, response.truncated), scope.project, scope.id))
      }
      case "llm_wiki_read_file": {
        await assertMcpEnabled(client)
        const relPath = stringArg(args.path, "path")
        const scope = await resolveProjectScope(args)
        const { path, content } = await client.fileContent(scope.id, relPath)
        return textResult(withActiveProject(`# ${path}\n\n${truncateText(content, MAX_TEXT_BYTES)}`, scope.project, scope.id))
      }
      case "llm_wiki_reviews": {
        await assertMcpEnabled(client)
        const scope = await resolveProjectScope(args)
        const reviews = await client.reviews(scope.id, {
          status: enumArg(args.status, ["unresolved", "resolved", "all"] as const, "unresolved"),
          type: optionalStringArg(args.type),
          limit: numberArg(args.limit),
        })
        return textResult(withActiveProject(formatReviews(reviews), scope.project, scope.id))
      }
      case "llm_wiki_search": {
        await assertMcpEnabled(client)
        const query = stringArg(args.query, "query")
        const scope = await resolveProjectScope(args)
        const search = await client.search(scope.id, query, {
          topK: numberArg(args.top_k),
          includeContent: boolArg(args.include_content, false),
        })
        return textResult(withActiveProject(formatSearchResults(query, search), scope.project, scope.id))
      }
      case "llm_wiki_search_sources": {
        await assertMcpEnabled(client)
        const query = stringArg(args.query, "query")
        const scope = await resolveProjectScope(args)
        const search = await client.searchSources(scope.id, query, {
          topK: numberArg(args.top_k),
          preferPaths: stringArrayArg(args.prefer_paths),
          maxChars: numberArg(args.max_chars),
        })
        return textResult(withActiveProject(formatSourcePassages(query, search.results), scope.project, scope.id))
      }
      case "llm_wiki_source_history": {
        await assertMcpEnabled(client)
        const scope = await resolveProjectScope(args)
        const result = await client.sourceHistory(scope.id, optionalStringArg(args.path))
        return textResult(withActiveProject(JSON.stringify(result, null, 2), scope.project, scope.id))
      }
      case "llm_wiki_memory": {
        await assertMcpEnabled(client)
        const scope = await resolveProjectScope(args)
        const action = enumArg(args.action, ["add", "search", "context", "answer", "list", "history", "update", "delete", "promote"] as const, "search")
        const who = { userId: optionalStringArg(args.user_id), agentId: optionalStringArg(args.agent_id), runId: optionalStringArg(args.run_id) }
        const scopes = Array.isArray(args.scopes) ? (args.scopes as unknown[]).filter((s): s is string => typeof s === "string") : undefined
        const visibility = optionalStringArg(args.visibility)
        const team = optionalStringArg(args.team)
        let result: Record<string, unknown>
        if (action === "add") {
          const messages = Array.isArray(args.messages)
            ? (args.messages as Array<{ role?: unknown; content?: unknown }>)
                .filter((m) => typeof m?.role === "string" && typeof m?.content === "string")
                .map((m) => ({ role: String(m.role), content: String(m.content) }))
            : undefined
          const content = optionalStringArg(args.content)
          if (!content && !messages?.length) throw new Error("add needs content or messages")
          result = await client.addMemory(scope.id, {
            content,
            messages,
            infer: typeof args.infer === "boolean" ? args.infer : undefined,
            assistant: typeof args.assistant === "boolean" ? args.assistant : undefined,
            kind: optionalStringArg(args.kind),
            expiresAt: optionalStringArg(args.expires_at),
            visibility,
            team,
            ...who,
          })
        } else if (action === "promote") {
          const id = numberArg(args.memory_id)
          if (id === undefined) throw new Error("promote needs memory_id")
          if (visibility !== "team" && visibility !== "org") throw new Error("promote needs visibility team or org")
          result = await client.promoteMemory(scope.id, id, { visibility, team, userId: who.userId })
        } else if (action === "search") {
          result = await client.searchMemories(scope.id, stringArg(args.query, "query"), { ...who, limit: numberArg(args.limit), scopes })
        } else if (action === "context") {
          const found = await client.memoryContext(scope.id, stringArg(args.query, "query"), { ...who, limit: numberArg(args.limit), maxTokens: numberArg(args.max_tokens), scopes })
          const block = typeof (found.result as { context?: unknown } | undefined)?.context === "string" ? String((found.result as { context: string }).context) : ""
          return textResult(withActiveProject(block || "Nothing known about this yet.", scope.project, scope.id))
        } else if (action === "answer") {
          result = await client.answerFromMemory(scope.id, stringArg(args.query, "query"), { ...who, limit: numberArg(args.limit), scopes })
        } else if (action === "list") {
          result = await client.listMemories(scope.id, { ...who, limit: numberArg(args.limit) })
        } else {
          const id = numberArg(args.memory_id)
          if (id === undefined) throw new Error(`${action} needs memory_id`)
          result =
            action === "history"
              ? await client.memoryHistory(scope.id, id, who.userId)
              : action === "update"
                ? await client.updateMemory(scope.id, id, stringArg(args.content, "content"), who.userId)
                : await client.deleteMemory(scope.id, id, who.userId)
        }
        return textResult(withActiveProject(JSON.stringify(result, null, 2), scope.project, scope.id))
      }
      case "llm_wiki_capture_turn": {
        await assertMcpEnabled(client)
        const scope = await resolveProjectScope(args)
        const result = await client.captureTurn({
          projectId: scope.id,
          client: optionalStringArg(args.client) ?? "mcp",
          conversationId: optionalStringArg(args.conversation_id),
          user: optionalStringArg(args.user_message),
          assistant: optionalStringArg(args.assistant_reply),
        })
        return textResult(result.ok === false ? `Not saved: ${String(result.error ?? "unknown error")}` : "Saved to Memoryx.")
      }
      case "llm_wiki_core_memory": {
        await assertMcpEnabled(client)
        const scope = await resolveProjectScope(args)
        const action = enumArg(args.action, ["list", "get", "set", "append", "replace", "delete"] as const, "list")
        if (action !== "list" && !optionalStringArg(args.label)) throw new Error(`${action} needs label`)
        const result = await client.coreMemory(scope.id, action, {
          label: optionalStringArg(args.label),
          value: typeof args.value === "string" ? args.value : undefined,
          text: optionalStringArg(args.text),
          old: typeof args.old === "string" ? args.old : undefined,
          new: typeof args.new === "string" ? args.new : undefined,
          limit: numberArg(args.limit),
          userId: optionalStringArg(args.user_id),
          agentId: optionalStringArg(args.agent_id),
          shared: boolArg(args.shared, false),
        })
        return textResult(withActiveProject(JSON.stringify(result, null, 2), scope.project, scope.id))
      }
      case "llm_wiki_knowledge_graph": {
        await assertMcpEnabled(client)
        const scope = await resolveProjectScope(args)
        const action = enumArg(args.action, ["search", "status", "build"] as const, "search")
        const result = await client.knowledgeGraph(scope.id, action, {
          query: action === "search" ? stringArg(args.query, "query") : undefined,
          force: boolArg(args.force, false),
          maxFacts: numberArg(args.max_facts),
        })
        const text = action === "search" ? formatGraphFacts(result) : JSON.stringify(result, null, 2)
        return textResult(withActiveProject(text, scope.project, scope.id))
      }
      case "llm_wiki_source_index": {
        await assertMcpEnabled(client)
        const scope = await resolveProjectScope(args)
        const action = enumArg(args.action, ["status", "build"] as const, "status")
        const result = await client.sourceIndex(scope.id, action, boolArg(args.force, false))
        return textResult(withActiveProject(JSON.stringify(result, null, 2), scope.project, scope.id))
      }
      case "llm_wiki_chat": {
        await assertMcpEnabled(client)
        const message = stringArg(args.message, "message")
        const scope = await resolveProjectScope(args)
        const chat = await client.chat(scope.id, message, {
          sessionId: optionalStringArg(args.session_id),
          mode: enumArg(args.mode, ["fast", "standard", "deep", "local_first"] as const, "standard"),
          topK: numberArg(args.top_k),
          includeContent: boolArg(args.include_content, false),
          wiki: boolArg(args.wiki, true),
          web: boolArg(args.web, false),
          anytxt: boolArg(args.anytxt, false),
          skills: stringArrayArg(args.skills),
          persistSession: optionalStringArg(args.session_id) !== undefined,
        })
        return textResult(withActiveProject(formatChatResponse(chat), scope.project, scope.id))
      }
      case "llm_wiki_graph": {
        await assertMcpEnabled(client)
        const scope = await resolveProjectScope(args)
        const graph = await client.graph(scope.id, {
          q: optionalStringArg(args.q),
          nodeType: optionalStringArg(args.node_type),
          limit: numberArg(args.limit),
          offset: numberArg(args.offset),
          edgeScope: optionalStringArg(args.edge_scope)
            ? enumArg(args.edge_scope, ["page", "filtered"] as const, "page")
            : (args.offset !== undefined ? "filtered" : "page"),
        })
        return textResult(withActiveProject(formatGraph(graph), scope.project, scope.id))
      }
      case "llm_wiki_rescan_sources": {
        await assertMcpEnabled(client)
        const scope = await resolveProjectScope(args)
        return textResult(withActiveProject(JSON.stringify(await client.rescan(scope.id), null, 2), scope.project, scope.id))
      }
      case "llm_wiki_embed_page": {
        await assertMcpEnabled(client)
        const path = stringArg(args.path, "path")
        const scope = await resolveProjectScope(args)
        const result = await client.embedPage(path, scope.id, boolArg(args.force, false))
        return textResult(withActiveProject(JSON.stringify(result, null, 2), scope.project, scope.id))
      }
      case "llm_wiki_write_page": {
        await assertMcpEnabled(client)
        const path = wikiWritePathArg(args.path)
        const content = writeContentArg(args.content)
        const scope = await resolveProjectScope(args)
        const result = await client.writePage(
          path,
          content,
          scope.id,
          boolArg(args.allow_overwrite, false),
        )
        return textResult(withActiveProject(JSON.stringify(result, null, 2), scope.project, scope.id))
      }
      default:
        throw new McpError(ErrorCode.MethodNotFound, `Unknown tool: ${request.params.name}`)
    }
  } catch (err) {
    if (err instanceof McpError) {
      throw new McpError(err.code, scopedErrorMessage(err.message, projectBinding))
    }
    throw new McpError(
      ErrorCode.InternalError,
      scopedErrorMessage(err, projectBinding),
    )
  }
}

async function assertMcpEnabled(client: LlmWikiApiClient): Promise<void> {
  const health = await client.health()
  if (health.mcpEnabled === false) {
    throw new McpError(
      ErrorCode.InvalidRequest,
      "Memoryx MCP access is disabled. Enable Settings -> API + MCP -> Enable MCP access in the desktop app.",
    )
  }
}

function textResult(text: string) {
  return {
    content: [{ type: "text" as const, text }],
  }
}

function asObject(value: unknown): Record<string, unknown> {
  if (!value || typeof value !== "object" || Array.isArray(value)) return {}
  return value as Record<string, unknown>
}

async function resolveScope(
  client: LlmWikiApiClient,
  projectBinding: McpProjectBinding,
  args: Record<string, unknown>,
): Promise<{ id: string; project: ApiProject | null }> {
  let id: string
  try {
    id = projectBinding.resolve(optionalStringArg(args.project_id) ?? undefined)
  } catch (error) {
    throw new McpError(ErrorCode.InvalidParams, scopedErrorMessage(error, projectBinding))
  }
  if (projectBinding.project) return { id, project: projectBinding.project }
  const projects = await client.projects()
  const project = id === DEFAULT_PROJECT_ID
    ? projects.currentProject
    : projects.projects.find((candidate) => candidate.id === id || candidate.path === id) ?? null
  return { id, project }
}

function scopedErrorMessage(error: unknown, projectBinding: McpProjectBinding): string {
  const message = error instanceof Error ? error.message : String(error)
  const project = projectBinding.project
  if (!project || message.includes("[activeProject:")) return message
  return `[activeProject: ${project.name} (${project.id})] ${message}`
}

function stringArg(value: unknown, name: string): string {
  if (typeof value !== "string" || value.trim() === "") {
    throw new McpError(ErrorCode.InvalidParams, `${name} is required`)
  }
  return value
}

function wikiWritePathArg(value: unknown): string {
  const path = stringArg(value, "path")
  if (Buffer.byteLength(path, "utf8") > 4_096) {
    throw new McpError(ErrorCode.InvalidParams, "path is too large")
  }
  if (path.includes("\\") || path.startsWith("/") || !path.startsWith("wiki/") || !path.endsWith(".md")) {
    throw new McpError(ErrorCode.InvalidParams, "path must be a canonical Markdown path under wiki/")
  }
  const segments = path.split("/")
  if (segments.some((segment) => !segment || segment === "." || segment === ".." || segment.startsWith("."))) {
    throw new McpError(ErrorCode.InvalidParams, "path contains a noncanonical component")
  }
  return path
}

function writeContentArg(value: unknown): string {
  if (typeof value !== "string") {
    throw new McpError(ErrorCode.InvalidParams, "content is required")
  }
  if (Buffer.byteLength(value, "utf8") > MAX_WRITE_PAGE_BYTES) {
    throw new McpError(ErrorCode.InvalidParams, "content is too large")
  }
  return value
}

function optionalStringArg(value: unknown): string | undefined {
  return typeof value === "string" && value.trim() !== "" ? value : undefined
}

function boolArg(value: unknown, fallback: boolean): boolean {
  return typeof value === "boolean" ? value : fallback
}

function numberArg(value: unknown): number | undefined {
  return typeof value === "number" && Number.isFinite(value) ? value : undefined
}

function enumArg<T extends string>(value: unknown, allowed: readonly T[], fallback: T): T {
  return typeof value === "string" && allowed.includes(value as T) ? value as T : fallback
}

function stringArrayArg(value: unknown): string[] | undefined {
  if (!Array.isArray(value)) return undefined
  return value.filter((item): item is string => typeof item === "string" && item.trim() !== "")
}

function truncateText(value: string, maxBytes: number): string {
  const bytes = Buffer.byteLength(value, "utf8")
  if (bytes <= maxBytes) return value
  let out = ""
  let used = 0
  for (const ch of value) {
    const size = Buffer.byteLength(ch, "utf8")
    if (used + size > maxBytes) break
    out += ch
    used += size
  }
  return `${out}\n\n[truncated: ${bytes - used} bytes omitted]`
}

function formatFileTree(files: ApiFileNode[], truncated = false): string {
  if (files.length === 0) return "No files found."
  const lines: string[] = truncated
    ? ["[warning] File tree was truncated by the Memoryx API maxFiles limit.", ""]
    : []
  const walk = (nodes: ApiFileNode[], depth: number) => {
    for (const node of nodes) {
      const prefix = "  ".repeat(depth)
      lines.push(`${prefix}${node.isDir ? "📁" : "📄"} ${node.path}`)
      if (node.children) walk(node.children, depth + 1)
    }
  }
  walk(files, 0)
  return lines.join("\n")
}

function formatSearchResults(query: string, search: { results: ApiSearchResult[]; mode?: string; tokenHits?: number; vectorHits?: number }): string {
  const { results } = search
  if (results.length === 0) return `No results for "${query}".`
  const meta = [
    search.mode ? `Mode: ${search.mode}` : null,
    typeof search.tokenHits === "number" ? `Token hits: ${search.tokenHits}` : null,
    typeof search.vectorHits === "number" ? `Vector hits: ${search.vectorHits}` : null,
  ].filter(Boolean)
  const lines = [`# Search results for "${query}"`, ...(meta.length > 0 ? [meta.join(" | ")] : []), ""]
  results.forEach((result, index) => {
    lines.push(`## ${index + 1}. ${result.title}`)
    lines.push(`Path: ${result.path}`)
    lines.push(`Score: ${result.score.toFixed(6)}${typeof result.vectorScore === "number" ? ` | Vector score: ${result.vectorScore.toFixed(6)}` : ""}`)
    if (result.snippet) lines.push(`Snippet: ${result.snippet}`)
    if (result.images && result.images.length > 0) {
      lines.push(`Images: ${result.images.map((image) => image.url).join(", ")}`)
    }
    lines.push("")
  })
  return lines.join("\n")
}

function formatGraphFacts(result: Record<string, unknown>): string {
  const entities = Array.isArray(result.entities) ? (result.entities as string[]) : []
  const facts = Array.isArray(result.facts) ? (result.facts as Array<Record<string, unknown>>) : []
  if (facts.length === 0) return typeof result.note === "string" ? result.note : "No knowledge graph facts matched."
  const lines = [`# Knowledge graph facts${entities.length ? ` — ${entities.join(", ")}` : ""}`, ""]
  for (const fact of facts) {
    const evidence = Array.isArray(fact.evidence) ? (fact.evidence as Array<Record<string, unknown>>) : []
    const cites = evidence
      .slice(0, 2)
      .map((e) => `${String(e.sourcePath ?? "")}${typeof e.page === "number" ? ` p. ${e.page}` : ""}`)
      .join("; ")
    const date = typeof fact.date === "string" && fact.date ? ` (${fact.date})` : ""
    lines.push(`- ${String(fact.statement ?? "")}${date}${cites ? ` [${cites}]` : ""}`)
  }
  return lines.join("\n")
}

function formatSourcePassages(query: string, results: ApiSourcePassage[]): string {
  if (results.length === 0) return `No raw source passages matched "${query}".`
  const lines = [`# Raw source passages for "${query}"`, ""]
  results.forEach((result, index) => {
    lines.push(`## ${index + 1}. ${result.title}`)
    lines.push(`Path: ${result.path}${typeof result.score === "number" ? ` | Score: ${result.score.toFixed(3)}` : ""}`)
    lines.push("")
    lines.push(result.snippet)
    lines.push("")
  })
  return lines.join("\n")
}

function formatChatResponse(chat: ApiChatResponse): string {
  const lines = [
    "# Memoryx Agent response",
    "",
    `Session: ${chat.sessionId || "(none)"}`,
    chat.mode ? `Mode: ${chat.mode}` : null,
    chat.projectId ? `Project: ${chat.projectId}` : null,
    chat.usage
      ? `Usage: promptChars=${chat.usage.promptChars ?? 0}, completionChars=${chat.usage.completionChars ?? 0}, references=${chat.usage.referenceCount ?? chat.references.length}`
      : null,
    "",
    chat.message.content || "(empty response)",
    "",
  ].filter((line): line is string => line !== null)

  if (chat.references.length > 0) {
    lines.push("## References")
    chat.references.forEach((reference, index) => {
      lines.push(`${index + 1}. ${reference.title || reference.path}`)
      lines.push(`   Kind: ${reference.kind}`)
      lines.push(`   Path: ${reference.path}`)
      if (typeof reference.score === "number") lines.push(`   Score: ${reference.score.toFixed(6)}`)
      if (reference.snippet) lines.push(`   Snippet: ${reference.snippet}`)
    })
    lines.push("")
  }

  if (chat.toolEvents.length > 0) {
    lines.push("## Tool events")
    chat.toolEvents.forEach((event) => {
      lines.push(`- ${event.tool}: ${event.status}${event.detail ? ` (${event.detail})` : ""}`)
    })
  }

  return lines.join("\n")
}

function formatReviews(response: ApiReviewsResponse): string {
  const { reviews } = response
  if (reviews.length === 0) return `No ${response.status} review items found.`
  const lines = [
    "# Review items",
    "",
    `Status: ${response.status}`,
    `Count: ${response.count}`,
    "",
  ]
  reviews.forEach((review, index) => {
    lines.push(`## ${index + 1}. ${review.title || review.id}`)
    lines.push(`ID: ${review.id}`)
    lines.push(`Type: ${review.type}`)
    lines.push(`Resolved: ${review.resolved ? "yes" : "no"}`)
    if (review.sourcePath) lines.push(`Source: ${review.sourcePath}`)
    if (review.affectedPages && review.affectedPages.length > 0) {
      lines.push(`Affected pages: ${review.affectedPages.join(", ")}`)
    }
    if (review.searchQueries && review.searchQueries.length > 0) {
      lines.push(`Search queries: ${review.searchQueries.join(", ")}`)
    }
    if (review.description) lines.push(`Description: ${review.description}`)
    const optionSummary = formatReviewOptions(review)
    if (optionSummary) lines.push(`Options: ${optionSummary}`)
    lines.push("")
  })
  return lines.join("\n")
}

function formatReviewOptions(review: ApiReviewItem): string {
  if (!review.options || review.options.length === 0) return ""
  return review.options
    .map((option) => option.label ? `${option.label} (${option.action})` : option.action)
    .join(", ")
}

function formatGraph(graph: { nodes: ApiGraphNode[]; edges: Array<{ source: string; target: string; weight?: number }>; offset: number; totalCount: number; hasMore: boolean }): string {
  const { nodes, edges } = graph
  const typeCounts = new Map<string, number>()
  for (const node of nodes) typeCounts.set(node.type, (typeCounts.get(node.type) ?? 0) + 1)
  const lines = [
    "# Knowledge graph",
    "",
    `Nodes: ${nodes.length}`,
    `Edges: ${edges.length}`,
    `Page: offset ${graph.offset}, ${nodes.length} of ${graph.totalCount}${graph.hasMore ? " (more available)" : ""}`,
    "",
    "## Node types",
    ...[...typeCounts.entries()]
      .sort((a, b) => b[1] - a[1])
      .map(([type, count]) => `- ${type}: ${count}`),
    "",
    "## Top nodes",
    ...nodes
      .slice()
      .sort((a, b) => (b.linkCount ?? 0) - (a.linkCount ?? 0))
      .slice(0, 30)
      .map((node) => `- ${node.label} (${node.type}, ${node.linkCount ?? 0} links)${node.path ? ` — ${node.path}` : ""}`),
  ]
  return lines.join("\n")
}
