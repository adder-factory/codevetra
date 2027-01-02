# Native code-health detectors

[Documentation home](README.md) · [Project overview](../README.md) ·
[CLI reference](CLI-REFERENCE.md) · [Architecture](v2/ARCHITECTURE.md)

CodeVetra v4 derives deterministic, generation-fenced findings from native
extraction metrics, graph structure, Git/coverage evidence, architecture
policy, and duplicate-code analysis. The detector path does not require an
LLM. LLM-based dead-code judging is a separately labeled advisory workflow and
never authorizes deletion.

**On this page:** [Computing findings](#computing-findings) ·
[Detector catalog](#detector-catalog) · [Evidence contract](#evidence-contract) ·
[Detector rules](#detector-rules) · [Duplicate-code tiers](#duplicate-code-tiers) ·
[Privacy and safety](#privacy-and-safety)

## Computing findings

Biomarker reads are deliberately non-mutating. Inspect or build the detector
relation through the dry-run-first admin boundary:

```sh
codevetra admin biomarkers-refresh --json
codevetra admin biomarkers-refresh --no-dry-run --confirm \
  --database-query-timeout-ms 240000 --json
```

- The first command reports whether the exact relation would be recomputed.
- The second is the explicit confirmed mutation. Its deadline covers watcher
  catch-up and native work. It accepts 1 through 300,000 milliseconds and
  defaults to 240,000. The response reports both `statementTimeoutMs` and
  `statementTimeoutSource`. The caller deadline must be longer.
- The legacy `--timeout-ms`/`timeoutMs` spelling remains accepted when the
  explicit field is absent, and passing both is rejected.
- By default, publishing a graph leaves detector computation to the operator.
  A watcher can [refresh after publication](CONFIGURATION.md#auto-sync-and-mcp-routing)
  when either configured threshold is reached. It waits for two seconds
  without another publication and for embedding catch-up, then uses a host
  index slot. A confirmed manual refresh also waits for watcher catch-up
  within the requested deadline. Both paths retry an input change once on
  the same graph and deadline. A concurrent refresh reports `alreadyRunning`.

After a publication or an input change, status and biomarker queries can return the previous
computation with `stale: true`, both generation IDs and a bounded list of
files changed since computation. No live symbol or layer evidence is added.
A new graph gives `reason: generation_changed`. A different fingerprint on
the same graph gives `reason: inputs_changed`, equal generation IDs and an
empty file list. A stale finding cannot verify the current state of a file.

Before the first computation, reads report missing evidence.

| Read | Before computation |
| --- | --- |
| `codevetra biomarkers` | Returns `state: not_computed` |
| Status | Returns a pending readiness state |
| Inline biomarker rollup | Returns an empty array with `biomarkerRollupState: not_computed` |
| Review-risk | Labels its structural-findings lens `not_computed` |

None of those reads start the whole-generation detector cascade.

<details>
<summary>Details: how the stored relation is fingerprinted and invalidated</summary>

The complete detector relation is evaluated once per exact input fingerprint
and stored generation-fenced, so repeated reads never re-evaluate it. The
fingerprint covers:

- the current generation;
- the superseded generation the growth detector compares against;
- imported coverage;
- materialised similarity, embedding vectors and summaries;
- the calendar day bounding the `recently_grew` window;
- the detector contract compiled into the binary.

A detector-contract change invalidates current readiness. Historical results
describe only the run that produced them.

</details>

## Detector catalog

The public detector names are:

| Family | Detectors |
| --- | --- |
| Size and complexity | `large_method`, `complex_method`, `nested_complexity`, `complex_conditional`, `brain_method`, `long_parameter_list`, `god_class`, `feature_envy` |
| Maintainability | `magic_number`, `hardcoded_url`, `recently_grew`, `stale_doc`, `unused_export`, `duplicate_code`, `incomplete_marker`, `empty_function_body` |
| Correctness and performance | `accidental_quadratic`, `empty_catch`, `sync_io_in_async`, `forof_await`, `unsafe_json_parse`, `http_no_timeout` |
| Type and agent residue | `ts_any_cast`, `ts_ignore_suppression`, `agent_debug_log` |
| Security | `secrets_handling`, `dynamic_eval`, `insecure_hash`, `random_for_security`, `sql_string_concat`, `env_no_validation` |
| Evidence and architecture | `low_coverage`, `illegal_import`, `high_fan_out`, `unresolved_reference_pressure` |

Some detectors need inputs that are not part of every index:

| Detector or signal | Required input |
| --- | --- |
| `low_coverage` | Exists only when a generation-fenced LCOV source is loaded |
| `recently_grew` and issue/churn signals | Bounded Git history |
| `illegal_import` | Explicit project `layers` policy |

Absence of those inputs is reported as unavailable/not configured, not a clean
finding.

JavaScript/TypeScript safety analysis has bounded scope, binding, and ancestry
walks. Exhausting one of those detector bounds marks the symbol's source-rule
coverage unavailable and discards partial operation findings. Structural
extraction continues under its own limits; unavailable analysis is never
reported as a clean safety result.

## Applicability and coverage

Use `codevetra biomarkers --mode coverage --format json`, or call
`codevetra_biomarkers` with `{"mode":"coverage","format":"json"}`. An optional
`biomarker` filter selects one detector. The bounded catalog is available even
before the finding relation is computed. Completed native coverage reports
per-language considered, eligible, evaluated, unsupported, excluded, unavailable
and finding counts. A missing relation remains `not_computed`; disabled project
analysis remains `disabled_by_project_config`.

Native AST support means the extractor recorded an actual metrics producer for
that symbol. Indexing a language does not establish detector support. Nested
callables own their own metrics. Tests, fixtures and declaration-only signatures
are excluded. Top-level statements and non-callable initializers are unsupported.
Layer-policy coverage is reported separately as `projectLayerAnalysis`, with
resolved imports evaluated and unresolved imports skipped. Native symbol counts
cannot substitute for that module-import population.

The following matrix is contract-tested against the authoritative registry in
`crates/codevetra-domain/src/biomarkers/capabilities.rs`.

| Detector | Languages | Scope | Evidence depth | Required input |
| --- | --- | --- | --- | --- |
| `accidental_quadratic` | native AST metric producers | callable implementations | `ast_local` | `source_metrics` |
| `agent_debug_log` | javascript, jsx, typescript, tsx | callable implementations | `ast_local` | `source_metrics` |
| `brain_method` | native AST metric producers | callable implementations | `structural_metric` | `source_metrics` |
| `complex_conditional` | native AST metric producers | callable implementations | `structural_metric` | `source_metrics` |
| `complex_method` | native AST metric producers | callable implementations | `structural_metric` | `source_metrics` |
| `duplicate_code` | indexed graph languages | callable implementations | `graph_supported` | `clone_evidence` |
| `dynamic_eval` | javascript, jsx, typescript, tsx | callable implementations | `ast_local` | `source_metrics` |
| `empty_catch` | native AST metric producers | callable implementations | `ast_local` | `source_metrics` |
| `empty_function_body` | native AST metric producers | callable implementations | `structural_metric` | `source_metrics` |
| `env_no_validation` | javascript, jsx, typescript, tsx | callable implementations | `ast_local` | `source_metrics` |
| `feature_envy` | indexed graph languages | methods | `graph_supported` | `graph` |
| `forof_await` | javascript, jsx, typescript, tsx | callable implementations | `ast_local` | `source_metrics` |
| `god_class` | indexed graph languages | class, struct, module | `graph_supported` | `graph` |
| `hardcoded_url` | native AST metric producers | callable implementations | `ast_local` | `source_metrics` |
| `high_fan_out` | indexed graph languages | production declarations | `graph_supported` | `graph` |
| `http_no_timeout` | javascript, jsx, typescript, tsx | callable implementations | `ast_local` | `source_metrics` |
| `illegal_import` | indexed graph languages | module dependencies | `graph_supported` | `layer_policy` |
| `incomplete_marker` | native AST metric producers | callable implementations | `lexical_heuristic` | `source_metrics` |
| `insecure_hash` | javascript, jsx, typescript, tsx | callable implementations | `ast_local` | `source_metrics` |
| `large_method` | native AST metric producers | callable implementations | `structural_metric` | `source_metrics` |
| `long_parameter_list` | native AST metric producers | callable implementations | `structural_metric` | `source_metrics` |
| `low_coverage` | indexed graph languages | callable implementations | `graph_supported` | `coverage` |
| `magic_number` | native AST metric producers | callable implementations | `ast_local` | `source_metrics` |
| `nested_complexity` | native AST metric producers | callable implementations | `structural_metric` | `source_metrics` |
| `random_for_security` | javascript, jsx, typescript, tsx | callable implementations | `ast_local` | `source_metrics` |
| `recently_grew` | indexed graph languages | callable implementations | `graph_supported` | `previous_generation` |
| `secrets_handling` | native AST metric producers | callable implementations | `lexical_heuristic` | `source_metrics` |
| `sql_string_concat` | javascript, jsx, typescript, tsx | callable implementations | `ast_local` | `source_metrics` |
| `stale_doc` | native AST metric producers | constants | `ast_local` | `source_metrics` |
| `sync_io_in_async` | javascript, jsx, typescript, tsx | callable implementations | `ast_local` | `source_metrics` |
| `ts_any_cast` | typescript, tsx | callable implementations | `lexical_heuristic` | `source_metrics` |
| `ts_ignore_suppression` | typescript, tsx | callable implementations | `lexical_heuristic` | `source_metrics` |
| `unresolved_reference_pressure` | indexed graph languages | production declarations | `graph_supported` | `graph` |
| `unsafe_json_parse` | javascript, jsx, typescript, tsx | callable implementations | `ast_local` | `source_metrics` |
| `unused_export` | indexed graph languages | production declarations | `graph_supported` | `graph` |

An evaluated population with zero findings means no configured rule threshold
was met in that population. It is not comprehensive security coverage, formal
proof, or authorization to remove code. Unsupported scopes and missing optional
inputs remain explicit. Embeddings are optional for clone analysis; model-based
dead-code judgment is a separate advisory workflow.

Source-local rules share formulas, eligibility and severity through
`codevetra-domain::biomarkers::SOURCE_RULES`. Source comparison uses those same
rules and omits informational findings; it explicitly excludes graph, history
and coverage analysis. Correctness and safety occurrences have no function-size
minimum. The `magic_number` maintainability rule retains its five-owned-line
noise-control policy. Declaration and framework-parameter abstentions remain.

JavaScript call-scoped checks recognize conventional unshadowed names and bounded
direct import shapes. JSON parses require a containing try body with a catch;
a separate try, a comment, or an identifier containing `try` is insufficient.
Timeout/abort configuration belongs to the particular request. Environment
validation requires a direct applicable Zod parse with a recognized schema,
including an immutable local schema binding. Dynamic aliases, arbitrary client
configuration and whole-program value flow remain unresolved risk candidates
or unsupported call identities, rather than proof of safety. TypeScript casts
and suppressions remain labeled lexical heuristics.

Call-scoped findings retain the enclosing symbol range and separate operation
locations. Coordinates use half-open UTF-8 byte ranges, one-based lines and
zero-based byte columns. At most sixteen sites per detector are retained;
`totalCount` preserves the complete admitted count and `truncated` identifies
omitted sites. Detectors without exact sites explicitly report symbol precision.
No source expression or literal is stored in operation-location evidence.

Finding deltas add `worsened`, `improved` and `ambiguous` alongside `introduced`,
`cleared` and unchanged `carried`. Changed findings retain before/after metrics,
severity and locations; line-only movement is not a risk transition. Duplicate
symbol identities abstain from matching. Both sides are evaluated by the same
reported `findingsContract`; an unavailable/failed source side is skipped.

## Evidence contract

Each finding carries its detector, severity, metric name/value, threshold,
symbol/file identity, generation, and graph pressure used for ranking. Findings
are filtered in native storage before the response cap. Rollup mode is untruncated;
ranked mode returns an exact pre-limit count and explicit truncation.

Thresholds and source-local eligibility live in
`crates/codevetra-domain/src/biomarkers.rs`. Native project-dependent rules live
under `crates/codevetra-db/src/insights/native/findings/`; `illegal_import`
uses `crates/codevetra-agent/src/layering.rs`. Extraction metrics are produced
under `crates/codevetra-extract/src/walk/`. Source-rule contract changes invalidate
the persisted finding relation; extraction changes also advance generation freshness.

All biomarker detectors operate on production symbol documents. Files in a
modeled test/fixture path and Rust declarations owned by `#[cfg(test)]`, a test
attribute, or an inline test module are published as test documents and stay
queryable, but do not enter the production finding population.

## Detector rules

Detector-specific eligibility and abstention rules, in catalog order.

### Size and complexity rules

**`large_method` and `brain_method`.** `large_method` and the size component
of `brain_method` use AST-owned code lines. Comment blocks and opaque multiline
literals count once, and nested callable bodies belong to their own symbols.
Static JSX tags, attributes, and text are presentation scaffolding; embedded
JSX expressions still contribute their executable syntax. Physical source spans
remain the navigation and history boundary.

**`nested_complexity`.** Direct `else if` and `elif` branches are treated as a
flat decision ladder. They still add cyclomatic branches; a nested `if` inside
an `else` block still increases depth.

**`long_parameter_list`.** Counts caller-supplied parameters, excluding an
explicit language receiver such as Rust `self`, TypeScript's erased `this`
parameter, and conventional Python method `self`/`cls` receivers.
Framework-owned route and entry-point signatures reuse the same convention
classification as `unused_export` and abstain; an ordinary authored function
remains eligible.

**`god_class`.** Measures production behavioral methods rather than accessors
or test-only helpers. A method contributes to the size metric only when it owns
at least five code lines, and a container must also own at least five methods
with cyclomatic complexity of three or more. This keeps record accessors,
settings objects, and fluent request builders out of the finding population
while still surfacing stateful containers that combine a broad API with
substantial logic.

### Maintainability rules

**`magic_number`.** Normalizes language numeric suffixes before applying the
benign 0/1/2 rules, so typed spellings such as Rust `0_u32` retain their
numeric meaning.

In JavaScript and TypeScript, decimal integers from 100 through 599 are
recognized in HTTP status properties, member comparisons and assignments,
response setters, supported redirect and response helpers, and arguments bound
to a same-file `status` or `statusCode` parameter. The same integers still
count in arithmetic, in other argument positions and in unresolved callbacks.

**`hardcoded_url`.** Context classified:

- Request/client destinations and values assigned to endpoint-like
  configuration are actionable and expose `request_destination`,
  `service_configuration`, or `mixed_endpoint_use` in their detail.
- Form placeholders, navigation/documentation links, presentation or vendor
  asset `src` values, URL-validation examples, and plain data literals abstain.
- The response includes request/configuration/presentation counts so an agent
  can explain the classification instead of treating every URL-shaped string
  as a deployment endpoint.

**`stale_doc`.** Compares declaration values only with documentation that
makes an explicit value claim through a cue such as `default`, `limit`,
`threshold`, or an equivalent assignment phrase. Illustrative numbers without
such a cue abstain.

**`unused_export`.** Deliberately conservative at external boundaries:

- Explicit public API declarations and files modeled as test/fixture sources
  are not claimed unused merely because the indexed checkout cannot contain
  their outside consumer.
- Internal/module exports are actionable only with no credible incoming use;
  one resolved type-only or runtime consumer is enough to abstain. Use rooted
  in another exported declaration in the same file also counts, covering
  schema, configuration, and ORM object assembly.
- Declaration-only type members never enter the export finding population.
- Ambiguous targetless receiver calls conservatively count as potential
  incoming use for any same-named non-private exported method; static member
  calls and literal static subscript keys retain that evidence while computed
  dynamic keys abstain.
- A Rust call through a local closure or function pointer carries
  `native-rust-local-call`. A local `read()` therefore leaves an unused
  `pub(crate)` method named `read` eligible for a finding in another file.
- Framework-owned exports retain their convention-specific entry-point rules,
  including methods in `*.config.*` objects and default-export platform
  handlers such as `fetch`, `scheduled`, `queue`, `email`, `alarm`, and
  WebSocket callbacks.
- React `lazy(() => import(...))` records a default consumer, and TypeScript
  `typeof` queries retain typed value-consumer edges.
- Python's implicit module visibility is not explicit export intent, so Python
  declarations currently abstain from confident `unused_export` findings.

### Correctness and performance rules

**`empty_catch`.** A catch containing only a comment with a letter or digit
records a documented swallow. Bare catches, punctuation-only comments and
bare returns still count as empty catches.

**`agent_debug_log`.** Application logger calls retain their ordinary meaning.
An exported logging adapter whose sole operation writes its event parameter
through `console.log(JSON.stringify(event))` qualifies when a resolved call
from another file establishes its use. An exported logger's level methods
can establish that role locally. Source-only comparisons keep unverified
standalone adapters visible. Ad-hoc payloads, multiple console arguments,
`console.debug` and `debugger` still count.

**`forof_await`.** Specific to JavaScript-family `for ... of` loops whose own
body contains an `await`.

- Rust and other language loops, `for ... in`, `for await ... of`, nested
  callbacks, and nested loops do not contribute to the enclosing loop's metric.
- It also abstains when an awaited assignment feeds the next iteration, when
  control can `break` or `return` after the await, or when the loop contains
  the explicit `codevetra: serial-await` intent marker.
- A finding therefore represents independent iterations with no detected
  ordering dependency; detail reports the awaited-expression ownership and each
  abstention category.

### Security rules

**`secrets_handling`.** Retains a nonzero privacy-safe evidence mask for
sensitive identifiers and cryptographic handling, but that evidence alone is
not actionable.

- Finding eligibility additionally requires literal secret material, an
  environment-secret read, or an exposure operation such as logging the
  sensitive value.
- Environment access and exposure must contain the sensitive identifier in
  that same AST expression boundary; unrelated identifiers and log calls
  elsewhere in the symbol do not qualify.
- The evidence score and actionable classification remain separate persisted
  facts.

**`sql_string_concat`.** Requires dynamic text and a statement-shaped keyword
pair: `INSERT ... INTO`, `UPDATE ... SET`, or `DELETE ... FROM`.
`SELECT ... FROM` additionally needs SQL punctuation (`*`, `,`, `;`, or `=`) or
a downstream clause such as `WHERE`, `JOIN`, `GROUP`, `ORDER`, `LIMIT`,
`OFFSET`, or `HAVING`. Presentation prose such as an accessibility label
containing “select ... from” therefore abstains.

String literals, template substitutions and additions made entirely from
immutable string bindings produce no site. Indexed findings can also prove
named relative imports from a unique constant string export. Source-only
comparisons keep unverified imports visible. Parameters, mutable bindings,
property reads, calls, missing imports and exhausted proofs remain actionable.

### Evidence and architecture rules

**`high_fan_out`.** Measures distinct resolved target symbols.

- Repeated sites to the same dependency, recursive self-edges, and targets
  already owned through a direct `contains` edge do not inflate the finding.
  Calls to sibling or external symbols remain dependencies.
- Detail groups dependencies into calls, modules, types, composition, data
  flow, and other edges.
- Cohesive functions that only assemble and return a facade of focused
  one-call delegates abstain; mixed orchestration remains actionable.
- The rule applies to executable and container symbols, not declarative
  constant tables or framework-owned convention exports.

**`unresolved_reference_pressure`.** CodeVetra graph-resolution coverage, not
a compiler diagnostic. Its detail sets `compilerDiagnostic: false` and directs
the caller to confirm source correctness with the language toolchain before an
edit. It counts unresolved references that could still denote project
declarations.

- Expected macro-expansion, dynamic receiver, Rust local-call, member-access,
  language-intrinsic (including Python built-ins), explicit non-local import,
  shell-command, and manifest-dependency boundaries retain distinct unresolved
  provenance but do not inflate that project-actionable metric.
- Python receiver calls remain targetless dynamic-dispatch evidence.
- Static embedded-SQL table references resolve to indexed SQL declarations when
  possible; otherwise their typed read/write/DDL provenance remains an explicit
  external-schema boundary rather than project-code symbol pressure.
- Relative and project-local imports stay actionable.
- TypeScript declarations bind their own type parameters. Conditional
  `infer` names bind the true branch and mapped keys bind the remapping
  and value types. Out-of-scope names stay eligible for resolution.
- Shell calls can bind through a top-level literal `source` or `.` load,
  including the quoted `"$(dirname "$0")/lib/steps.sh"` spelling. That
  spelling selects the path relative to an entry script. Known sourced
  libraries inherit the caller's `$0` and abstain. A shadowed `dirname`,
  dynamic suffix or arbitrary command substitution also supplies no target.
- The references remain queryable; this classification does not fabricate a
  target or convert ambiguity into a resolved edge.

## Duplicate-code tiers

Duplicate analysis distinguishes:

1. exact normalized body copies;
2. identifier/literal-normalized shape clones;
3. optional wider partial clones (`duplicateCodePartialClones: true`);
4. generation/model-scoped semantic peers when matching embeddings exist.

- **Allowlist.** Path globs in `duplicateCodeAllowlist` exempt deliberate
  generated/vendor copies.
- **Identifier overlap.** Identifier/literal-normalized and partial candidates
  additionally need a privacy-safe identifier-fingerprint overlap. Cross-file
  candidates use a strict overlap floor; same-file candidates may use their
  shared module context with a smaller but nonzero overlap. Cross-domain
  shapes with renamed callees therefore abstain.
- **Provenance.** The selected tier, peer provenance, line floor, and class
  members remain visible so a semantic resemblance is never presented as an
  exact duplicate.

<details>
<summary>Details: clone-class representatives and sizes</summary>

Each class emits one representative finding with `recordScope: clone_class`;
partial-clone representatives and class sizes come from the complete in-memory
overlap component rather than the bounded ten-peer display list. Semantic
representatives, class sizes, maximum scores, and bounded member lists come
from a current-generation connected component rather than a local-neighbor
minimum. Symmetric per-member rows are suppressed.

</details>

## Privacy and safety

Extraction stores privacy-safe metrics and category masks, not secret literals.
Signatures/search documents reject literal-bearing or credential-shaped values.

> [!IMPORTANT]
> Findings point an agent to exact source it must inspect; they are not proof
> of a vulnerability, dead code, or safe automated edit.

Use:

```sh
codevetra biomarkers --help
codevetra admin biomarkers-refresh --help
codevetra review agent-audit --help
codevetra hotspots --help
codevetra coverage --help
codevetra dead-code --help
```

MCP mirrors are `codevetra_biomarkers`, `codevetra_review`,
`codevetra_hotspots`, `codevetra_coverage`, and `codevetra_dead_code`; the
`codevetra_admin` `biomarkers-refresh` action mirrors the admin refresh.
