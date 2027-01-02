# Native extraction contract

[Documentation home](../README.md) · [Project overview](../../README.md) ·
[Language matrix](../SUPPORT-MATRIX.md) ·
[Extension guide](../EXTENDING-EXTRACTORS-RESOLVERS.md)

CodeVetra extracts every v1.1.33 language mode in Rust. The native pipeline owns
bounded project discovery, exact source snapshots, grammar or custom structural
parsing, structural facts, deterministic resolution, and canonical generation
input. Its facts do not depend on MCP or an LLM. Each project stores the result in
its own [RocksDB database](../STORAGE-BACKENDS.md).

> [!NOTE]
> **History.** In v2, PostgreSQL stored each generation and could reduce large
> ones, and ParadeDB ranked search results. Cartograph v3.0.0 replaced both with
> the native pipeline on this page. The v2 measurements are kept as
> [historical benchmarks](benchmarks/README.md).

**On this page:** [Language families](#supported-language-families) ·
[Source boundary](#source-boundary) ·
[Source revision](#complete-source-revision) ·
[Parsing and facts](#parsing-and-facts) · [Resolution](#resolution) ·
[Canonical generation](#deterministic-canonical-generation) ·
[Parallel pipeline](#parallel-pipeline) ·
[Search documents](#search-document-boundary) · [Test routing](#test-routing) ·
[Locked verification](#locked-verification)

## Supported language families

The authoritative, exhaustively tested manifest is
`codevetra_domain::SourceLanguage::ALL`: all 73 v1.1.33 modes and their 163
extensions, plus additive `.pyi`, native TOML, 52 dedicated textual
game-scripting modes, the WGSL, Metal, Slang, and WESL shader additions,
Ada/SPARK and VHDL, and Kamailio and rtpengine: 134 admitted modes in total. The
implementation is divided into:

| Family | Languages |
| --- | --- |
| Grammar-backed structural walkers | JavaScript/TypeScript, Rust/Python/Go, query-tag, C-family, shell, managed (Java/C#), JVM-dynamic, shader, and Ada/VHDL walkers |
| Dedicated v1-parity families | PHP, Pascal/Delphi, Objective-C, Swift, Dart, F#, ArkTS, Ruby, Lua/Luau/KHN, R, Nix, Clojure/Common Lisp, Lean, ReScript, Solidity, VB.NET, Apex, and HCL/Terraform |
| Astro family (Astro grammar + embedded JavaScript-family walker) | Astro components: frontmatter and template expressions |
| Conservative grammar-backed structural walker | ABAP, GraphQL, HTML, Prisma, SQL, and YAML (GraphQL, Prisma, and SQL have schema-aware slices) |
| Parser-only structural file documents | CSS, embedded templates, JSDoc, JSON/Jupyter, and regex sources |
| Custom host + embedded JavaScript-family walker | Svelte and Vue: the host scans markup; `<script>` blocks and template expressions run through the JavaScript/TypeScript walker |
| Bounded custom scanners | Aura, BG3 Anubis/resources/stats, Liquid, Osiris, properties, TOML, VB6, Visualforce, MyBatis XML, Delphi `.dfm`/`.fmx` form files (inside the Pascal mode), Kamailio and rtpengine configuration, and the [researched game-scripting inventory](GAME-SCRIPTING-LANGUAGES.md) |

The strategy for every mode is listed in the
[coverage report](../LANGUAGE-COVERAGE-REPORT.md#strategy-families), and what
each dedicated family extracts is in the
[support matrix](../SUPPORT-MATRIX.md#language-family-details). The per-file
facts of all 73 v1 modes are checked against v1.1.33's own output by the
[v1 parity oracle](../LANGUAGE-COVERAGE-REPORT.md#v1-parity-oracle).

### Embedded component scripts

Astro frontmatter, Vue and Svelte `<script>` blocks, and template expressions
are extracted by the same walker as standalone scripts, not by a line scanner.
One embedded-script mechanism
(`crates/codevetra-extract/src/walk/embedded_script.rs`) parses each region
with the native JavaScript/TypeScript grammar restricted to its exact byte
range through tree-sitter included ranges over the full host bytes:

- every node already carries host byte offsets and host line/column positions,
  so no span is remapped after the fact;
- the regions are walked by the ordinary JavaScript-family walker over a
  dialect view of the host snapshot, sharing the host's symbol ordinals and
  per-file output budget;
- script programs run the complete walker pipeline, and declarations keep
  module-scope qualified names while the file-level component is their graph
  parent and the owner of top-level references;
- template expressions run only the usage traversal: they declare nothing,
  their references belong to the component, names they bind for themselves are
  never resolved against the script, and their cost is proportional to the
  expressions alone.

The Astro family keeps scanning markup nested inside an expression with the
Astro grammar; the Vue/Svelte host scans markup with a lexically aware
template scanner that stays linear in the file size: its structured scan and
its plain fallback each get a byte budget proportional to the source, and a
template that exhausts the structured budget is reported as partial.

### GPU and shader sources

Shaders are where a large share of a renderer's logic lives, and they are
exactly the code that is hardest to navigate by text search. CUDA, GLSL, and
HLSL parse through the C-family walker, and Metal and Slang reuse the same
slice because their shading languages are C++-family languages. Slang adds
module/import resolution, interfaces, generics, and `[shader("stage")]` entry
points. WGSL and WESL share the WGSL grammar slice covering:

- functions, structs and struct members, module-scope `var`/`override`
  bindings, and type aliases;
- entry points typed by pipeline stage, so a `@vertex`, `@fragment`, or
  `@compute` function is a public boundary reachable from host code rather than
  an ordinary internal function;
- intra-file calls and declared-type edges, so callers/callees and impact work
  inside a shader;
- `naga_oil` `#define_import_path` and `#import module::path`, which form the
  shader module graph;
- bounded WESL `import`, nested collection, alias, `package::`, and `super::`
  resolution across `.wesl` and `.wgsl` modules.

Two boundaries are explicit rather than silently absent:

- The pinned grammar accepts `#import module::path` but not the quoted-file
  form, so a quoted import yields a recoverable diagnostic and a partial parse
  instead of a file that looks successfully empty.
- `@group`/`@binding` indices are not spelled into a signature, because a
  literal-bearing signature is rejected before persistence and would blank the
  declared type with it; a binding's declared type is carried as a typed
  reference edge. Correlating those indices with a host-side layout entry needs
  a structured channel and is not yet implemented.

Unknown extensions are excluded by discovery and rejected when explicitly read.
They do not produce a misleading “successful empty graph.”

## Source boundary

`SourceRoot` canonicalizes and validates a project directory. A source read:

1. accepts a validated project-relative `NormalizedPath`;
2. verifies the extension is supported;
3. resolves inside the canonical root;
4. requires a regular file;
5. streams bounded chunks while polling cancellation;
6. enforces per-file bytes before and during the read;
7. validates UTF-8 across chunk boundaries;
8. computes the exact BLAKE3 content digest;
9. produces an immutable `SourceSnapshot` with language, path-derived file ID,
   byte size, digest, and source.

Discovery follows Git-compatible ignore rules and has file/path/manifest byte
ceilings. Local CodeVetra state, Git internals, build outputs, and ignored
paths do not enter the supported-source revision.
CodeVetra reads each canonical or legacy ignore marker under a 1 MiB ceiling,
including when the file grows during the read. An oversized marker stops
discovery with `ignore_marker_too_large`. The diagnostic identifies its
project-relative path or its location in an ancestor directory.

Query freshness can reuse an individual directory's entries under its recorded
source policy. It reapplies ignore rules and tracked-file admission on every
observation, including rules outside the checkout. File size and content
freshness remain separate from directory membership. The [performance
guide](../PERF-TUNING.md) gives the stamp and memory bounds.

## Complete source revision

Freshness is the digest of an exact file count followed by normalized
path/content-digest pairs in deterministic order. The encoding lives in
`codevetra-domain::SourceManifestDigestBuilder` and is shared by agent status,
source context, and indexing. An exact set mismatch fails closed.

Generation freshness additionally requires the current native generation-digest
contract. V40 has two causes. It accounts for Rust local call targets, Cargo library
names and dependency aliases, and the module declaring a trait implementation. It
also publishes the facts that Tree-sitter 0.27.3 recovers from files with syntax
errors. In a comparison of 7,251 files, each complete and in three damaged
forms, none of the 13,006 inputs that parsed without errors changed. Of the inputs
with syntax errors, 1 of 641 complete files and 394 of 15,357 damaged forms did.
Three files that changed between the two runs were left out. The comparison does
not cover every possible source file. An ordinary index republishes older
generations once for both causes, even when the source bytes are unchanged.
V39 scopes Rust imports to their declaring module, follows restricted
re-exports from their permitted ancestor subtree, and limits name-only receiver
calls to reachable crates.
V38 resolves Rust paths through a facade module's file-level named
and glob `use` re-exports, in the root package and member crates. V37 refines
JavaScript-family health findings, scopes TypeScript type
parameters, and resolves script-relative shell library bindings. It also reads
SQL relation names across adjacent static literals and records diagnostics for
quarantined source items. Contract V36 records inline test ownership on symbol
rows and proves receiver calls within a root inherent Rust impl. Contract V35
counts coincident numeric syntax wrappers once for literal
bytes and magic-number evidence, while retaining separate source literals even
when their values are equal. Numeric body roots retain their own evidence;
nested PowerShell functions and methods keep their numeric and control metrics
with the declared callable. Contract V34 admits qualified paths inside bounded, proven standard
expression-macro arguments. Blocks, declarations, nested invocations, diagnostic
macros, unproven macro imports, and unqualified argument names remain opaque.
Extern-crate macro-use imports cover their entire enclosing scope. Explicit named
Cargo benchmark, test, and example tables establish roots through an exact path or
one unambiguous conventional file; duplicate names and more than 256 targets per
kind abstain. This adds no automatic target discovery. Contract V33 adds exact top-level Rust `#[path = "relative/file.rs"]` module
bindings. A single plain, unescaped relative path selects only that indexed file;
missing files never use conventional-name fallback. Child modules use the path-loaded
file directory; conflicting conventional loading contexts abstain. Direct parent
visibility is retained for standalone proof inputs, while `pub(crate)` requires a
proven requesting crate. Mixed attributes, nested path attributes, raw module heads,
and ambiguous declarations remain unresolved. Contract V32 binds conventional Rust file modules carrying only bounded,
well-formed `cfg` attributes. The graph retains potential source relationships across
configurations; it does not evaluate which configuration is active. Unknown/path-rewriting
attributes and ambiguous declarations still abstain under that contract. Contract V31 retains full-width raw health counts and admits one uniform
outer call around a flat Rust value mapping (source-rule contract v4). Mapping clone shapes retain exact arm-pattern
syntax and the uniform outer callee while normalizing output values and declaration
names, separating different mapping domains without hiding changed-output copies.
Contract V30 corrects Rust qualified-path method namespaces and
local named-constant health evidence. Contract V29 corrects explicit Rust receiver metrics. Contract V28 fences conservative Rust test/proof ownership and
syntactic flat value-mapping evidence. V27 added operation-local safety facts,
scoped application boundaries, receiver resolution, and analyzer-language
metadata. An unchanged older-contract
project reports stale once and publishes current-contract facts.

After an upgrade from an older contract, unchanged source remains stale until a
normal index publishes current-contract facts. This contract check stays
separate from the source-manifest digest, which identifies exact checkout bytes
and not the binary that read them.

<details>
<summary>Details: generation-digest contract history (V5–V40)</summary>

| Contract | What it fences |
| --- | --- |
| V40 | Rust local-call provenance, constructor and variant targets, Cargo library and dependency names, and trait implementation scope and ownership; Tree-sitter 0.27.3 error recovery: symbols, references, containment and diagnostics in files with syntax errors |
| V39 | Rust inline-module imports, ancestor visibility for re-exports, and crate-scoped dynamic-dispatch fallback |
| V38 | Rust paths through facade modules' named and glob `use` re-exports, bounded and abstaining on ambiguity |
| V37 | Constant SQL fragments, documented catches, structured logging adapters, contextual HTTP statuses, scoped TypeScript type parameters, script-relative shell libraries, SQL relation names across adjacent static literals, and quarantine of invalid source items |
| V36 | Same-impl Rust method calls and inline test ownership on graph symbols |
| V35 | Unique numeric source spans, retained numeric body roots, and PowerShell callable metric ownership; requires a source rebuild |
| V34 | Proven qualified standard-macro arguments, macro-use prelude scope, and explicit named Cargo target roots; requires a source rebuild |
| V33 | Exact literal Rust file-module paths, physical loading directories, and declaration-scoped visibility; requires a source rebuild |
| V32 | Bounded cfg-only conventional Rust module bindings; configuration activation remains unevaluated; requires a source rebuild |
| V31 | Raw health counts above 65,535 remain exact within AST bounds; one uniform call around a flat Rust value mapping; source-rule contract v4; mapping-pattern-aware near clones; requires a source rebuild |
| V30 | Associated method names do not shadow module path heads; local named Rust constants retain literal bytes without magic-number findings; requires a source rebuild |
| V29 | Explicit Rust receiver parameters excluded from caller argument counts; requires a source rebuild from older contracts |
| V28 | Exact Rust test/proof attributes and cfg implication, plus bounded flat value-mapping evidence; source-rule contract v3; requires a source rebuild from older contracts |
| V27 | Operation-local safety facts, scoped application boundaries, receiver resolution, and analyzer-language metadata |
| V26 | JavaScript-family initializer calls belong to the enclosing callable; Ada grammar 0.9.1; requires a source rebuild from older contracts |
| V25 | FreeSWITCH XML, Kamailio routes and configuration, rtpengine sections and keys; requires a source rebuild from older contracts |
| V24 | Shared language-aware test paths, including Rust leaf test modules; requires a native source rebuild from older contracts |
| V23 | v1 framework/bridge detail and deferred resolution parity across languages; forces an unchanged V22 project to publish new facts |
| V22 | v1 cross-file resolution parity across languages; forces an unchanged V21 project to publish new facts |
| V21 | v1 language parity: dedicated extraction families replace the generic walker for 22 v1 modes, Astro/Vue/Svelte scripts run through the JavaScript/TypeScript walker, and the TypeScript/JavaScript, Python, Go, Rust, JVM, and .NET walkers restore v1's per-file facts; forces an unchanged V20 project to publish new facts |
| V20 | Rust turbofish calls (`f::<T>(..)`, `a::f::<T>(..)`, `x.f::<T>(..)`), which name and resolve their function rather than keeping the type arguments, inside macro arguments too; forces an unchanged V19 project to publish new facts |
| V19 | Rust references inside macro arguments (calls, paths, receiver calls, nested invocations, and std format-string captures); forces an unchanged V18 project to publish new facts |
| V18 | The CUDA 0.21.2 grammar and updated Unicode identifier semantics; forces an unchanged V17 project to publish new facts |
| V17 | The refreshed ArkTS 0.3 and OCaml 0.26 grammar semantics; forces an unchanged V16 project to publish new facts |
| V16 | Nominal Rust self-receiver ownership: syntax-proven receiver types resolve through lexical and import paths, and unresolved or ambiguous self calls never fall back to unrelated project-wide methods |
| V15 | Ada/VHDL unit resolution and guarded numerical precision |
| V14 | First-class Slang/WESL module semantics and JavaScript static dynamic-dispatch evidence |
| V13 | Named TypeScript and JavaScript construction targets |
| V12 | Stable bounded Go and Python anonymous call-target normalization |
| V11 | Anonymous Rust call-target normalization |
| V10 | Call-target-precise secret exposure and incomplete-implementation evidence |
| V9 | JSX executable-line ownership, SQL/document/secret health precision, Python intrinsic and receiver provenance, React lazy default consumers, and TypeScript `typeof` value consumers |
| V8 | Context-classified URL and serial-loop evidence, facade roles, and semantic clone compatibility |
| V7 | Added generation-scoped static numerical sites |
| V6 | Rust Cargo-workspace crate and named re-export resolution semantics |
| V5 | Native-index framework, resolver, and test-ownership evidence |

</details>

## Parsing and facts

`NativeExtractor` chooses either the pinned tree-sitter grammar or the bounded
custom structural scanner from the snapshot's typed language. Grammar-backed
paths use bounded parse callbacks; every path polls cancellation and enforces
fact/string/modeled-output limits. Grammar-backed malformed syntax returns
recoverable diagnostics instead of panicking.

Syntax-tree depth is independently bounded by `maxAstDepth` (default `256`,
range `64..=1024`). A file that exceeds it is retained as a partial file with
the `nesting_limit_exceeded` degraded reason and its exact normalized
path; the remaining project continues through resolution and publication.
Increase the bound only for authored source that legitimately needs deeper
syntax. Generated outputs should normally be excluded through project ignore
rules or `.codevetra/config.json` rather than forcing the whole corpus to
accept their depth.

Optional enrichment facts never make a file unextractable. The Rust, Python,
and Go parity facts (package bindings, struct fields and embedding, literal
instantiations, constant reads, declared-type uses, supertraits, attributes and
decorators, module variables) can multiply the output of dense generated code.
When a pass that recorded any of them exceeds the file's output limit (32 times
source bytes plus a fixed allowance, shared with framework and test-name
enrichment), the file is extracted again without them. It keeps exactly the
facts the extractor produced before those facts existed and carries the
non-degrading `optional_facts_omitted` diagnostic, added only when it fits too;
such a file is not reported as degraded.

The output limit bounds the facts a completed file retains, not the spare
capacity its fact vectors gained while growing. A file that appears over the
limit first releases that unused capacity and is measured again, so a dense
declaration table whose fact count lands just past a power of two is not
rejected for allocation slack. A file whose retained facts still exceed the
limit fails with `extraction_output_limit_exceeded`.

<details>
<summary>Details: file-local failures, recoverable partial files, and fatal errors</summary>

An unrecoverable file-local read or extraction failure crosses the public
boundary only as one validated project-relative `NormalizedPath` and an
allowlisted reason. Source drift, unavailable grammar, parser stop,
cancellation, nesting policy, nesting exhaustion, and modeled-output exhaustion
remain distinct. Direct text escapes the relative path, JSON returns a
structured file failure, and MCP admin status retains the same bounded evidence.
Absolute checkout paths, source/parser text, literals, database URLs, and driver
errors are discarded before the indexer supervisor boundary.

An invalid span produced by one grammar-recovery placeholder or a parser stop
without cancellation is recoverable: the file remains in the generation as
explicitly partial with no unsafe facts, and the bounded degraded-file report
records `extraction_invalid_span` or `extraction_parser_stopped`. Missing or
zero-width C-family/Slang declarators are ignored before fact creation, so a
valid neighboring declaration is still extracted. Systemic grammar mismatch or
unavailability, cancellation, invalid policy, and output exhaustion remain
fatal.

</details>

### What the walker emits

The walker emits:

- file and declaration identities;
- symbol kind/name/qualified name/visibility/export/async/static state;
- exact one-based line and byte spans;
- import bindings and module specifiers;
- typed references and containment;
- privacy-safe Rust numerical sites with exact span, operation, potential
  hazard, visible precision, deterministic confidence/provenance, and explicit
  unknowns;
- safe callable signatures and body-search text;
- parser diagnostics.

Callable signatures are normalized to exclude literal-bearing bodies/values.
Search text is intentionally useful for code identifiers without becoming a
secret or source-literal dump.

### Stable targets and bounded names

Immediately invoked Rust closures have no stable declaration target, so their
source bodies are never retained as named call references. Calls inside the
closure remain ordinary typed evidence.

The same stable-target rule applies to immediately invoked Go function
literals and Python lambdas. For an oversized Go call expression,
composite/nested/unary targets are omitted instead of retaining an unstable
source-sized name; an oversized selector retains only its bounded stable field
and remains dynamic-dispatch evidence.

A synthesized qualified or reference name that exceeds its canonical storage
bound is shortened rather than fatal: one ordinary construct — a long method
chain, or a re-export group naming a module's whole public surface — must never
cost the whole index. The file then carries a `canonical_name_truncated`
diagnostic, so a shortened identity is never mistaken for the complete one.

<details>
<summary>Details: shortened-name format and rejected storage fields</summary>

The shortened form keeps a prefix cut on a character boundary, a `~` marker,
and a digest of the exact original name, so it is deterministic across
re-extraction and keeps distinct originals distinct.

A source declaration or reference whose name or signature still violates the
canonical bounds is omitted before resolution. The file stays in the manifest
as partial. The index result carries its project-relative path, one-based line,
zero-based byte column, symbol kind, field and bounded value preview. Values
that could contain credentials or source literals are redacted. The published
manifest retains the report for subsequent status and doctor calls.

Embedded SQL scans Python implicit string concatenation and literal-only
`std::concat!` and `core::concat!` arguments across literal boundaries. A table following a trailing `FROM` is anchored in the
literal that contains it. A table name assembled across multiple literals has a
coarse point anchor at its first source byte. A relation that requires joining
arguments of an unqualified Rust `concat!` is omitted when the macro binding is
unproved: extraction reports diagnostic `unproven_sql_concatenation` and the
generation lists a skipped item with field `sql_concatenation`. An independently complete SQL literal
retains its own evidence.

</details>

### Numerical and structural-health evidence

The numerical contract is `rust_ast_v1`. These are bounded static heuristics.
The persisted expression identity is a source-version-fenced digest; source
expressions and literal values are not persisted. Runtime observations and
formal proof are separate future adapters and remain explicitly
`not_configured` in current status/tool responses.

<details>
<summary>Details: what <code>rust_ast_v1</code> detects and which guards it recognizes</summary>

It detects arithmetic before a widening cast, epsilon-like absolute-only
tolerance comparisons, low-precision reductions, unguarded domain-sensitive
functions, NaN-sensitive ordering, and narrowing before accumulation. General
`abs(x) <= bound` shapes are retained as non-hazard magnitude-bound evidence
rather than being mislabeled as tolerance. Finite numeric `clamp`/`min`/`max`
guards and direct or same-block immutable clamp/floor inputs to `asin`, `acos`,
log, and square-root calls remain visible with explicit unknowns but use
`none_observed`; unguarded forms remain hazards.

</details>

Structural-health counters retain their full 32-bit range. Immutable metric records
share an empty representation only when every field is empty or zero. A recorded
analyzer language, counter, or operation site keeps its evidence and the same
serialized fields. Extraction and resolution charge the owned metric allocation
and operation-site capacity against their existing memory limits.

Structural-health extraction also retains bounded context, not raw literals:

- URL sites are separated into request destinations, endpoint configuration,
  and presentation/validation/data abstentions;
- JavaScript awaited loops retain loop-carried dependency, post-await exit, and
  explicit serial-intent abstentions;
- returned-object facade factories retain their delegate count;
- clone profiles retain domain-separated identifier fingerprints only.

These facts, added in V8, let structural-health findings explain why a site was
actionable or abstained without persisting a URL, identifier, or source
expression.

## Resolution

Resolution runs after extraction. It prefers exact module/path and qualified
scope evidence and keeps ambiguous or dynamic cases unresolved.

Unresolved evidence remains typed by provenance. In particular, Rust macro
invocations that would require expansion, dynamic receiver/member access,
language intrinsics, and explicit non-local imports remain targetless rather
than being guessed as project declarations. Static embedded-SQL references
resolve to indexed SQL tables when available and otherwise retain typed
external-schema read/write/DDL provenance. Project-actionable unresolved
pressure is computed separately from those expected language boundaries.

Implemented language-level behavior includes:

- relative TypeScript/JavaScript module specifiers and common extension/index
  probing;
- import bindings, named/default/namespace shapes represented by typed facts;
- lexical/containment-aware local references;
- Rust/Python/Go and the remaining production families' declaration and
  call/member reference shapes;
- Rust named and whole-module glob imports resolve from their declaring file
  or inline module, including nested and `#[cfg(test)]` modules. Calls in a
  plain impl use the module containing the impl declaration. An explicit
  local binding shadows globs. For a qualified call through globs, each provider
  must agree on the imported module or type before the resolver follows its
  member. Inside callable blocks, the innermost applicable binding takes
  precedence. A named import shadows globs in its own block and expires at the
  end of that block. If proven glob providers lack the name, lookup continues
  to exact path and import evidence and Rust prelude classification. A unique
  spelling elsewhere in the project cannot establish lexical visibility.
  In inline test modules, `use super::*` can bind parent functions,
  constructors, enum variants and constants, including bare names in flat
  expressions passed to the standard `assert!`, `assert_eq!`, `assert_ne!`
  and their debug variants. The resolver checks the macro's lexical imports,
  glob providers, crate-root macro exports and textual ancestors for a competing
  definition. A textual override in a declaring file keeps references inside
  the bare assertion’s arguments unresolved, including in out-of-line modules.
  If the declaring parent is unknown, any indexed file that could supply that
  macro keeps the arguments unresolved.
  Ordinary functions and modules can share a macro’s name. An
  opaque expansion can export a replacement at the crate root, and a conditional
  `macro_use` can import one. A `std` or `core` qualifier on a re-export is
  checked against the declaring package’s dependencies and lexical
  `extern crate` aliases. Closures,
  pattern macros, nested invocations and unproven overrides keep their
  argument fences.
  Conflicting bindings (including `#[cfg]` alternatives), opaque globs, or a
  chain beyond eight facade hops or 32 expansions leave the call unresolved.
- A facade's private and `pub(self)` imports are visible in its own subtree.
  `pub(super)` admits the parent and its descendants, `pub(in path)` admits
  the named ancestor and its descendants, and `pub(crate)` admits the crate.
  Access follows declared module identities, including `#[path]` declarations.
  When the declaring Cargo package is proven to use Rust 2015, a restriction
  such as `pub(in outer)` or `pub(in ::outer)` starts at the crate root. The
  path must resolve to a declared ancestor.
  [Rust Reference on edition-specific visibility](https://doc.rust-lang.org/reference/visibility-and-privacy.html#pubin-path-pubcrate-pubsuper-and-pubself)
- A Rust call through a local closure or function pointer keeps a targetless
  call reference with `native-rust-local-call` provenance. It contributes
  neither an external method use for `unused_export` nor unresolved reference
  pressure. A declared parameter can be the lexical target. A `let` binding
  starts after its initializer and ends with its block. Pattern bindings stay within the
  corresponding closure, arm, loop or successful conditional branch. A value
  binding does not hide a method on a receiver or a qualified module path.
  In `Meters(x)`, only `x` is bound. Rebuilding `Meters(x)` can therefore
  reach the constructor, and prelude constructors such as `Ok`, `Err` and
  `Some` retain `native-rust-intrinsic` provenance. A qualified tuple-variant
  construction such as `Anchor::Symbol(id)` targets the `Symbol` enum member
  when its parent enum is uniquely identified and visible.
- Rust trait names in plain impl headers resolve from the module containing
  the impl, including named imports inside nested groups and test modules.
  The incoming `implements` edge identifies the implementing type when its
  declaration is proven, including a type named by a `crate::` path in
  another file. The reference site stays in the file containing the impl.
  If the implementing type itself is known only through a `use` import,
  the edge can still originate at the file symbol.
- Static Cargo imports use the package's physical manifest directory, including
  at the repository root. A relocated target and files loaded through its
  module tree use the declaring package's dependency map, including macro
  namespace overrides and the package library exposed to sibling targets.
  Conflicting owners withhold package-based proof. For a local path in the
  unconditional `[dependencies]` table, the resolver checks the package name
  at that exact path and follows the library target. Static lookup excludes
  development, build and target-specific tables. An explicit `[lib] name`
  supplies the crate name unless the dependency specifies `package`. A package
  `core` in `crates/foundation` with library `core_crate` is reached as
  `core_crate::` through `core = { path = "crates/foundation" }` and as
  `clock::` through `clock = { package = "core", path = "crates/foundation" }`.
  Even `core = { package = "core", path = "crates/foundation" }` uses the
  key `core`. A proven workspace member can inherit the path and naming rule
  from `[workspace.dependencies]`. Competing names and missing libraries abstain.
- An unknown Rust receiver can acquire a `native-dynamic-dispatch` call at
  confidence 0.65 when one eligible instance method remains. A cross-crate
  target must be public and take a Rust receiver. A trait receiver with
  unproven external visibility can also block a namesake. Receiverless
  associated functions carry the static flag. Binaries, integration
  tests, examples and benches can call their package's library. Ordinary
  targets can reach local library path dependencies in `[dependencies]`.
  Tests, benches, examples and items gated on test compilation can also use
  `[dev-dependencies]`. A build script and its modules use
  `[build-dependencies]`. Target-specific tables contribute possible
  candidates in the same dependency class. Competing platform alternatives
  abstain. Inherited entries use the declared `[workspace.dependencies]`
  package name and path.
- A proven workspace also supplies its member libraries to ordinary and
  development targets. Eligible local path dependencies underneath the
  workspace directory become implicit members, including dependencies of
  newly admitted members. An outside path dependency can opt into the same
  workspace with an explicit `package.workspace` pointer. Cargo matches each
  `exclude` entry as a plain component prefix of a package manifest path.
  A directory exclusion covers its descendants. Characters such as `*`, `?`
  and `[` are literal in exclusions. Only a literal `members` entry naming the
  exact package directory overrides an exclusion in CodeVetra.
  [Pinned Cargo exclusion routine](https://github.com/rust-lang/cargo/blob/3acc79c0c841844675bc53a605922dbfc441e750/src/workspace/workspace.rs#L1973-L1986)
- Member globs match whole directory paths. When `..` follows a wildcard,
  membership can require filesystem expansion. A candidate package that could
  match, or an eligible path dependency it could bring into the workspace, can
  block a competing name-only dispatch edge. A possibly reachable method
  cannot become the target. The same rule applies when the declared workspace
  is unknown or the Cargo binding scanner withholds an oversized manifest.
  An opaque member can bring further eligible packages into its workspace.
  An unlocated package’s inherited dependency is compared with workspace
  definitions of the alias in the applicable dependency class. If the project
  is an indexed subtree and the workspace manifest is unavailable, inherited
  definitions stay uncertain in that class. An over-bound workspace pointer
  made solely of `.` and `..` components can constrain the possible ancestor
  by its hop count. It cannot prove membership. Other unrepresented pointer
  spellings may lead beyond an intervening workspace. Packages with no indexed ancestor
  workspace can also be possible peers of one another at the index boundary.
  This evidence can withhold a namesake and cannot establish a target.
  Proven direct dependencies and exact literal members remain eligible when
  another workspace entry exceeds the evidence bound. Independent workspace
  boundaries still apply, and `default-members` only selects packages for Cargo
  commands. A dependency outside the member set must be declared directly.
  Without Cargo metadata, files connected to one proven module root can still
  share method evidence.
- Rust macro arguments, which the grammar keeps as an unexpanded token tree:
  calls, receiver calls, and paths inside them publish the same references as
  direct code, and nested invocations are macro calls. Inside std formatting
  and assertion macros, whose arguments are known expressions, constant-shaped
  names and inline `{NAME}`/`NAME$` format-string captures are also value
  references. Other bare identifiers (usually locals), constant-shaped tokens
  in other macros (which may be DSL keys or types), attribute bodies,
  `macro_rules!` templates, metavariables, and string text publish nothing, and
  one invocation exceeding its reference bound fails the file's output limit;
- Rust patterns in `matches!`, `assert_matches!`, and `debug_assert_matches!`
  (v2.1.36), which publish what a `match` arm publishes: a qualified
  tuple-struct or variant path such as `Shape::Circle(r)` is a path reference,
  not a call, a single-segment `Some(x)`, binding, or constant pattern
  publishes nothing, and the `if` guard is an ordinary expression;
- Rust turbofish calls (v2.1.38): `f::<T>(..)`, `a::f::<T>(..)`, and
  `x.f::<T>(..)` record the function they call (`f`, `a::f`, or `x.f`) rather
  than keeping the type arguments, in direct code and inside macro arguments,
  where the turbofish type arguments publish nothing;
- PHP compile-time names: statically named class, function, member, and
  `new` references carry an exact lookup (namespace, `use` aliases, class
  context) that binds only to the declaration with that qualified name and
  symbol space, comparing names as PHP does (constants case-sensitive,
  everything else ASCII case-insensitive), and never falls back to a short
  name;
- Pascal scope: calls a file can bind by Pascal's own rules (nested routines,
  implicit `Self`, in-file types, the file's unit-level routines) resolve
  within the file, `uses` units resolve by declared unit name, and
  runtime-library names never bind to a same-named project declaration;
- Swift and Objective-C: a wildcard import of an external module
  (`import Foundation`, `#import <UIKit/UIKit.h>`) never vetoes project
  resolution; an Objective-C keyword send resolves to the one class declaring
  its full selector, and an unqualified Swift call looks among the enclosing
  type's methods first;
- HCL/Terraform addresses (`var.x`, `module.x`, `data.TYPE.NAME`), which
  resolve by exact qualified name;
- JavaScript/TypeScript bare value reads of a nested function, class, or
  component: when another symbol of the file shares the nested declaration's
  qualified name (an embedded script's file component, for example), the read
  resolves only by walking its owner's enclosing scopes outward, never by that
  qualified name, imports, or project names;
- component/template, Salesforce markup, MyBatis, VB6, properties, Liquid, and
  BG3/Osiris domain semantics;
- bounded npm/Composer/Cargo package and workspace manifest facts, including
  dependency-section provenance, workspace membership/exclusions, and
  target-specific Cargo dependencies;
- Fastify object-form routes and NestJS HTTP, GraphQL, message-pattern, and
  WebSocket handler relationships after deterministic framework detection;
- v1 cross-file resolution parity (v2.1.41): TypeScript/JavaScript config
  `extends`, conventional and workspace-package aliases, barrel re-exports and
  member calls; Python absolute/package imports; Java/Kotlin explicit and
  wildcard imports, nested types and static members; C# namespaces and
  `using`; explicitly typed receivers (Python, Go, `this` fields); Rust
  `crate`/`self`/`super` and workspace-crate paths; shell `source` calls;
  Elixir module calls; current-class and recursive calls; Salesforce, Play,
  PHP and CodeIgniter route targets. Each new path abstains on shadowing,
  aliases, overloads or unproven scope and lets the existing resolver run, and
  heuristic fallbacks carry a lower confidence and their own provenance;
- v1 framework and bridge parity (v2.1.42): Angular/Bun/CLI/Express/Hono/NeuG
  and file-route conventions; ASP.NET, Spring, Flask, Go net/http, Rails,
  Rocket, Flutter, Symfony, CodeIgniter, MyBatis, Drupal and Salesforce
  Aura/LWC; React Native, Expo, Fabric and Swift/Objective-C bridges (edges
  without ownership evidence are omitted); explicitly typed receivers in 14
  more languages and bounded declared-return chains; Go module imports and
  OCaml module paths;
- edge kinds required by current graph retrieval, with confidence, provenance,
  and represented site count.

> [!NOTE]
> Language-mode admission is complete. Framework and cross-language resolver
> parity remains a separate release gate; a language being native never implies
> that every framework hook for that language is complete. Expansion follows the
> [native extension guide](../EXTENDING-EXTRACTORS-RESOLVERS.md) and must add the
> complete discovery/parser/resolution/search/freshness contract.

## Deterministic canonical generation

The indexer converts extracted files into canonical facts:

- project and generation identity;
- files, symbols, typed edges, exact/coarse references, static numerical sites;
- search documents for file/symbol code/name/natural text;
- deterministic row ordering and logical digest;
- literal row/count/byte admission reports.

Resolution output has one stable logical reduction contract. The reducer sorts
the six canonical tables in Rust memory, validates their rows and
cross-references, and computes the logical digest. Parallel worker completion
order cannot affect IDs, rows, digest, or BM25 document identity.

<details>
<summary>Details: memory ceilings, work items, and publication</summary>

The complete generation must fit `maxGenerationBytes`: 1 GiB by default, 8 GiB
at most. Resolution and validation each have their own working limit of four
times that ceiling. A generation over a limit fails before publication, and the
last complete generation stays current.

Each read or parse item holds one file, and a file is never split. The default
per-file ceiling is 32 MiB. An item receives its deadline when it enters the
bounded scheduling window. Hot AST cancellation polls read monotonic watch
versions atomically and retain exact parent/stage/deadline behavior.

Canonical facts that fit the 128 MiB storage input allowance go to the publisher
as they are. Larger facts are first packed into lossless, checksummed blocks of
up to 64 KiB. Packing does not change the logical digest.

The publisher checks the base generation, reserves the writer, and writes only
records that differ from the base, plus tombstones, in bounded batches. It then
builds the adjacency, name, and lexical indexes. One synced atomic batch makes
the sealed generation current. Readers keep the previous snapshot until then. A
failed or cancelled attempt never becomes current.

</details>

## Parallel pipeline

```text
discover
  -> parallel bounded read/hash
  -> parallel bounded parse/extract, with parse-cache reuse
  -> ordered cross-file resolve and derived evidence
  -> optional SCIP overlay
  -> canonical reduce / validate / digest
  -> prepare storage input -> atomic RocksDB publish
```

The supervisor, stage runner, and storage workers enforce:

- file-count- and source-byte-aware 1/2/4/8/16 worker selection with
  caller/hardware caps, for the read and parse stages;
- bounded queues, tasks, per-item bytes, retained output, and total operation
  memory model;
- distinct per-file extraction limits: completed retained output is capped at
  32 times source bytes plus a fixed allowance, while transient parser/fact
  construction is reserved at 64 times source bytes plus its fixed allowance;
- input sequence numbers and ordered reduction;
- item/stage/operation/storage-call/no-progress/cancellation deadlines;
- cancellation polling inside discovery, reads, parser callbacks, resolution,
  reduction, and storage work;
- abort/reap/poison behavior when a worker panics, hangs, times out, or its
  caller future is dropped;
- exact writer ownership and base-generation checks before publication.

Worker selection takes the larger of two counts, then applies the caller and
hardware caps. Automatic reconciliation uses at most four workers.

| Workers | Files, up to | Source bytes, up to |
| ---: | ---: | ---: |
| 1 | 8 | 128 KiB |
| 2 | 16 | 512 KiB |
| 4 | 32 | 1 MiB |
| 8 | 128 | 4 MiB |
| 16 | more | more |

The default deadlines are 5 minutes per item, 90 minutes per stage, and 2 hours
for the complete index operation. The resolve item can use its whole stage
deadline. A run that reports no finished work for 10 minutes fails as stalled.
One storage call can take at most 5 minutes, and cancelled work has 10 seconds to
stop.

Existing project files can still contain the retired
[generation storage settings](../CONFIGURATION.md#generation-storage). They have
no effect.

<details>
<summary>Details: resolve progress, compact native structures, and SCIP overlays</summary>

Resolve is one work item that appends files in order. It reports progress after
finished files, each derived-evidence pass, and the centrality iterations, so
one large item cannot hide healthy progress. The project-wide resolution lookup,
clone profile, and centrality graph are explicitly bounded compact native
structures, because exact cross-file resolution needs the full declaration
domain. An extreme graph can still be rejected before unsafe allocation or
publication.

A persistent SCIP overlay runs as its own stage after resolve. It reads the
covered files again and checks them against the imported source, replaces native
facts with compiler facts under one replacement plan, and then computes
centrality again. Uncovered facts, unambiguous native IDs, edge multiplicity,
numerical sites, and explicit unresolved targets follow that plan. An overlay is
limited to 256 MiB and 10,000,000 rows, and its imported facts count toward the
generation ceiling. Cancellation, relation validation, and publication fencing
also apply to compiler facts.

</details>

<details>
<summary>Details: parse-cache fingerprint inputs</summary>

The parse-cache fingerprint retains the complete workspace lockfile alongside
extractor/domain source, all workspace manifests, the pinned toolchain,
repository Cargo config, and compiler target/feature inputs. An otherwise
unrelated dependency can change unified features of a shared parser or
serialization dependency. A forward-only lockfile closure cannot prove safe
cache reuse, so narrower dependency and language-specific fingerprints remain
deferred until that independence is established.

</details>

## Search document boundary

Each published file/symbol can produce a stable search document containing:

- normalized path, language, document kind;
- qualified name;
- safe code/identifier text;
- natural documentation text;
- file/symbol/generation/project identity.

Native BM25 uses one code-aware tokenizer for the name, code, and natural-text
fields. It lowercases each word and indexes both the whole identifier and its
`snake_case` or `camelCase` parts. Name matches weigh 4, natural text 2, and
code 1. The postings are published with their generation. A language slice is not
complete until a test publishes it to RocksDB and proves the expected
current-generation BM25 hit.

## Test routing

Test path detection is language-aware and platform-independent. It recognizes
common `test`, `tests`, and `__tests__` directory segments (plus `spec`,
`specs`, `__specs__`, `fixture`, `fixtures`, `test-bed`, `test-beds`, and
`testdata`) and language-owned filename conventions (for example `.test/.spec`, Python `test_`, and Go
`_test`). Affected-test selection still requires graph evidence; a test-looking
path alone is not proof of impact.

## Locked verification

Unit/golden tests cover path admission, UTF-8 chunk boundaries, size/cancellation,
grammar mismatch, malformed syntax, IDs, spans, declarations, references,
resolution ambiguity, search documents, test routing, and digest stability.
The per-language [v1 parity oracle](../LANGUAGE-COVERAGE-REPORT.md#v1-parity-oracle)
requires every fact v1.1.33 extracted from each v1 mode's fixture corpus to
have a unique exact per-file identity, committed exact alignment pins, or a
pending/intentional ledger entry. Ambiguous identities never match, and stale
rows fail; the linked report owns the table formats and current counts.

The [frozen native corpus](../../crates/codevetra-indexer/tests/live_supervisor/native_corpus.rs)
then proves discovery through RocksDB publication and BM25 search at 1, 2, 4, 8,
and 16 workers. Every run must retain:

- identical logical digest and digest version;
- literal file/symbol/edge/reference/numerical-site/document row counts;
- the identical edge-kind set and no diagnostics;
- identical ordered BM25 IDs;
- exact modeled generation, resolve, and validation memory;
- no secret literal in the stored graph;
- a clean storage shutdown.

Its timings are printed and are not gates.

Historical v2 reports, measured with PostgreSQL:

- [synthetic COPY/index scaling](benchmarks/INDEX-SCALING.md)
- [native corpus scaling](benchmarks/NATIVE-CORPUS-SCALING.md)
- [patch-task evaluation](benchmarks/PATCH-TASK-EVALUATION.md)
