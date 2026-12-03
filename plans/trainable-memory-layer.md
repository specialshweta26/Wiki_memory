# Enterprise knowledge & memory layer — analysis and build plan

Goal: an enterprise-grade layer that sits behind any LLM and gives it
(1) the organisation's knowledge from documents, (2) memory of users,
teams and conversations, and (3) the ability to improve from the
organisation's own data — connected through one temporal knowledge graph,
permission-aware, and benchmarked. Builds on Agilitas-Mind and extends
`plans/agent-memory.md`.

## 1. What SapientPriors discloses

From its public home page (Nov 2026):

- **Shape:** a hosted REST API. "Two calls": send user interactions; before
  each prompt, retrieve personalised context and inject it. Example
  `POST /v1/memory/answer?task=email_drafting` with `user`, `query`, `context`.
- **Model-agnostic:** "OpenAI, Anthropic, Google, or your own" — memory is
  returned as text context, not weights; "no fine-tuning, no vector database
  to operate" for the customer.
- **Benchmarks:** no named suites or published numbers; "our own evaluation
  runs, scored with an LLM-as-judge rubric. Method and prompts available on
  request."
- **Not described:** what "multi-modal" covers, how training works, latency
  beyond "under a second", privacy, data retention, enterprise controls.

It is a per-user memory API. It does not claim document knowledge, a
knowledge graph, permissions or multi-tenant governance — the parts an
enterprise needs most.

## 2. What the field shows

| Area | Finding |
| --- | --- |
| Benchmarks | LoCoMo and LongMemEval dominate; BEAM is newer. Vendor scores conflict: Mem0 self-reports ~92–94, an independent run of Mem0 OSS got 32.4% on LongMemEval; Zep 71.2 on LongMemEval (GPT-4o judge); Letta 74.0 on LoCoMo. Only same-harness comparisons mean anything. |
| Preferences | PrefEval: zero-shot preference following falls below 10% by 10 turns (~3k tokens) for most models. Retrieval plus explicit injection fixes most of it; training improves further. |
| Temporal graphs | Zep/Graphiti: episodes → facts → entities → communities; bi-temporal edges (`valid_at`, `invalid_at`, `created_at`); contradictions invalidate rather than delete; semantic + BM25 + graph search fused with RRF. |
| Graph RAG | Community summaries answer global questions ("main themes") that chunk retrieval cannot; entity-centred retrieval answers multi-hop questions. |
| Parametric memory | LoRA-as-memory is weak at verbatim recall and ties memory to one backbone; backbone-independent approaches (RPMem) are research-stage. |
| Multimodal | Mem-Gallery, MemLens, MemEye (2026): long-context VLMs degrade over long conversations; memory systems lose visual detail when they keep only captions. Keep originals and embeddings. |

## 3. Core idea: one temporal knowledge graph, four layers

Today's Agilitas-Mind graph links wiki pages with bare `[[links]]`; nodes are
summaries and edges carry no facts, so the graph cannot answer detailed
questions. The enterprise graph fixes that by making **every fact an edge
with evidence**:

```
 Access layer     tenant ─ workspace ─ group ─ user          (ACL labels on everything)
                     │
 Memory layer     user/team ── prefers / corrected / asked ──▶ entity
                     │            (episode, provenance, validity)
 Knowledge layer  entity ──[typed relation, valid_at..invalid_at]──▶ entity
                     │                     │
                     │               evidence edges
                     ▼                     ▼
 Source layer     document ── page ── section ── chunk (text, image, table)
```

- **Source layer:** documents → pages → sections → chunks, with embeddings
  and full-text (the pgvector index already built).
- **Knowledge layer:** canonical entities (people, organisations, products,
  projects, places, events, concepts) and typed relations (`owns`,
  `authored`, `depends_on`, `defeated`, `reports_to`…), each with
  bi-temporal validity, confidence, and **evidence edges to the exact chunks
  and pages** that state it.
- **Memory layer:** users and teams, their preferences, corrections, standing
  instructions and conversation episodes, linked to the entities they concern
  ("Gouri asked about the GIP owner", "user prefers page citations").
- **Access layer:** tenants, workspaces, groups and users; every node and edge
  carries ACL labels inherited from its source, so retrieval only ever sees
  what the caller may see.

### Building the graph

1. **Ontology** per tenant: base types plus domain extensions (configurable,
   versioned).
2. **Extraction** per chunk: an LLM extracts entities, relations, dates and
   claims against the ontology, returning character offsets as evidence.
