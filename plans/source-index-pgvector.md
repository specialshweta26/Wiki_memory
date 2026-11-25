# Source passage index (pgvector)

## Problem

Chat answered from LLM-written wiki summaries. A 500 KB textbook became a
~1.5 KB summary plus short entity pages, so detailed questions could not be
answered. The interim keyword passage search (`source.search`) rescans every
file per query, has no semantic matching, and returns at most ~8 KB.

## Goal

Ask any question about an ingested document and get a detailed answer
grounded in the document's own text, with section and page citations.

## Design

### Index (ingest time)

- After a source is ingested, its extracted text is split into
  structure-aware chunks (~1,200 chars): chunks break at headings, keep the
  heading path (`Chapter 2 › Ashoka`), and track page ranges from the
  `## Page N` markers the PDF extractor emits.
- Each chunk is embedded with the configured embedding model (title +
  heading path + text) and stored in Postgres with pgvector, together with a
  generated `tsvector` for keyword search.
- A document row records content hash, embedding model and dimensions, so
  unchanged sources are skipped and model changes trigger re-indexing.
- Deleting a source removes its chunks. "Index all sources" rebuilds and
  prunes the index for a project.

### Retrieval (query time)

1. Hybrid search in one SQL round trip: vector cosine top-k (HNSW,
   partial expression index per dimension) and full-text top-k, fused with
   Reciprocal Rank Fusion. Raw files cited by matching wiki pages
   (`sources:` frontmatter) are boosted.
2. Context expansion: each hit is widened to neighbouring chunks of the same
   section and overlapping windows are merged into spans.
3. Evidence budget scales with the model: Fast ≈12k chars, Standard ≈40k,
   Deep ≈100k, capped by the model's context window. The prompt's reference
   block grows to fit.
4. Each span is returned as a `source` reference titled with file, section
   and pages (e.g. `History.pdf — Ashoka › Dhamma (pp. 48–50)`).
5. If Postgres or embeddings are not configured, or a project has no indexed
   sources, the existing keyword passage search is used.

### Configuration

- Settings → Embeddings → "Source passage index (pgvector)": enable,
  Postgres URL (default `postgres://localhost/llm_wiki`), test, status,
  "Index all sources".
- Embeddings: any OpenAI-compatible `/v1/embeddings` endpoint. Setting
  "Output dimensionality" now sends `dimensions` to OpenAI-compatible APIs.

### Embedding models

| Model | Licence | Dims | Notes |
| --- | --- | --- | --- |
| `text-embedding-3-large` (OpenAI) | proprietary | 3072, reducible | set dimensions to 1024 |
| `bge-m3` (BAAI) — recommended open source | MIT | 1024 | multilingual, 8k tokens, `ollama pull bge-m3` |
| `Qwen3-Embedding-0.6B` | Apache-2.0 | 1024 | strong multilingual alternative |

Embedding models are independent of the chat LLM; any of these works with
any chat provider. Switching embedding model requires re-indexing (vectors
from different models are not comparable); the index stores the model name
and ignores rows from other models.

## Out of scope (next phases)

Query decomposition, reranking, map-reduce "detailed answer" mode, wiki
node → chunk anchors, chapter summaries, evaluation set.
