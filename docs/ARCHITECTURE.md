# Architecture rules

[Documentation home](README.md) · [Project overview](../README.md) ·
[Runtime architecture](v2/ARCHITECTURE.md) · [Decision records](decisions/README.md)

The current implementation architecture is maintained in
[CodeVetra v4 architecture](v2/ARCHITECTURE.md). This file records the standing
repository rules for contributors.

- Rust owns every executable product path. Do not introduce a Bun, Node,
  TypeScript, Python, or shell runtime dependency.
- Each project stores its graph in an embedded RocksDB database at
  `.codevetra/data`. PostgreSQL and SQLite are excluded as runtimes and fallbacks.
  All open projects in one process share one block cache. Each database has
  its own write-buffer manager, writer fences and snapshots.
- The browser visual-graph viewer is the only allowed v1 capability removal.
  Graph traversal, paths, impact, similarity, import/export, language and
  framework coverage, LLM tiers, configuration, install, and agent workflows
  remain parity gates.
- Preserve crate ownership. Transport calls typed feature services. Database
  code does not read arbitrary project files. Extraction is independent of
  persistence. Optional LLM clients do not own structural truth.
- Validate every filesystem, Git, HTTP, database, CLI, MCP, and config boundary.
  Expected failures use typed/redacted outcomes and stable public codes.
  Watcher diagnostics use the observed pipeline stage, typed error class and
  validated project-relative paths. Keep measured capacity failures in the
  same failure history. Retry schedules belong to each watcher. Track
  admitted paths separately from content so edits preserve the slow retry
  schedule for capacity and repeated failures. Report
  current activity independently of service registration, using the project
  owner's state. Count recovered reads separately.
- Keep work bounded: bytes, rows, recursion, tasks, workers, deadlines,
  cancellation, subprocess output, and serialized responses. Budget for
  Unix owner replies within the caller's deadline and retain the actual
  outcome of admitted work on cancellation.
- Parallel work must reduce deterministically. Supported worker counts must
  produce identical logical facts, digests, and ordered retrieval evidence.
- Share native index slots across processes using the same home, including
  automatic detector refreshes. Keep
  source scan admission independent so readers retain the last complete
  snapshot. Check owner-scoped continuations at every concrete macro step.
- Keep declaration ownership, reference location and resolution provenance
  distinct. A Rust impl can name a type in another file, and a local callable
  can shadow a project symbol without introducing a graph target. See the
  [resolution contract](v2/EXTRACTION.md#resolution).
- A visible generation is immutable and atomic. Derived BM25/vector state is
  validated before publication and never substitutes for canonical rows.
  Only explicitly stale biomarker views can use an older finding head,
  including when the graph is unchanged and its auxiliary inputs differ. Keep
  those results separate from live layer, symbol, review and audit evidence.
- Indexed lexical scoring retains compact candidates within its workspace.
  Any replay for exact scoring shares the snapshot and remaining read
  budget. The `node` lookup applies kind and case before worktree preferences.
  See [BM25 and exact retrieval](v2/ARCHITECTURE.md#bm25-and-exact-retrieval).
- Credentials, source literals, query text, and absolute project paths do not
  enter public errors, debug output, archives, or persisted telemetry.
- Add focused regression tests for every corrected failure mode, then run the
  complete workspace and live database gates appropriate to the change.

Durable tradeoff records live under `docs/decisions/`. Update a decision and
the current runtime architecture together when its posture changes.
