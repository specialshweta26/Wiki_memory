# Agilitas-Mind as a product for lakhs of users (2026-12-04, plan)

Goal: run the hosted web app as a standard multi-tenant product for 1–10 lakh registered users, with the
reliability, security, cost control and operations that implies. This is the audit of the server as it is today
and a phased plan. Nothing here is built yet.

## 1. Sizing assumptions (to be replaced by real numbers)

| | Assumption | Result |
|---|---|---|
| Registered users | 5 lakh | |
| Daily active | 10% | 50,000 |
| Peak concurrent (open tabs) | 10% of daily active | ~5,000 connections |
| API requests at peak | 1 request / 10 s per open tab, plus long-poll | ~500 req/s, 5,000 idle connections |
| Chats | 10 questions / active user / day, ~6k tokens each | ~3 billion tokens/day: **LLM cost, not servers, dominates** |
| Ingest | 2 documents / active user / week | ~15,000 documents/day through the worker queue |

The LLM line drives the business model: plans and quotas (Phase 2) matter as much as servers.

## 2. What breaks today (audit of the code as of `3654152`)

| # | Finding | Where | Effect at scale |
|---|---|---|---|
| 1 | Blocking HTTP server (`tiny_http`) with a fixed pool of `LLM_WIKI_WORKERS` threads (default **16**); every open tab long-polls `/api/v1/events` for 25 s on one of them | `server/mod.rs` (`start`, `EVENT_WAIT`) | **~16 open tabs saturate an instance**; everyone else waits |
| 2 | One Postgres connection for the whole process (`source_index::connect` caches a single `tokio_postgres::Client`); no pool | `commands/source_index.rs` | All queries of all users serialise on one socket |
| 3 | Transactions (`BEGIN … COMMIT`) run on that shared connection (graph writes, records) | `knowledge_graph::store_extractions`, `store_record_graph` | **Correctness bug:** other users' statements issued meanwhile run inside someone else's transaction and roll back with it |
| 4 | One global `write_lock` for all graph writes | `source_index::write_lock` | One project's ingest blocks every other project's graph writes |
| 5 | Schema DDL run on every call (`ensure_schema` in 48 places, `SCHEMA_SQL` per connection) | `commands/*` | Wasted round trips, lock contention during deploys |
| 6 | In-memory event hub (chat streaming, progress) | `server/events.rs` | Cannot run more than one API instance |
| 7 | Deployment documented as a single VM, single instance | `deploy/gcp/README.md` | No redundancy, no horizontal scale, downtime on deploy |
| 8 | Ingest queue is one global FIFO (`ORDER BY position`) | `server/jobs.rs` | One tenant's 2,000-file import (as happened today) starves all others |
| 9 | No rate limits, no login throttling, no per-user / per-org LLM budgets (usage is only recorded) | `server/mod.rs`, `admin::usage` | Abuse, runaway cost, brute-force on passwords |
| 10 | No guard on bulk actions (folder import of a whole workspace queued 2,032 LLM jobs) | Sources import | Accidental spend |
| 11 | Logs are `eprintln!`; no metrics, traces or error tracking | everywhere | Cannot see or page on problems |
| 12 | UI languages: en, it, ru, zh | `src/i18n` | For an Indian user base: Hindi and other Indian languages missing |

Already in good shape: Argon2 passwords and server-side sessions in Postgres; durable project files in an object
store with a version manifest (`server/storage.rs`); job claiming with `FOR UPDATE SKIP LOCKED`; workers that
heartbeat, resume from checkpoints and honour cancel; per-project access checks; the guarded web fetch.

## 3. Plan

### Phase 0: survive the first thousands of users (2–3 weeks)

1. **Async HTTP server.** Move the API from `tiny_http` threads to `axum` on tokio, keeping the same routes and
   handlers. Replace the 25 s long-poll with Server-Sent Events. Target: 10,000 idle connections and 1,000 req/s
   per instance (fixes 1).
2. **Connection pool and real transactions.** `deadpool-postgres` (pool per instance, sized to Postgres limits,
   PgBouncer in front). Every transaction takes its own pooled connection (fixes 2 and 3). Replace the global
   `write_lock` with per-project `pg_advisory_xact_lock` (fixes 4).
3. **Migrations once.** Versioned migrations run at deploy (`refinery` or `sqlx migrate`); remove per-call
   `ensure_schema` (fixes 5).
4. **Limits.** Per-IP and per-user rate limits (token bucket, Redis or Postgres); login throttling and lockout;
   per-user and per-org monthly token budgets enforced in the model proxy, with clear "quota reached" errors
   (fixes 9). Bulk-import guard: confirm above N files / M MB, and a per-project cap on queued jobs (fixes 10).
5. **Fair queue.** Claim jobs round-robin across organisations and projects (oldest job of the least-recently
   served tenant), with a per-tenant concurrency cap (fixes 8).
6. **Load test before and after.** k6 scripts for sign-in, browse, chat (with a stub model), search, ingest;
   publish the numbers in this file.

### Phase 1: horizontal scale and resilience (3–5 weeks)

1. **Stateless API instances** behind a load balancer (Cloud Run or GKE), at least 3, rolling deploys with zero
   downtime. Events over Postgres `LISTEN/NOTIFY` or Redis pub/sub (fixes 6, 7).
2. **Files:** the object store becomes the source of truth for every instance (it already holds the durable
   copy); instances keep a local cache. Route a project's writes to one instance at a time with a lease
   (Postgres advisory lock), or move writes behind the worker queue.
