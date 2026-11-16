# Decl Documentation

**Describe your data.** Decl is a semantic modeling language for structured
data: types, values, relationships, constraints, and diagnostics in one
executable model.

Start with [Why Decl](guide/00_why_decl.md), follow the
[Service Graph walkthrough](guide/01_overview_by_example.md), then explore
[identity and relationships](guide/06_identity_and_relationships.md) and the
[hardware interconnect](examples/01_interconnect.decl). The
[positioning document](design/04_positioning.md) records the four core messages
and the evidence behind them. The specification below owns the exact rules.

**Status: v0.4.6 (2026-09-08)** — v0.1 frozen 2026-08-31, revised through
the v0.2 cycle (D31–D33, D29 amended, clarifications), v0.3 (member
kinds read off `?` and `= e` with no `const` in record bodies, D4
amended; hidden members `x$ = e`, D34), v0.4: rendering is
tooling, declared in the module with `@render` (D35; the E7xxx band,
documents in YAML), then v0.4.1: a record flows into a map (D36) and
v0.4.2: `$referrers` answers in rounds (D26 amended), v0.4.3: `std.array`
grows `sort` / `sort_by` / `unique` / `reverse`, v0.4.4: a computed
document binds at its site (D31 amended), v0.4.5: discrimination is
hierarchical (D11 amended), v0.4.6: a `match` subject is a value
position (D26 amended) — see
[REVISIONS.md](REVISIONS.md). The normative specification below is the
single source of truth for every implementation phase.

**Post-freeze changes are revisions**: a change touches the design
charter (a new or amended decision), every affected chapter, and
[REVISIONS.md](REVISIONS.md) — in one commit. Divergence between
charter and chapters remains a defect to fix on sight (§1.4).

## Index

### Design documents (why the language is shaped this way)

| Document | Description |
|---|---|
| [00. Vision and Background](design/00_vision.md) | Why this language exists: the config-language landscape, the agent-era turn, lessons and defect review from the previous Decl iteration, and the checklist of issues the new spec must resolve (informative) |
| [01. Design Requirements](design/01_requirements.md) | Goals, non-goals, capability requirements (describe / generate / validate / modules / tooling), the generality benchmark, and the quality bar — with the vision checklist promoted to requirements |
| [02. Design Decisions](design/02_design_decisions.md) | The charter: principles P1–P7, decisions D1–D36, the rejected-syntax table, the comprehensive example, vision-checklist traceability, and the revision-tracked decision log — spec chapters must not contradict it |
| [03. v0.2 Revision Candidates](design/03_v02_revision_candidates.md) | Findings from implementing Phases 2–4 and the Phase 5 real-world sweeps, adjudicated 2026-09-01 into revisions v0.1.4–v0.1.8 (the v0.2 cycle); each entry records its outcome |
| [04. Describe your data](design/04_positioning.md) | Current positioning: the four core messages, proof examples, documentation journey, and application boundaries (informative) |
| [05. Semantic Core Strategy](design/05_semantic_core_strategy.md) | Proposed core separation, host-language validator APIs, state-transition contracts, and AI/MCP integration; staged deliverables, exit criteria, risks, and decision gates (informative strategy draft) |
| [06. Stage 1: Semantic Core Separation](design/06_stage1_semantic_core.md) | Architecture boundary map across the three implementations, `decl-ir/v1` and Core API draft, compatibility risks, and the Service Graph vertical-slice plan (informative design draft) |
| [07. Stage 2: Schema and Validator Integration](design/07_stage2_schema_integration.md) | Canonical TypeBox-style data-first `Type.*` schema descriptors, language-neutral portable expressions (syntax- and parser-free symbolic `Expr`), bidirectional type/constraint/instance/reference dependency inspection (`dependencies` / `traceDependencies`), `@doc`/`@deprecated` metadata channel, multi-boundary semantic loss policies and `x-decl-*` round-trip/hybrid coverage, Standard Schema v1 / Python `@dataclass` / Rust `serde` adapters, structural fast path, and the Work Package F comparison protocol (informative design draft) |
| [08. Stage 3: State Transitions and Temporal Semantics](design/08_stage3_state_transitions.md) | Layered portable transition contracts (`decl-transition/v1`) over immutable snapshots, persistent entity identity and identity-aware `ref<T>` diffing across moves/reorderings, relational vs deterministic transition semantics, 6-phase pre/postcondition and invariant checking, 3-way semantic conflict detection, and pure host state/workflow adapters (informative design draft) |
| [09. Stage 4: AI Agents and MCP Integration](design/09_stage4_mcp_agent_tools.md) | Parser-free `AgentWorkspace`, transport-neutral `McpServerCore`, and `decl mcp` stdio host exposing `model_*`, `model_explain`, `model_impact`, and `transition_*` contracts alongside `OpenAI`/`Anthropic`/`MCP` tool adapters, orthogonal rule/data/extension/secret `AuthorityPolicy` permissions, structural rule-weakening detection, and a deterministic SHA-256 hash-chained audit trail (informative design draft) |

### Language specification (normative — the single source of truth)

