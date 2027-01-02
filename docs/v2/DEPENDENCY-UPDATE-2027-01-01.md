# Dependency update — 2027-01-01

[Documentation home](../README.md) · [Dependency audits](../RELEASES.md#dependency-audits)

This update selects Rust 1.101.0 with edition 2024. All 94 direct registry
dependencies in the production workspace and both in the separate Shuttle
workspace select their latest non-yanked stable releases. It includes and
supersedes the Dependabot updates in PR #292 and PR #278.

## Direct dependencies

| Package | Previous | Selected |
| --- | --- | --- |
| blake3 | 1.8.8 | 1.8.9 |
| getrandom | 0.4.3 | 0.4.4 |
| jiff | 1.0.3 | 1.2.0 |
| libc | 0.2.191 | 0.2.192 |
| lz4_flex | 0.14.2 | 1.0.1 |
| memchr | 2.8.3 | 2.8.4 |
| notify | 9.0.0 | 9.0.1 |
| reqwest | 0.13.5 | 0.13.6 |
| rust-rocksdb (RocksDB) | 0.54.1 (11.12.0) | 0.55.0 (11.14.0) |
| rustix | 1.1.6 | 1.1.7 |
| rustls | 0.23.46 | 0.23.49 |
| serde | 1.0.229 (yanked) | 1.0.230 |
| serde_json | 1.0.154 | 1.0.158 |
| shuttle (Shuttle workspace) | 0.9.10 | 0.9.12 |
| signal-hook | 0.4.6 | 0.4.7 |
| thiserror | 2.0.21 | 2.0.31 |
| tokio | 1.54.1 | 1.55.1 |
| toml_edit | 0.25.21 | 0.25.22 |
| tree-sitter | 0.27.2 | 0.27.3 |
| walkdir | 2.5.1 | 3.1.1 |
| winsafe (Windows only) | 0.0.29 | 0.1.0 |
| zruntime | 0.2.4 | 0.3.1 |

Every other direct dependency already selected its latest stable release.
That includes all 41 Arborium grammars at 2.18.2, the other 17 grammar
packages, and shuttle-tokio 1.0.0. `Cargo.lock` and
`verification/shuttle/Cargo.lock` record the transitive updates.

### TLS cryptography provider

rustls 0.23.49 deprecates its ring provider because ring has no post-quantum
algorithms. The provider's random source and signature-verification table are
private, so there is no supported way to assemble it from public parts.
CodeVetra now uses rustls's AWS-LC provider. [Published source](https://docs.rs/crate/rustls/0.23.49/source/src/crypto/ring/mod.rs)

- **Behavior:** HTTPS clients offer the hybrid X25519MLKEM768 key exchange
  first, then SECP384R1, X25519 and SECP256R1. Certificate roots, protocol
  versions and the public API are unchanged.
- **Build tools:** the non-FIPS build needs a C compiler and never needs CMake,
  Go or bindgen. Windows x64 uses the crate's prebuilt NASM objects. All four
  release targets have pregenerated bindings.
- **Source:** the AWS-LC build script links a suitable system library when it
  finds one. Release builds clear every inherited `AWS_LC_SYS_*` setting and turn
  that search off, and the release audit checks that the executable contains the
  pinned AWS-LC version. For local builds `.cargo/config.toml` sets the same
  default, which the environment can override.
  [Check a local build](../BUILD-PERFORMANCE.md#compiler-caching)
- **License:** AWS-LC combines ISC, Apache-2.0, MIT and BSD-3-Clause parts. The
  dependency policy already allowed each of them. The release archive now
  includes the license texts of aws-lc-rs and AWS-LC.
- **Size:** the macOS arm64 release executable is 175,529,648 bytes. The
  published v4.0.16 executable is 173,646,368 bytes, so all updates on this page
  together add 1.1%. The share of AWS-LC was not measured separately.
- **Policy:** the dependency policy, the native workflow and both release
  audits now require AWS-LC and reject ring. Ring stays in `Cargo.lock` as an
  unused optional dependency of rustls and is not compiled.

### Parser runtime

Tree-sitter 0.27.3 changes error recovery. Both versions extracted the same
7,251 source files, each one complete and in three damaged forms: 29,004
extractions. The files came from this repository and from locally installed
packages, in the bundled languages. Three files were left out because they
changed between the two runs.

| Input | Extractions | Changed facts or diagnostics |
| --- | --- | --- |
| Parsed without errors | 13,006 | 0 |
| Complete files with syntax errors | 641 | 1 |
| Damaged forms with syntax errors | 15,357 | 394 |

About a third of the changed extractions differ only in diagnostics. In the
others, graph facts such as symbols, references or containment change: 49 gain
symbols, 38 lose some, and their total falls by 0.2%. Diagnostics fall by 2.4%.
This describes the measured files. It does not prove that every file without
syntax errors keeps its facts.

Extracted facts therefore change for some files with syntax errors, so the
generation contract moves from V39 to V40. An existing project reports stale
once, and its next index publishes current facts. V40 also covers the
[Rust resolution changes](EXTRACTION.md#complete-source-revision) of the same
release, so one index serves both. The frozen native corpus and
the v1 parity oracle have no changed rows. A damaged Prisma schema whose type
only 0.27.3 recovers is now a fixed test input.

### Directory traversal

walkdir 3 opens a directory relative to its parent's descriptor while the parent
is open. Renaming that parent, or replacing it with a symbolic link, then no
longer redirects the walk. [Release notes](https://github.com/BurntSushi/walkdir/blob/master/CHANGELOG.md)

walkdir 3 removes the previous default limit of 10 open directories. Source
discovery now sets that limit itself. In a deeper tree, walkdir closes the
shallowest open directory and opens its remaining children by full path. The
protection ends there: if another process replaces an ancestor of such a child
during the walk, the walk can list names from a different directory, as it could
with walkdir 2.

Two CodeVetra checks still apply to those names:

- **Symbolic links:** discovery does not follow a link that it meets as an entry
  (`crates/codevetra-extract/src/discovery.rs:511`). This does not cover a
  replaced ancestor.
- **Project root:** before it reads a file, CodeVetra resolves the full path again
  and refuses a target outside the project root
  (`crates/codevetra-extract/src/reader.rs:263`). A target elsewhere inside the
  root is accepted. The check and the open are separate steps, so this is not a
  defense against a process that already writes to the project at that moment.

A directory is now read after it is reported, not before, so a file that is
removed between the two steps is no longer listed.

### Native storage

RocksDB 11.14.0 includes the 11.13 releases. The storage format remains v1, and
new tables keep RocksDB table format 7. 11.14 adds two optional fields to manifest
file records, which older engines skip.

- **Upgrade:** a store written by RocksDB 11.12.0 is now a test fixture. 11.14.0
  reads its three generations from Zstandard tables, LZ4 tables and the
  write-ahead log, publishes a fourth and opens it again.
- **Rollback:** 11.12.0 also opened, read and published to a store written by
  11.14.0. This was checked once by hand with both engines. An executable older
  than contract V40 still cannot read a project that was indexed under V40; v4.0.16
  and earlier report that as a revision contract violation. From this update on, a
  store with a newer contract has its own error and is left unchanged.
  [Engine updates and rollback](../STORAGE-BACKENDS.md#engine-updates-and-rollback)
- **Unused areas:** CodeVetra does not enable WAL recycling, external file
  ingestion, asynchronous reads, blob files, custom indexes, remote compaction or
  a changed background-error retry limit, where most upstream changes are.
- **Snapshots:** taking and releasing a snapshot no longer waits for the database
  mutex. Cleanup after a release now happens during later flushes and compactions.
- **Batched reads:** the binding no longer leaks memory when RocksDB reports an
  exception during the batched lookups that CodeVetra uses.

lz4_flex 1.0 always uses safe Rust, so its former
`safe-encode` and `safe-decode` features no longer exist. The block format and
the functions CodeVetra calls are unchanged.
[Binding changelog](https://github.com/zaidoon1/rust-rocksdb/blob/master/CHANGELOG.md)

### Compatibility holds

- ignore 0.4.35 and notify 9.0.1 require walkdir 2, so the production graph
  contains walkdir 2.5.1 and 3.1.1.
- On Windows, notify 9.0.1 requires windows-sys 0.101 and tokio 1.55.1 requires
  windows-link 0.101. mio, rustls-platform-verifier, socket2, tempfile and
  winapi-util do not accept windows-sys 0.101 yet, and parking_lot_core 0.9
  requires windows-link 0.2. No single version satisfies both groups. The
  dependency policy records exact-version exceptions for windows-sys 0.61.2 and
  windows-link 0.2.1.
- getrandom 0.2 left the compiled graph with ring, and its exception is removed.
- rust-rocksdb requires parking_lot 0.12 and its lock_api, parking_lot_core and
  redox_syscall versions. Bindgen requires libloading 0.8 and nom 7. reqwest
  requires wasm-streams 0.5. JNI macros require syn 2.
- In the Shuttle graph, the scheduler crates require rand 0.8 and its companion
  crates, and shuttle-tokio-macros-impl requires syn 2.

## Compiler, build tools and CI

| Pin | Previous | Selected |
| --- | --- | --- |
| Production and Shuttle Rust | 1.100.1 | 1.101.0 |
| sccache | 0.20.1 | 0.23.0 |
| cargo-nextest | 0.9.152 | 0.9.155 |
| mold | 3.0.0 | 3.1.0 |
| cargo-llvm-cov | 0.9.2 | 0.9.4 |
| Kani | 0.68.0 | 0.69.0 |
| Verus | 0.2026.11.22.1ce6a59 | 0.2026.12.27.fb52791 |
| Compiler libraries for Verus | 1.100.0 | 1.100.1 |
| Rustup in the formal sandbox | 1.29.3 | 1.29.4 |

wild 0.11.0, Checkout 7.0.1, cache 6.1.0, upload-artifact 7.0.2,
download-artifact 8.0.2, attest-build-provenance 4.2.2 and cargo-deny-action
2.1.5 remain the latest releases, and their pins match the published commits.
Every sccache, cargo-nextest, mold, Kani, Verus and Rustup archive was
downloaded and hashed, and matched its published digest.

sccache 0.23.0 is a security release. Most of its advisories concern
distributed compilation, which CodeVetra does not use.
[Release notes](https://github.com/mozilla/sccache/releases/tag/v0.23.0)

`.config/nextest.toml` requires cargo-nextest 0.9.155. Existing checkouts must
run `python3 scripts/setup-build-tools.py` again before running tests.

Kani 0.69.0 still bundles CBMC 6.11.0, so the SAT-only solver restriction
remains. CodeVetra's harnesses use no Kani contract or stub attributes, which
are the features whose rules changed. [Release notes](https://github.com/model-checking/kani/releases/tag/kani-0.69.0)

| Image | Platform | Selected digest |
| --- | --- | --- |
| `rust:1.101.0-trixie` | amd64 | `sha256:abe11595426b8dab9c19607bab211e597f898c29148de8fd81921b05f866cc9e` |
| `rust:1.101.0-trixie` | arm64 | `sha256:2224790c676c9ad5e925e4c6af708255245cc7d102c00ed2d7796d94ab95dfe3` |
| `debian:13-slim` | amd64 | `sha256:110eb7328fd5fe79e6ffe98b9049db1d444f645f6978f5b3575aefdf998d4dea` |
| `debian:13-slim` | arm64 | `sha256:ce37a7687975666b0c8a9df65d81d466f03c8bc7296f4e1d36ecc5e4a592e0e7` |
| `ubuntu:24.04` | Multi-platform index | `sha256:541f4bc68ba6724c7bbf055e3f8e9fd1be134f690a5521a22e7904249ed82f09` |

Clippy 1.101.0 reports three items that followed a test module. They moved
above it, and no lint was suppressed.
