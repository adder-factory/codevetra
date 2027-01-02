# Changelog

[Documentation home](README.md) · [Project overview](../README.md) ·
[Latest GitHub release](https://github.com/adder-factory/codevetra/releases/latest) ·
[Verification evidence](v2/benchmarks/README.md)

One line per stable release, newest first. Each version links to its compact
release notes, which are also the description of the matching
[GitHub release](https://github.com/adder-factory/codevetra/releases) and link
to the original detailed notes. Published binaries, signed tags, checksums, and
provenance live on GitHub Releases.

> [!TIP]
> Existing Cartograph projects must first follow the explicit
> [CodeVetra name migration](CODEVETRA-MIGRATION.md). After that transition, use
> `codevetra upgrade --apply --project-path <PATH>` for subsequent releases.
> v2 projects also need the [RocksDB source rebuild](v2/ROCKSDB-MIGRATION.md).

**On this page:** [Release index](#release-index) ·
[Reading the index](#reading-the-index) · [Dependency audits](#dependency-audits) ·
[Earlier releases](#earlier-releases) · [Writing release notes](#writing-release-notes)

## Release index

| Version | Date | Schema · Contract | Headline |
| --- | --- | --- | --- |
| [v4.0.17](releases/v4.0.17.md) | 2027-01-02 | Rocks v1 · V40 ↑ | Fuzzy and common-word search at 300,000 documents, Rust local-call and workspace resolution, linked-worktree serving, narrower MCP profiles, auto-sync recovery, and a shared RocksDB block cache |
| [v4.0.16](releases/v4.0.16.md) | 2026-12-03 | Rocks v1 · V39 | Watchers and MCP servers wait through owner retirement and hand off cleanly, and forwarded tool calls fail exactly like direct ones under owner protocol v5 |
| [v4.0.15](releases/v4.0.15.md) | 2026-12-02 | Rocks v1 · V39 | Worktree scope on query tools: results from a caller's changed files are marked with their indexed source withheld, and replies summarize what the index cannot prove |
| [v4.0.14](releases/v4.0.14.md) | 2026-12-02 | Rocks v1 · V39 | Content, environment, SQL and build searches cover every indexed file, with omission warnings and path and language filters on all four axes |
| [v4.0.13](releases/v4.0.13.md) | 2026-12-01 | Rocks v1 · V39 ↑ | Upgrades past older long-running owners, Rust inline-module imports and restricted re-exports, crate-scoped method fallback, and faster status and query discovery |
| [v4.0.12](releases/v4.0.12.md) | 2026-11-30 | Rocks v1 · V38 ↑ | Rust calls through facade re-exports, dense files no longer fail an index, faster evidence queries, a working hotspots lens, and semantic search that stays on in watched projects |
| [v4.0.11](releases/v4.0.11.md) | 2026-11-29 | Rocks v1 · V37 | Two-hour index budget with a ten-minute stall stop, truthful index failure codes, and batched parse-cache writes for faster cold rebuilds |
| [v4.0.10](releases/v4.0.10.md) | 2026-11-29 | Rocks v1 · V37 ↑ | Quarantined index failures, Linux and idle-aware watchers, central-server setup, precise code-health findings, Rust 1.100.1 and current dependencies |
| [v4.0.9](releases/v4.0.9.md) | 2026-11-18 | Rocks v1 · V36 ↑ | Rust method and test navigation, executable trace candidates, and embedding coverage in doctor |
| [v4.0.8](releases/v4.0.8.md) | 2026-11-18 | Rocks v1 · V35 ↑ | Precise biomarkers, Rust relationships, actionable tool arguments, and portable Windows release builds |
| [v4.0.7](releases/v4.0.7.md) | 2026-11-18 | Rocks v1 · V34 | Tag-only candidate, superseded by v4.0.8 after a Windows compiler-wrapper failure (no GitHub release) |
| [v4.0.6](releases/v4.0.6.md) | 2026-11-16 | Rocks v1 · V27 | Rust 1.100.0, Jiff 1.0, dependency refresh, and standard-library cancellation guards |
| [v4.0.5](releases/v4.0.5.md) | 2026-11-13 | Rocks v1 · V27 | Implementation-query ordering, compact context metadata, symbol-impact arguments, boundary fixes, and bounded formal verification |
| [v4.0.4](releases/v4.0.4.md) | 2026-11-01 | Rocks v1 · V27 | Complete large-graph biomarkers with bounded stages, compact inventories, and embedded-script metrics |
| [v4.0.3](releases/v4.0.3.md) | 2026-11-01 | Rocks v1 · V27 | Biomarker cache stability during maintenance and physical canonical state migration |
| [v4.0.2](releases/v4.0.2.md) | 2026-11-01 | Rocks v1 · V27 | Bounded large-project biomarker refreshes, actionable refresh failures, and CLI/MCP surface validation |
| [v4.0.1](releases/v4.0.1.md) | 2026-11-01 | Rocks v1 · V27 | Preserved project identity after relocation, bounded large-index reads, resumable embeddings, and provider batch sizing |
| [v4.0.0](releases/v4.0.0.md) | 2026-11-01 | Rocks v1 · V27 ↑ | CodeVetra rename and state migration; precise review, code-health rules, navigation, application boundaries, static traces, and dependency updates |
| [v3.0.6](releases/v3.0.6.md) | 2026-10-26 | Rocks v1 · V26 ↑ | Private-method call edges, partial graph batches, explicit affected-test and audit readiness, retrieval diagnostics, and dependency updates |
| [v3.0.5](releases/v3.0.5.md) | 2026-10-22 | Rocks v1 · V25 ↑ | FreeSWITCH, Kamailio, and rtpengine configuration support; idle retention CPU optimization |
| [v3.0.4](releases/v3.0.4.md) | 2026-10-20 | Rocks v1 · V24 ↑ | Source-aware hybrid reranking, bounded query cleanup, and Rust test discovery |
| [v3.0.3](releases/v3.0.3.md) | 2026-10-20 | Rocks v1 · V23 | Rust 1.99.1 compiler and build images; TLS certificate validation update |
| [v3.0.2](releases/v3.0.2.md) | 2026-10-19 | Rocks v1 · V23 | Tokio, Jiff, libc, and native build/certificate dependency refresh |
| [v3.0.1](releases/v3.0.1.md) | 2026-10-19 | Rocks v1 · V23 | Lossless bounded publication for large graphs and native installer guidance |
| [v3.0.0](releases/v3.0.0.md) | 2026-10-19 | Rocks v1 · V23 | Embedded per-project RocksDB, persistent autosync, bounded async storage, and cached Jev decisions |
| [v2.1.44](releases/v2.1.44.md) | 2026-10-13 | 50 · V23 | Async idle retention, backlog backpressure, cleanup diagnostics, and bounded process probes |
| [v2.1.43](releases/v2.1.43.md) | 2026-10-13 | 50 · V23 | ParadeDB 0.26.1; Rust dependency, artifact-action, and build-image refresh |
| [v2.1.42](releases/v2.1.42.md) | 2026-10-07 | 50 ↑ · V23 ↑ | v1 framework and bridge parity; typed receivers; oracles nearly complete |
| [v2.1.41](releases/v2.1.41.md) | 2026-10-06 | 49 ↑ · V22 ↑ | v1 cross-file resolution parity; exact v1 resolution oracle |
| [v2.1.40](releases/v2.1.40.md) | 2026-10-06 | 48 ↑ · V21 ↑ | v1 per-file extraction parity for every language; exact v1 parity oracle; credential screening |
| [v2.1.39](releases/v2.1.39.md) | 2026-10-04 | 47 · V20 | ParadeDB 0.26.0 with pgvector 0.8.6; Rust dependency refresh |
| [v2.1.38](releases/v2.1.38.md) | 2026-10-02 | 47 ↑ · V20 ↑ | Rust turbofish calls name and resolve their function |
| [v2.1.37](releases/v2.1.37.md) | 2026-10-02 | 46 · V19 | Retryable `schema_busy` migrations; large rebuilds no longer fail in `reduce` |
| [v2.1.36](releases/v2.1.36.md) | 2026-10-02 | 46 ↑ · V19 ↑ | Rust references inside macro arguments are recorded |
| [v2.1.35](releases/v2.1.35.md) | 2026-10-02 | 45 · V18 | Fixes CLI admin index hang; `lease_busy` contention; Rust 1.99.0 |
| [v2.1.34](releases/v2.1.34.md) | 2026-10-01 | 45 · V18 | Large embedded projects re-index again; `apiKeyCommand` credentials |
| [v2.1.33](releases/v2.1.33.md) | 2026-10-01 | 45 ↑ · V18 | Retention keeps up with failed indexing; faster BM25; ParadeDB 0.25.11 |
| [v2.1.32](releases/v2.1.32.md) | 2026-09-25 | 44 · V18 | Automatic index retry recovery; Jev fixes; ParadeDB 0.25.10 |
| [v2.1.31](releases/v2.1.31.md) | 2026-09-22 | 44 ↑ · V18 ↑ | Optional Jev-guided retrieval for `explore` |
| [v2.1.30](releases/v2.1.30.md) | 2026-09-14 | 43 ↑ · V17 ↑ | ParadeDB 0.25.9 and Rust dependency refresh |
| [v2.1.29](releases/v2.1.29.md) | 2026-09-10 | 42 · V16 | ParadeDB 0.25.7 with extended upgrade recovery coverage |
| [v2.1.28](releases/v2.1.28.md) | 2026-09-08 | 42 ↑ · V16 ↑ | Resumable generation retention; Rust 1.98.1, Tree-sitter 0.27, ParadeDB 0.25.6 |
| [v2.1.27](releases/v2.1.27.md) | 2026-08-25 | 40 ↑ · V15 ↑ | Ada/SPARK and VHDL support; explicit biomarker refresh timeout |
| [v2.1.26](releases/v2.1.26.md) | 2026-08-23 | 39 · V14 | Corrects the SonarQube project version |
| [v2.1.25](releases/v2.1.25.md) | 2026-08-23 | 39 · V14 | Shell-free `cli-bridge` LLM provider; managed migration diagnostics |
| [v2.1.24](releases/v2.1.24.md) | 2026-08-18 | 39 · V14 | Workspace dependency inheritance enforced in CI |
| [v2.1.23](releases/v2.1.23.md) | 2026-08-18 | 39 · V14 | Explicit non-blocking biomarker refresh; endpoint probe and dead-code fixes |
| [v2.1.22](releases/v2.1.22.md) | 2026-08-18 | 39 ↑ · V14 | Run-scoped exclusions stay fresh; `db compact --heap`; `find --format` |
| [v2.1.21](releases/v2.1.21.md) | 2026-08-17 | 38 · V14 | Auto-sync capacity circuit breaker; ParadeDB 0.25.3 |
| [v2.1.20](releases/v2.1.20.md) | 2026-08-15 | 38 · V14 | Slang span fix; large Rust workspaces stream via PostgreSQL |
| [v2.1.19](releases/v2.1.19.md) | 2026-08-15 | 38 · V14 | Tag-only candidate, superseded by v2.1.20 (no GitHub release) |
| [v2.1.18](releases/v2.1.18.md) | 2026-08-15 | 38 · V14 | Parse failures name the file and a specific reason |
| [v2.1.17](releases/v2.1.17.md) | 2026-08-14 | 38 · V14 | ParadeDB `pg_search` 0.25.2; resumable managed database upgrade |
| [v2.1.16](releases/v2.1.16.md) | 2026-08-14 | 38 · V14 | Clears eleven code-health findings through internal refactoring |
| [v2.1.15](releases/v2.1.15.md) | 2026-08-13 | 38 ↑ · V14 ↑ | Recoverable indexing; Slang and WESL; reused embeddings |
| [v2.1.14](releases/v2.1.14.md) | 2026-08-10 | 37 · V13 | Content-search path filter, symbol-batch, and `sync-if-dirty` fixes |
| [v2.1.13](releases/v2.1.13.md) | 2026-08-09 | 37 · V13 | Prompt auto-sync; managed database resource ceilings; `pg_search` 0.25.1 |
| [v2.1.12](releases/v2.1.12.md) | 2026-08-05 | 37 ↑ · V13 | Stored structural findings; flexible exclusions; WGSL and Metal |
| [v2.1.11](releases/v2.1.11.md) | 2026-08-04 | 36 ↑ · V13 ↑ | PostgreSQL-backed streaming pipeline for large generations |
| [v2.1.10](releases/v2.1.10.md) | 2026-08-03 | 31 ↑ · V12 ↑ | Actionable large-index capacity errors; opt-in `maxGenerationBytes` |
| [v2.1.9](releases/v2.1.9.md) | 2026-08-03 | 30 ↑ · V11 ↑ | Large Rust closures no longer block publication; review schema fixes |
| [v2.1.8](releases/v2.1.8.md) | 2026-08-03 | 29 · V10 | Dependency cleanup; no schema or contract change |
| [v2.1.7](releases/v2.1.7.md) | 2026-08-02 | 29 ↑ · V10 ↑ | 52 game-scripting languages; resumable `cartograph upgrade --apply` |
| [v2.1.6](releases/v2.1.6.md) | 2026-08-02 | 28 ↑ · V9 ↑ | Eight code-health false-positive fixes (issue #114) |
| [v2.1.5](releases/v2.1.5.md) | 2026-08-02 | 27 ↑ · V8 ↑ | Auto-sync backoff, upgrade pin repair, detector precision fixes |
| [v2.1.4](releases/v2.1.4.md) | 2026-08-02 | 26 ↑ · V7 ↑ | New `cartograph numerical` command and MCP tool |

## Reading the index

- **Schema** identifies the native RocksDB format for v3. For historical v2
  releases it is the PostgreSQL schema version; v2-to-v3 migration rebuilds
  source facts rather than translating that schema.
- **Contract** is the generation digest contract. When it changes (↑), existing
  generations report stale and an ordinary index (or `upgrade --apply`)
  republishes them once, even when source is unchanged.
- ↑ marks a value that changed in that release. Values are read from each
  tagged release's source.
- v2.1.19 was a tag-only candidate that was never published as a GitHub
  release; v2.1.20 ships the same fixes.

Release notes are historical records. For the current command surface and
limits, use the installed `codevetra <command> --help` and the current
[CLI reference](CLI-REFERENCE.md); confirmation phrases are listed in
[Storage and operations](STORAGE-BACKENDS.md#usage-and-bounded-maintenance).

## Dependency audits

Dated records of dependency selection and maintenance reviews.

| Date | Shipped in | Record | Scope |
| --- | --- | --- | --- |
| 2026-11-28 | v4.0.10 | [Dependency update](v2/DEPENDENCY-UPDATE-2026-11-28.md) | Rust 1.100.1, Rust crates, native storage bindings, build tools, CI actions and image digests |
| 2026-11-16 | [v4.0.6](releases/v4.0.6.md) | [Dependency update](v2/DEPENDENCY-UPDATE-2026-11-16.md) | Rust 1.100.0, Jiff 1.0, LZ4, CI and verification tooling, and refreshed image digests |
| 2026-10-31 | [v4.0.0](releases/v4.0.0.md) | [Dependency update](v2/DEPENDENCY-UPDATE-2026-10-31.md) | RocksDB 11.12.0, compatible Rust crates, CI actions and Linux images; wrapper maintenance review |
| 2026-10-26 | [v3.0.6](releases/v3.0.6.md) | [Dependency update](v2/DEPENDENCY-UPDATE-2026-10-26.md) | notify and Ada grammar; 16 package upgrades; 90 direct dependencies, 289 registry names, actions, and Linux images audited |
| 2026-10-20 | [v3.0.3](releases/v3.0.3.md) | [Dependency update](v2/DEPENDENCY-UPDATE-2026-10-20.md) | Rust 1.99.1; 90 direct dependencies and 288 registry crate names audited; rustls-webpki update |
| 2026-10-19 | [v3.0.2](releases/v3.0.2.md) | [Dependency update](v2/DEPENDENCY-UPDATE-2026-10-19.md) | 90 direct dependencies; ten package updates; actions and build images audited |
| 2026-10-13 | [v2.1.43](releases/v2.1.43.md) | [Dependency update](v2/DEPENDENCY-UPDATE-2026-10-13.md) | 87 direct dependencies; ParadeDB 0.26.1; artifact actions and build images |
| 2026-10-04 | [v2.1.39](releases/v2.1.39.md) | [Dependency update](v2/DEPENDENCY-UPDATE-2026-10-04.md) | 87 direct dependencies; ParadeDB 0.26.0 with pgvector 0.8.6 |
| 2026-10-02 | [v2.1.35](releases/v2.1.35.md) | [Dependency update](v2/DEPENDENCY-UPDATE-2026-10-02.md) | Rust 1.99.0 toolchain and build images |
| 2026-10-01 | [v2.1.33](releases/v2.1.33.md) | [Dependency update](v2/DEPENDENCY-UPDATE-2026-10-01.md) | 86 direct dependencies; ParadeDB 0.25.11 |
| 2026-09-22 | [v2.1.31](releases/v2.1.31.md) | [Dependency update](v2/DEPENDENCY-UPDATE-2026-09-22.md) | 86 direct dependencies; refreshed build image digests |
| 2026-09-14 | [v2.1.30](releases/v2.1.30.md) | [Dependency update](v2/DEPENDENCY-UPDATE-2026-09-14.md) | 86 direct dependencies; ParadeDB 0.25.9 |
| 2026-09-08 | [v2.1.28](releases/v2.1.28.md) | [Dependency and retention update](v2/DEPENDENCY-UPDATE-2026-09-08.md) | Rust 1.98.1, Tree-sitter 0.27.0, resumable retention |
| 2026-09-08 | [v2.1.28](releases/v2.1.28.md) | [Dependency maintenance review](v2/DEPENDENCY-MAINTENANCE-2026-09-08.md) | Abandonment review of the full locked graph |

The [architecture improvement record](v2/ARCHITECTURE-IMPROVEMENTS.md) documents
the 2026-09-08 architecture review that shipped alongside the v2.1.28 update.

## Earlier releases

Releases before v2.1.4 (v2.0.0–v2.1.3) and the v1.x line keep their notes only
on [GitHub Releases](https://github.com/adder-factory/codevetra/releases). The
v2 PostgreSQL importer is historical; v3 rebuilds from source through the
[RocksDB migration](v2/ROCKSDB-MIGRATION.md).

## Writing release notes

`release.yml` publishes `docs/releases/<tag>.md` verbatim as the GitHub release
description. The file must start with `# CodeVetra <tag>` and must not contain
unfinished-work marker words, or publication fails. Keep it compact (about 15–30
lines) and use this shape:

```markdown
# CodeVetra vX.Y.Z

One sentence saying what this release is about.

## Changes

- 3–6 bullets: user-visible behavior, new commands/flags/tools/config keys,
  fixed failure modes (name the error code), operator-relevant dependency or
  image changes.

## Upgrade

Run `codevetra upgrade --apply --project-path <PATH>`, plus any extra action
(managed database replacement, re-index, host restart, config change).

**Compatibility:** native storage format · generation contract · platform and migration requirements.

**Full changelog:** [vX.Y.(Z-1)...vX.Y.Z](https://github.com/adder-factory/codevetra/compare/vX.Y.(Z-1)...vX.Y.Z)
```

Use absolute `https://github.com/adder-factory/codevetra/blob/main/...` links;
repository-relative links do not resolve in a GitHub release description. Put
long-form detail in the linked dependency audit, the guides, or the pull request,
and add the release to the [release index](#release-index) in the same change.