| Chapter | Contents |
|---|---|
| [01. Introduction](specification/01_introduction.md) | What Decl is, core concepts, authority and precedence, conformance, chapter map |
| [02. Lexical Structure](specification/02_lexical.md) | Source text, comments, identifiers, keywords, literals, separators, operators |
| [03. Type System](specification/03_types.md) | All type forms, dimensions/units, subsumption (⊑), assignability, uninhabited types |
| [04. Expressions](specification/04_expressions.md) | Operator precedence, arithmetic and numeric safety, `match`, comprehensions, absence, pipeline, `with` |
| [05. Declarations and Schemas](specification/05_declarations.md) | `const`/`func`/`type`/`output`/`input`, the four member kinds and hidden members, constraint-member placement, inheritance, annotations |
| [06. Constraints and Diagnostics](specification/06_constraints.md) | `assert`/`when`, `diagnostic` templates, type-level `else`, severities, invalidation and root-cause reporting, paths and ordering |
| [07. Relationships](specification/07_relationships.md) | Composition vs reference, canonical paths and their order, context variables, reference construction and integrity, `$referrers` |
| [08. Modules and Packages](specification/08_modules.md) | Exports/imports/re-export, provenance rules, `decl.toml`, the lock file, multi-module evaluation |
| [09. Evaluation Semantics](specification/09_semantics.md) | Pipeline, dependency graph, laziness, determinism and numeric rules, invalidation, partial evaluation, termination |
| [10. Data Interchange](specification/10_interchange.md) | Input binding, serialization policy, canonical JSON text, total round-trip idempotence, JSON-only scope |
| [11. Grammar](specification/11_grammar.md) | The formal grammar (EBNF): declarations, types, members, expressions, data documents, disambiguation notes — wins over prose on conflict |
| [12. Errors and Diagnostic Codes](specification/12_errors.md) | Code scheme and bands, machine-readable report format, ordering and conformance scope, the append-only registry |
| [13. Standard Library](specification/13_stdlib.md) | The complete `std.*` surface: array/math/int/float/string/object/map functions, the SI unit catalog, reserved `std.graph` |

### Guide (informative)

| Document | Description |
|---|---|
| [Why Decl](guide/00_why_decl.md) | Describe your data: one semantic model, tree structure and graph relationships, identity, and a small deterministic core |
| [Decl by Example](guide/01_overview_by_example.md) | One scenario end to end — describe → generate → validate — with the evaluated JSON and the diagnostics it produces |
| [Validating Documents](guide/02_validating_documents.md) | Tutorial: a machine inventory schema, a document that passes and one that does not, and how to read the report — root causes, paths, severities |
| [Generating Configuration](guide/03_generating_configuration.md) | Tutorial: a cluster laid out by a constructor function and a comprehension, summarized by derived members, and re-layered with `with` |
| [Quantities and Units](guide/04_quantities_and_units.md) | Tutorial: dimensions and units of your own, quantity arithmetic, and documents that speak in kilometres and hours |
| [Modules and Packages](guide/05_modules_and_packages.md) | Tutorial: the service-graph example split across three modules, and a package with a manifest, a dependency, and a lock file |
| [Identity and relationships](guide/06_identity_and_relationships.md) | Runnable proof of equal content and distinct reference targets; canonical-place identity, integrity, and reverse queries |
| [Using the semantic model](guide/07_using_the_model.md) | Decl for AI agents and conceptual models: applications of current capabilities, their boundaries, and evidence before expansion |

### Tooling (informative)

| Document | Description |
|---|---|
| [01. Command line](tooling/01_cli.md) | `decl check` / `evaluate` / `validate` / `fmt`: universes, `--input` / `--output`, diagnostics and the `--json` report, exit codes |
| [02. REPL](tooling/02_repl.md) | `decl repl`: a session over the evaluation universe — bare expressions as partial evaluation, session outputs, document edits with exact undo/redo, incremental re-evaluation, and the commands that mirror the CLI verbs |
| [03. Language server](tooling/03_lsp.md) | `decl-lsp`: the server's capabilities, one by one — diagnostics, hover, completion, navigation, hierarchies, rename, code actions, hints, lenses, semantic tokens, workspaces |
| [04. Editor extensions](tooling/04_extension.md) | `vscode-decl` and `zed-decl`: the editor faces of the server and the REPL — VS Code's language contribution, server management, live output preview, bound inputs, trace view, tasks, Test Explorer, and web extension; Zed's grammar, queries, runnables, and server pointer; other editors |
| [05. Renderer](tooling/05_render.md) | `@render`, documents in YAML, `--format` / `--indent`, and the template dialect implemented three times: the form a module declares for its outputs, as tooling (delivered, Phase 10) |
| [06. AI agents and MCP](tooling/06_mcp.md) | `decl mcp` and `AgentWorkspace`: MCP JSON-RPC 2.0 over stdio and in-memory transports, OpenAI/Anthropic/MCP tool schemas, `model_explain` and `model_impact` repair loops, `transition_check`/`transition_apply` gates, orthogonal `AuthorityPolicy` permissions, anti-rule-weakening checks, and SHA-256 hash-chained audit logs |
| [Development handbook](DEVELOPMENT.md) | How the repository is set up and worked on: layout and configuration files, toolchains and versions, getting started, building and testing, quality tools, CI, releases, editors, conventions |
| [Performance](PERFORMANCE.md) | What the implementations do to avoid work, current figures and remaining boundaries, how to measure, the Rust runtime representation and its opt-in diagnostics, the measured history through 2026-09-10, and the dated record of the investigation since (sections 1 to 51) |
| [Reproducible performance comparisons](../tests/benchmarks/COMPARE.md) | Frozen experiment manifests, output contracts, serial paired measurements, failure handling, and efficient iteration records |

### Models and examples

| Document | Description |
|---|---|
| [examples/](examples/README.md) | Service Graph and Hardware Interconnect evidence, runnable examples, comparison criteria, and the original desk-check findings |