3. **Entity resolution:** name normalisation + embedding similarity + LLM
   adjudication for ambiguous merges ("Chandragupta Maurya" vs "Chandragupta
   II"); canonical ids; merges are reversible.
4. **Temporal consolidation:** new facts that contradict old ones set
   `invalid_at` on the old edge; history is queryable ("as of 2025").
5. **Communities:** Louvain clustering (already used by the app's graph view)
   with LLM community summaries for global questions.
6. **Memory writes** attach to the same entities, so a correction updates both
   the user's memory and proposes a fact fix in Review.

### Retrieval (graph + vector + memory)

1. **Understand the query:** entity linking, intent (fact, relation,
   multi-hop, global, temporal), and follow-up resolution from history.
2. **Graph expansion:** from linked entities, traverse typed edges (k ≤ 2),
   filtered by validity time and the caller's ACL.
3. **Evidence:** collect the chunks behind the traversed facts — this is what
   gives granular, citable detail.
4. **Hybrid passages:** BM25 + vector search over chunks, ACL-filtered.
5. **Memory:** the user's preference card plus relevant memories.
6. **Fuse and rerank** (RRF + cross-encoder), then pack to a token budget
   scaled to the model, with citations to document, section and page.
7. **Global questions** route to community summaries first.

## 4. Enterprise architecture

```
 Clients:  desktop app · web app · MCP (Claude, Copilot, Codex) · REST/SDK · Slack/Teams
                                  │
 API gateway:  SSO (OIDC/SAML), API keys, rate limits, tenant routing
                                  │
 Services (stateless, horizontally scaled)
   query service ── retrieval + memory context (p95 < 300 ms without generation)
   agent service ── tool loop, model gateway (OpenAI · Anthropic · Gemini · vLLM)
   admin service ── tenants, ontology, policies, audit export
                                  │
 Workers (queue-driven): connectors · parsing/OCR · chunk+embed · graph extraction
                         · entity resolution · consolidation · community summaries
                         · training jobs
                                  │
 Data
   PostgreSQL (system of record): graph tables (or Apache AGE), pgvector, tsvector,
                                  row-level security per tenant
   Object storage (S3/GCS/Azure Blob): original files, images, audio
   Queue: Postgres-native (pgmq) to start, Kafka/NATS at scale
   Optional: Neo4j for very large graphs; OpenSearch for very large text indexes
```

Today's Rust code (source index, hybrid search, agent loop, MCP) becomes the
core of the query and agent services; the desktop app becomes one client.

### Enterprise requirements

| Area | Requirement |
| --- | --- |
| Tenancy | `tenant_id` on every row; Postgres row-level security; per-tenant encryption keys in KMS; optional dedicated database per tenant; data residency by region. |
| Identity | SSO via OIDC/SAML (Entra ID, Okta, Google); SCIM user/group provisioning; RBAC roles (admin, curator, member, auditor). |
| Permissions | Document ACLs synced from source systems (SharePoint, Google Drive, Confluence, Jira, Slack); permission-trimmed retrieval at every layer — chunks, facts, entities, memories, community summaries. A fact is visible only if the caller can see at least one of its evidence chunks. |
| Connectors | Incremental sync with deletes and permission changes; webhooks where available; per-source schedules and back-pressure. |
| Governance | Memory consent and per-user controls; retention policies; legal hold; right-to-erasure that propagates through graph, vectors, blobs, caches and backups; PII detection and redaction; admin review of proposed facts. |
| Security | Encryption in transit and at rest; secrets in a vault; prompt-injection defences for ingested content (content is data, never instructions); per-tenant isolation tests in CI; SOC 2 / ISO 27001 controls. |
| Audit | Immutable audit log of reads, writes, admin actions and model calls, exportable to SIEM. |
| Observability | OpenTelemetry traces per query (which facts, chunks and memories were used); quality, latency and cost dashboards; per-tenant usage metering. |
| Reliability | HA Postgres (managed or Patroni), backups with point-in-time recovery, DR runbooks; SLOs: context p95 < 300 ms, ingestion lag < 5 min for incremental sync, 99.9% availability. |
| Model gateway | Per-tenant model policies (allowed providers, regions, zero-retention endpoints), fallback routing, token and cost tracking. |

## 5. "Trainable on your own data" — per tenant, isolated

Training improves the parts around the model, so any model benefits:

1. **Ranking:** fine-tune embeddings and the reranker on the tenant's
   signals — cited, used, corrected, ignored results.
2. **Extraction:** distil the large graph/memory extractor into a small model
   (1–4B, LoRA) trained on the tenant's accepted and corrected extractions;
   cuts write-path cost and matches the tenant's ontology.
3. **Entity resolution:** learn merge/split decisions from curator actions.
4. **Preferences:** mine implicit preference pairs (edits, regenerations,
   acceptances) per user and team.
5. **Parametric adapters (optional):** per-tenant LoRA for self-hosted
   models only.

Rules: no cross-tenant data mixing; train only on user-confirmed or
curator-approved data; model registry with versioned rollouts; every new
model must beat the current one on the tenant's evaluation set.

## 6. Evaluation

- **Public suites, one fixed harness:** LoCoMo, LongMemEval (knowledge
  updates, temporal reasoning, abstention), BEAM; PrefEval/RealPref for
  preferences; Mem-Gallery/MemLens for multimodal; multi-hop QA for the graph.
- **Per-tenant golden sets:** 100–300 questions with expected evidence
  pages, built with curators; run on every release.
- **Metrics:** answer accuracy, evidence recall@k, citation correctness,
  permission-leak tests (must be zero), stale-fact errors, latency p50/p95,
  tokens and cost per query.
- **Publish method:** answer model, judge model, prompts and budgets.

## 7. Roadmap

| Phase | Scope | Estimate |
| --- | --- | --- |
| 0. Foundations | Split the Rust core into query/agent/worker services; tenant model; Postgres schema with RLS; object storage; queue. | 2–3 weeks |
| 1. Knowledge graph v1 | Ontology, chunk-level entity/relation extraction with evidence edges, entity resolution, graph + vector hybrid retrieval with citations, community summaries; desktop app on the new graph. | 5–6 weeks |
| 2. Memory on the graph | `plans/agent-memory.md` phases 1–2 built as the memory layer: preference card, episodes, corrections linked to entities, consent and Review flows, MCP `memory_context` / `memory_ingest`. | 3–4 weeks |
| 3. Enterprise identity & permissions | SSO, SCIM, RBAC, connectors (SharePoint, Drive, Confluence), ACL sync and permission-trimmed retrieval, audit log. | 5–6 weeks |
| 4. Temporal + multimodal | Bi-temporal facts and contradiction handling, "as of" queries, images/tables/audio as first-class chunks with embeddings. | 3–4 weeks |
| 5. Evaluation & observability | Harness, golden sets, CI gates, tracing, dashboards, SLOs. | 2–3 weeks (starts in Phase 1, finishes here) |
| 6. Training loop | Per-tenant ranking, extraction and resolution models; registry; A/B. | 4–6 weeks |
| 7. Hardening & compliance | Encryption with tenant keys, residency, erasure guarantees, DR, SOC 2 controls, pen test. | 4–6 weeks |

Roughly two to three quarters with a team of four to six engineers
(backend/Rust, data/ML, frontend, platform/security).

## 8. Risks

- **Permission leaks** are the highest risk: facts and summaries mix
  sources, so ACL inheritance must be enforced on derived data, and tested.
- **Extraction quality and cost:** graph extraction over every chunk is
  expensive; batch, cache by content hash, distil later.
- **Benchmark honesty:** self-run LLM-judge scores are easy to inflate;
  publish the harness.
- **Feedback loops:** train only on confirmed data.
- **Scope:** build the graph and memory on Postgres first; add specialised
  stores only when measured load requires it.

## Sources

- SapientPriors home page — https://www.sapientpriors.com/
- Mem0, "State of AI Agent Memory 2026" — https://mem0.ai/blog/state-of-ai-agent-memory-2026
- Mem0, "AI Memory Benchmarks: LoCoMo vs. LongMemEval vs. BEAM" — https://mem0.ai/library/agent-memory/ai-memory-benchmarks-in-2026
- Independent benchmark write-up — https://dev.to/everest_an/-i-benchmarked-ai-agent-memory-in-2026-and-the-numbers-tell-a-different-story-than-the-marketing-2ae4
- Zep: A Temporal Knowledge Graph Architecture for Agent Memory — https://arxiv.org/abs/2501.13956
- Graphiti — https://github.com/getzep/graphiti
- PrefEval (ICLR 2025) — https://arxiv.org/abs/2502.09597
- RealPref — https://arxiv.org/html/2603.04191
- RPMem — https://arxiv.org/abs/2609.23466
- Scaling Self-Evolving Agents via Parametric Memory — https://www.alphaxiv.org/abs/2606.04536
- How LoRA Remembers? — https://arxiv.org/pdf/2605.30260
- Mem-Gallery — https://arxiv.org/html/2601.03515