3. **Workers:** autoscale ingest and connector workers on queue depth; separate pools for cheap jobs
   (records, passages) and LLM jobs (wiki pages, graph).
4. **Postgres:** managed (Cloud SQL / AlloyDB) with HA, point-in-time recovery, read replica for search;
   partition the large tables (`llmwiki_source_chunks`, `llmwiki_kg_*`, `llmwiki_memories`) by project key;
   review pgvector HNSW settings per partition.
5. **Model gateway:** retries with backoff, provider failover, response caching for identical prompts,
   embedding batching, per-tenant quotas (from Phase 0).

### Phase 2: a standard product (4–8 weeks, parallel with Phase 1)

- **Accounts and tenancy:** self-serve sign-up with email verification, organisations, invitations (exist),
  roles (owner, admin, editor, viewer), SSO (Google, Microsoft, SAML/OIDC for enterprise), 2FA.
- **Plans and billing:** free / pro / team / enterprise with quotas (tokens, storage, documents, connectors);
  Razorpay (India) and Stripe; usage dashboards for users and admins.
- **Compliance and data:** India DPDP Act 2023 (consent, purpose, deletion on request, breach notice), data
  export and account deletion, retention settings, audit log of admin actions, DPA and privacy policy, region
  choice for data residency.
- **Security:** CSP and security headers on every page, secrets in a secret manager, dependency and container
  scanning in CI, a penetration test before launch, bug-bounty channel.
- **Operations:** OpenTelemetry traces and metrics (Prometheus/Grafana or Cloud Monitoring), Sentry for errors,
  structured JSON logs, SLOs (99.9% API availability, p95 < 300 ms for non-LLM calls), on-call alerts, status
  page, runbooks, tested backups and disaster recovery.
- **Product polish:** onboarding (sample project, guided first upload), Hindi and other Indian languages,
  mobile layout, accessibility (WCAG 2.1 AA), help docs and in-app support.

### Phase 3: quality and cost at scale (ongoing)

- Model routing by task (small model for extraction and labels, large for answers), prompt caching.
- Quality gates in CI: retrieval and memory evals (LoCoMo, the graph health report from
  `plans/reliable-knowledge-graph.md`) run on every release.
- Per-tenant cost dashboards and alerts.

## Status (2026-12-04): Phase 0 items 2 and 3 built

- **Pool:** `deadpool-postgres` (`LLM_WIKI_DB_POOL`, default 32 per process) replaces the single shared
  connection. Every operation gets its own connection (`source_index::Db`), so transactions are private to it
  (fixes 2 and 3). Connections are opened and driven on a dedicated runtime, so they outlive whoever opened them.
  Every checkout runs `ROLLBACK`, so a transaction left open by an early error can never reach the next user.
  `/api/v1/health` reports `{connections, idle, waiting}`.
- **Locks:** per-project locks (`write_lock_for`) replace the global `write_lock`, and every transaction also
  takes `pg_advisory_xact_lock` on its project, so the rule holds across instances (fixes 4).
- **Schemas once:** the 18 module schemas run once per database per process (`ensure_once`) instead of on every
  call (fixes 5). Versioned migrations at deploy are still to do.
- **Tests:** `source_index::pool_tests` cover private transactions, project locks, advisory locks across
  connections, and a leaked transaction being rolled back. The 538 unit tests and 29 of the 30 Postgres tests pass
  (one at a time); the one failure is the document benchmark, which needs a local corpus. Run in parallel, the
  Postgres tests still trip over each other because they switch the process-wide database setting off as they
  finish. That is a test-setup fix, still to do.
- **Measured** (same machine and database; `ab` against `GET /api/v1/projects` with a signed-in session):

  | Concurrent | Before: req/s (p95) | After: req/s (p95) |
  |---|---|---|
  | 1 | 263 (6 ms) | 296 (6 ms) |
  | 16 | 838 (25 ms) | 1,369 (14 ms) |
  | 64 | 757 (107 ms) | 1,371 (54 ms) |

  Throughput now stops at the 16 HTTP threads, which is item 1 (the async server), next.

## Status (2026-12-05): Phase 0 item 1, async HTTP server

- **axum on tokio** (`server/http.rs`) replaces the `tiny_http` thread pool. Connections, request bodies and the
  event endpoints are async; every other route runs the existing synchronous router on the blocking pool, at most
  `LLM_WIKI_WORKERS` at a time (default 32, the database pool size). A request that waits more than 30 s for a
  handler gets 503 instead of piling up. Responses over 8 MB or without a length (model streaming) are streamed.
  Ctrl-C and SIGTERM let requests in flight finish (rolling deploys).
- **Events:** `GET /api/v1/events/stream` is Server-Sent Events (resumes from `Last-Event-ID`, keep-alive every 15 s,
  `X-Accel-Buffering: no` for proxies). The 25 s long-poll stays for older clients but no longer holds a thread. The
  web app uses the stream and falls back to long-polling if it is refused.
- **Pool deadlock found by the load test:** code that holds one pooled connection while checking out another can
  exhaust the pool (every holder waiting for a second connection). Sign-in did this (`session_identity`), so 5,000
  tabs connecting at once stalled every request until the 30 s pool timeout. Fixed for sign-in; with
  `LLM_WIKI_DB_NESTED_LOG=1` the server logs every other nested checkout with its call stack, to fix the rest.

## 4. Order of work

Phase 0 items 2 and 3 first (the transaction bug is a data-correctness issue even at today's size), then item 1,
then 4 and 5, then load tests. Phase 1 starts once a single instance holds the Phase 0 targets.
