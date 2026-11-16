# Decl Semantic Core Strategy

Status: adopted architecture strategy (Work Packages A–I delivered 2026-11-16; originated 2026-10-24).
Adapted from `Decl_Semantic_Core_Strategy.docx` for the Decl project.

Develop Decl into a portable semantic modeling, evaluation, and validation
engine for structured data. Keep Decl Lang as a declarative frontend and let
TypeScript, Python, and Rust libraries define models with the same semantics.
The proposed sequence is to separate the Semantic Core, establish practical
schema and validator integrations, then explore contracts between immutable
states. AI and MCP integrations expose that model through tools.

This is an informative product and architecture strategy, not a normative
language revision. Technical Work Packages A–I (Stages 1–4) are now delivered
across all three implementations ([§11.1](#111-implementation-record-work-packages-ai)),
while the commercial hypotheses in §9 remain empirical. The
[specification](../specification/01_introduction.md) remains normative, and
[ROADMAP.md](../../ROADMAP.md) owns implementation phases and their status.
**Stages 1–4 below are strategy stages, not Roadmap Phases 1–4.** A change to
language semantics must update the [design charter](02_design_decisions.md),
every affected specification chapter, and [REVISIONS.md](../REVISIONS.md)
together.

## 1 Purpose and strategic hypotheses

The objective is a language-neutral engine for the meaning of structured data,
with Decl syntax and host-language APIs as ways to access it. A network on chip
(NoC) is one useful demonstration of the model; it does not define the product's
industry or introduce domain-specific core keywords.

The strategy rests on hypotheses to test:

- **Technical:** one model of types, values, ownership, entity identity,
  references, derived values, constraints, and diagnostics can reduce the
  inconsistencies that arise when those rules are spread across codebases.
- **Adoption:** familiar schema and validator APIs can lower the cost of entry
  compared with requiring users to learn a new syntax first.
- **Differentiation:** relationships, derived meaning, constraints, and
  root-cause diagnostics under one semantics can offer value beyond field checks.
- **Expansion:** relations between immutable snapshots can support transition
  specification and validation. Scheduling, asynchronous effects, and reactive
  user interfaces remain separate concerns.
- **Commercial:** demand and competitive advantage must be demonstrated through
  compatibility, performance, validation quality, and integration cost. Technical
  feasibility alone does not establish willingness to pay.

## 2 Existing assets and proposed work

Decl already has a TypeScript reference implementation, native Rust and Python
implementations, a shared tree-sitter grammar, CLI, LSP, formatter, REPL,
rendering tools, library APIs, and shared conformance corpora. The
[parity harness](../../tests/README.md) compares observable results and
diagnostics across the three implementations.

The specification defines typed references through `ref<T>`, tree ownership
distinct from graph relationships, reverse queries through `$referrers`,
defaults and derived members, constraints, stable diagnostic identifiers, and
dependency-driven lazy evaluation. The language is designed to be pure,
deterministic, and terminating. The [performance record](../PERFORMANCE.md)
documents measurements and limitations; it does not establish competitive
benchmark results for this strategy.

| Area | Existing foundation | Work still to design or demonstrate |
|---|---|---|
| Shared semantics | Parallel evaluation engines and APIs in three languages | An explicit Semantic Core contract separated from syntax and host concerns |
| Model representation | Decl AST and internal type/value representations | Versioned portable semantic IR and model builders |
| Host-language use | Library APIs for Decl sources and lower-level engine access | Native schema definition and explicit host-type mappings |
| Competition | Conformance and performance measurement infrastructure | Equivalent-workload comparisons with schema and validator libraries |
| Temporal semantics | Immutable values and relationships within an evaluation universe | Transitions, preconditions, postconditions, invariants, and identity continuity between snapshots |
| Agent integration | LSP, diagnostics, and evaluation interfaces | Structured model queries and validation tools through interfaces such as MCP |

The existing [`decl-lang/core` entry](../../decl-ts/src/core.ts) is already
platform-neutral JavaScript and includes parser, AST, checker, evaluator, and
host abstractions. The proposed Semantic Core adds an explicit language-neutral
model contract; the existing entry name alone does not establish that contract.

## 3 Product identity and principles

The proposed product roles are:

- **Decl Core:** a portable semantic modeling and validation engine for
  structured data.
- **Decl Lang:** a declarative frontend for Decl Core.
- **Host libraries:** TypeScript, Python, and Rust APIs for defining and
  evaluating the same portable models.

Retain the [current positioning](04_positioning.md): “Describe your data.”
“Trees describe structure. Graphs describe relationships. Decl models both.”
“Values describe content. References preserve identity.”
“More semantics, not more programming.”

The design principles are:

1. **One semantics with multiple representations.** Decl Lang, builders, and
   adapters converge on a common semantic IR and preserve specified results
   and diagnostics.
2. **A small value model.** Keep JSON-friendly data structures without reducing
   references, types, and constraints to JSON Schema semantics. JSON and JSON
   Schema serve different purposes.
3. **Identity and relationships are preserved.** Equal-valued entities may be
   different reference targets. Ownership trees and reference graphs are distinct.
4. **Pure and deterministic evaluation.** Arbitrary host callbacks are not
   portable core operations. Any non-portable native extension is explicit
   and isolated.
5. **Consistent semantics and diagnostics.** Structural checks, derivation, and
   relationship constraints share a model and report causes, paths, identifiers,
   and severities.
6. **Compatibility from the start.** Separate the core incrementally while
   preserving existing Decl files, CLI behavior, and public APIs.
7. **Generality.** Domain rules belong in libraries. NoC, service topology, and
   API configuration are applications, not new core keywords.

## 4 Target architecture

### 4.1 Layers

```text
Applications / AI agents / Tooling
                  |
Decl Lang / TypeScript DSL / Python API / Rust API
                  |
Schema adapters / Domain libraries / Host bindings
                  |
Portable semantic model (IR)
                  |
Semantic Core specification and evaluation engine
                  |
Conforming implementations in TypeScript / Python / Rust
```

The priority is a shared semantic and IR contract. It does not require every
language to call one binary. The existing independent implementations can share
an IR contract and conformance corpus while retaining language-specific runtime
representations. Sharing implementation code for performance or distribution
reasons is a later architectural choice.

### 4.2 IR responsibilities

The IR is an executable model contract, not a new surface syntax. It needs to
represent values and types, records and collections, typed references and their
base paths, derived expressions, constraints, diagnostic definitions, and module
and dependency information.

Define versioning, canonicalization, serialization, validation on deserialization,
and forward/backward compatibility. Distinguish the exchange format from optimized
runtime representations: portability must not require converting every runtime
graph into JSON objects.

Preserve arbitrary-precision integers and the specified floating-point rules.
Using JavaScript numbers as the universal representation must not silently change
integer meaning, including values outside their exact range. Numeric behavior,
reference paths, and diagnostic formats require explicit decisions and tests.

### 4.3 Extension boundaries

| Extension | Layer | Examples | Portability rule |
|---|---|---|---|
| General semantic operations | Core | Equality, reference integrity, array and object constraints | Identical semantics in all three implementations |
| Portable domain rules | Domain library lowered to IR | Port-width matching, service connection rules | Portable when expressed in core operations |
| Host schema and type integration | Host adapter | TypeScript inference, Python models, Rust structs | Explicit mappings between host types and the common model |
| Host-specific functions and effects | Non-portable extension | Database queries, network access, arbitrary callbacks | Outside the default core, with permission and reproducibility limits exposed |

## 5 Stage 1 Separate the Semantic Core

### 5.1 Objective

Separate evaluation semantics from syntax, parsing, rendering, and the CLI so
external code can construct and evaluate models with types, relationships, and
constraints without a `.decl` file. This clarifies the boundary of existing
semantics rather than introducing another language.

### 5.2 Deliverables

- A Semantic Core specification covering types, values, ownership, references,
  identity, dependencies, constraints, diagnostics, and evaluation. Its normative
  definitions must remain aligned with the existing specification and revision
  process; it must not become a competing source of truth.
- Portable IR v1 with core structures, canonical form, versioning, and a
  deserialization and validation contract.
- A common builder and execution API contract. `defineModel`, `compile`,
  `validate`, `evaluate`, and `inspect` are proposed concepts, not settled names
  or newly available APIs.
- A frontend bridge from the existing Decl AST to IR that preserves behavior.
- Bindings for all three languages that support models without source files.
- Compatibility checks covering shared corpora and existing public API and CLI
  behavior.

### 5.3 Exit criteria

1. Equivalent models defined in Decl and each host API produce equivalent
   semantic IR, values, and constraint diagnostics under a documented comparison
   contract. Differences in source provenance must be handled explicitly.
2. Existing service graphs, configuration models, document generation, and
   hardware examples retain their behavior.
3. Host-specific functions cannot enter the portable core implicitly;
   non-portable extensions are identified explicitly in results.
4. Decisions and tests cover IR versions, numbers, reference paths, and diagnostics.
5. All three implementations pass their suites and the parity gate. Public API
   changes follow the compatibility policy.

API-model equivalence must not weaken existing command-line parity: the current
gate still compares exit codes, stdout, and stderr byte for byte, including
diagnostic field order and file tagging.

### 5.4 Work sequence

Map the current Core, Decl frontend, host adapters, domain libraries, and rendering
boundaries first. Add conformance cases that lock down the current specification
and behavior, then design the IR. Extract a small vertical slice in the TypeScript
reference and apply the same contract to Rust and Python. Observable behavior
changes land in all three implementations in one change, as required by
[`AGENTS.md`](../../AGENTS.md). A wholesale rewrite is not the default strategy.

## 6 Stage 2 Schema and validator integration

### 6.1 Objective

Provide familiar host-language APIs that cover common schema and validation use
cases, with relationships and derived meaning available when needed. Demonstrate
which uses can be replaced and which can interoperate before making broad
replacement claims.

### 6.2 Language priorities

| Language | Comparison candidates | Experience to evaluate | Proposed additional value |
|---|---|---|---|
| TypeScript | Zod, TypeBox, Typia, Effect Schema | Type inference, schema composition, parse/safeParse-style use, error paths, common interfaces | Typed references, entity relationships, derivation, semantic diagnostics |
| Python | Pydantic, msgspec | Type annotations, model integration, input validation, error reports | Relationship validation and shared model semantics with TypeScript and Rust |
| Rust | serde, schemars, validator, garde | Struct integration, schemas, constraints, typed errors | Cross-language model contracts and graph constraints |

Use TypeScript as the initial developer-experience reference without sacrificing
Python and Rust semantic equivalence. Reproducing every existing feature or
matching code-generation performance immediately is not a commitment. Consider
separate execution paths for simple structural checks and relationship/derived
evaluation when measurements justify them.

### 6.3 Compatibility scope to investigate

- Schema declarations, required/optional/nullable distinctions, composite types,
  and basic refinements, with explicit mappings to Decl semantics.
- Structural validation, error paths, typed diagnostics, and understandable messages.
- Bidirectional host-type mappings where supported, or documented one-way mappings.
- JSON Schema interchange with explicit loss reporting for relationships or other
  semantics it cannot represent.
- Ecosystem interfaces such as Standard Schema for TypeScript.
- Optional relationship constraints and derived values beyond basic validation.

These are adapter design requirements, not additions to the current language.
Integer precision, missing values versus host `undefined` or null values, unions,
and transformations require deliberate mappings rather than silent coercion.

### 6.4 Comparison experiments

| Dimension | Compare | Evidence required |
|---|---|---|
| Expressiveness | Types, schemas, custom rules, relationships, derivation | Equivalent requirements met and the amount of workaround code |
| Developer experience | Authoring effort, inference, error comprehension, IDE support | Changes needed in existing projects and realistic user workflows |
| Correctness | Valid, invalid, and boundary inputs; multiple errors; reference integrity | Agreement with fixed semantics and independent expected results |
| Performance | Throughput, p50/p95 latency, cold start, memory | Reproducible measurements with equivalent work, data, and environments |
| Distribution and integration | Package size, dependencies, browser/server use, type integration | Working integrations with representative frameworks |
| Portability | The same model in TypeScript, Python, and Rust | Defined value/diagnostic equivalence and explicit reporting of semantic differences |

Freeze baseline workloads before choosing acceptable performance costs. Do not
invent targets from unrelated measurements or compare plain field validation
with full graph-constraint evaluation as though they were the same task. Use the
[performance comparison protocol](../../tests/benchmarks/COMPARE.md) for
reproducible experiments. Correctness comes before timing conclusions.

### 6.5 Exit criteria

1. Each language supports basic validator scenarios without file-based Decl.
2. Examples cover both ordinary type checks and relationships/derivation, with
   accurate comparisons of capabilities and limitations.
3. Representative workloads have reproducible, correctness-checked benchmarks.
4. Host-type mapping limits are documented and handled explicitly.
5. Diagnostic and error contracts work with the selected integration interfaces.

## 7 Stage 3 State transitions and temporal semantics

### 7.1 Objective

Extend the snapshot model with relations between immutable states. Validate each
state using existing structural, reference, and constraint rules, then check the
contract between the before and after states.

```text
State S_t + Event E_t --[Transition contract]--> State S_(t+1)

validate(S_t)
validate(S_(t+1))
check precondition(S_t, E_t)
check postcondition(S_t, E_t, S_(t+1))
check invariants(S_t, S_(t+1))
```

A transition relation can admit a set of next states. A deterministic transition
function computes exactly one next state and is a special case. Keep their
specification, computation, and validation contracts distinct.

### 7.2 Initial scope

- Explicit contracts connecting current and next states.
- Events or inputs, preconditions, postconditions, and state invariants.
- Checks of relationships, derived values, and constraints affected by a change.
- Failure diagnostics identifying causes, paths in both states, and violated rules.
- Pure interfaces for integration with host state-management and workflow engines.

Initial non-goals are network I/O, asynchronous scheduling, a full effect runtime
for errors/resources/concurrency, direct replacement of React subscription
engines, complete CRDT merge algorithms, and unrestricted temporal logic or
liveness proofs of the scope explored by tools such as TLA+. Propose separate
layers only when concrete requirements justify them.

### 7.3 Design questions

| Question | Required decision |
|---|---|
| Identity across states | Distinguish persistent domain IDs from snapshot-local canonical paths; define mappings across moves and reordering |
| Purity | Separate effects performed by the host from transition meaning checked by the core |
| Change scope | Establish that incremental evaluation preserves meaning in the temporal model |
| Concurrent changes | Define serialization, conflict, and merge policies separately; a time index alone does not provide CRDT properties |
| Verifiable properties | Distinguish single-transition safety, multi-step safety, and eventuality or liveness |

### 7.4 Ecosystem relationship

Evaluate integration with schema transformations, effect runtimes, state-machine
tools such as XState, and state stores such as Zustand or Jotai as separate
concerns. A representation transformation is not itself a temporal transition,
and checking a transition contract does not supply scheduling or subscriptions.
Start with complementary model and transition contracts; consider partial
replacement only where validation, transition computation, or integration
actually eliminates duplicated work.

### 7.5 Exit criteria

1. Transition contracts have a language-neutral IR and equivalent validation in
   all three implementations.
2. Allowed and forbidden transitions, pre/postconditions, and relationship
   invariants produce the expected success results and diagnostics.
3. Cross-state entity identity and change-tracking rules are documented and tested.
4. The pure transition core runs without external effects, with working examples
   of host-library adapters.

## 8 AI agents and MCP

MCP is an interface for tool access, not the location of Decl's semantics. Expose
types, relationships, constraints, and diagnostics as structured tools so agents
can inspect and validate generated models and proposed edits.

### 8.1 Candidate tool contracts

| Proposed tool | Purpose | Result |
|---|---|---|
| `model.describe` | Inspect types, relationships, and constraints | Versioned model summary and schema |
| `model.validate` | Validate structural and semantic consistency | Status and structured diagnostics |
| `model.evaluate` | Compute derived values and normalized output | Resolved values and diagnostics |
| `model.explain` | Explain a violation and its paths | Rule identifiers, related paths, dependencies |
| `model.impact` | Find values and constraints affected by a change | Impact scope and required checks |
| `transition.check` | Validate a proposed state change | Transition result and violated contracts |

These names are examples, not published APIs. `model.impact` depends on a public
dependency-information contract; `transition.check` depends on Stage 3 semantics.

### 8.2 Validation and authority

Agent-written implementations and tests can share the same misunderstanding.
Keeping model rules as a separate contract and returning machine-readable
diagnostics can provide an independent check in a generate–validate–repair loop.
A wrong specification still gives wrong assurance; Decl does not automatically
prove an implementation in Rust or RTL correct.

Define permissions for changing rules, changing data, invoking external functions,
and accessing secrets separately. Rule changes need an audit trail so an agent
cannot silently weaken the validation criteria merely to make generated data pass.

## 9 Competitive and commercial hypotheses

The entry point is a host-language library with familiar schema and validator
workflows. The technical center is one executable semantic model for structure,
identity, relationships, computation, constraints, and diagnostics. Potential
extensions include transitions, multiple execution environments, and agent tools.

The hypothesis is reduced integration and maintenance cost from preserving the
same model across languages. Individual capabilities are not proof of uniqueness:
comparisons must account for custom refinements, transformations, graph checks,
and state-machine behavior available through other tools and host code.

Familiar validation use cases may make the product easier to explain, but free
alternatives and switching costs remain significant. Installation counts for a
new language do not establish a business. Measure integration effort, maintenance,
diagnostic time, and duplicated cross-language implementation work.

Possible business models include an open-source core with enterprise integration
and support, advanced model-management and validation tools, and organizational
contract-checking pipelines. These remain hypotheses until customer interviews,
real use, and willingness-to-pay evidence support them.

Comparisons should answer:

- How much complexity does Decl add to ordinary schema and constraint authoring?
- How much separate code disappears when relationships and derived values are used?
- Does TypeScript/Python/Rust equivalence reduce real collaboration or operating costs?
- Do diagnostics help agents identify and repair bad references and contradictions?
- Is the time and memory overhead acceptable for ordinary validator workloads?

## 10 Risks and responses

| Risk | Consequence | Response |
|---|---|---|
| Regression during core extraction | Existing workflows deteriorate | Preserve corpora, goldens, and parity before incremental separation |
| Poor simple-validation performance | Stage 2 adoption fails | Measure simple-check paths, compilation, and caching under equivalent workloads |
| Conflicting host-type semantics | Portability is lost | Document integer/float, absent/null, union, and reference mappings |
| Arbitrary native callbacks | Determinism and reproducibility are lost | Separate portable IR from explicit opt-in non-portable extensions |
| Path-based identity across states | Incorrect snapshot comparisons | Specify persistent IDs separately from snapshot paths in Stage 3 |
| Temporal scope expansion | Excessive core complexity | Begin with transition contracts; keep effect execution and temporal logic separate |
| Feature lists used as competitive proof | Weak or misleading claims | Compare equivalent scenarios, errors, performance, and integration cost |
| Agents weakening validation rules | Loss of trust in results | Separate rule and data permissions and retain audit records |

## 11 Work packages and decision gates

This sequence describes proposed dependencies; it does not assign release dates
or alter the roadmap's completed phase statuses.

| Order | Work package | Deliverable | Gate |
|---|---|---|---|
| A | Classify the current implementation | Core/frontend/adapter/domain boundary map | Existing semantics and compatibility baseline established |
| B | Define IR and API contracts | Portable IR draft, diagnostic, numeric, and identity policies | One model can be represented through multiple frontends |
| C | Build the Stage 1 vertical slice in the reference | Decl → IR → Core and TypeScript API → IR → Core | Existing behavior and diagnostics preserved |
| D | Match Rust and Python | Shared conformance and API tests | Three implementations agree before behavior changes land |
| E | Develop Stage 2 library surfaces | Language builders, schema adapters, examples | Basic validator use cases satisfied |
| F | Demonstrate competitive results | Correctness, usability, and performance comparisons | Concrete benefits and limits recorded |
| G | Review Stage 3 semantics | Snapshot, transition, and identity design | Purity and determinism remain supportable |
| H | Implement transitions and integration | Checks, diagnostics, host adapters | Transition conformance and integration cases pass |
| I | Expose MCP and agent interfaces | Tool contracts and describe/validate/repair workflows | Appropriate permissions, reproducibility, and diagnostic quality |

### 11.1 Implementation record (Work Packages A–I)

All technical work packages and decision gates A–I have been designed, implemented across `decl-ts`, `decl-rs`, and `decl-py` with zero new mandatory dependencies, and verified byte-identical under `tests/parity/differential.py` (`make verify`):

- **A–D (Stage 1 — Semantic Core & `decl-ir/v1`):** [06. Stage 1: Semantic Core Separation](06_stage1_semantic_core.md), portable `ir` + `core_model` separation, `CompiledModel`, lossless `CoreValue` JSON boundary, and `tests/ir/` parity corpus.
- **E–F (Stage 2 — Schema, JSON Schema 2020-12, Dependency Graphs & Validator Benchmarks):** [07. Stage 2: Schema and Validator Integration](07_stage2_schema_integration.md), `schema` (`Type.*`, `Expr`, `TypeCompiler`, structural fast path, host adapters) + `json_schema` bidirectional bridges, `tests/schema/` corpus, and cross-language benchmark measurements in [Performance](../PERFORMANCE.md#50-stage-2-schema-validators-and-cross-library-comparisons-2026-11-15).
- **G–H (Stage 3 — State Transitions, Persistent Identity, 3-Way Merge & Host Adapters):** [08. Stage 3: State Transitions and Temporal Semantics](08_stage3_state_transitions.md), `decl-transition/v1` contracts, identity-aware `StateDiff` with stuttering detection, 6-phase execution + `frame` policies, 3-way `checkConcurrentMerge`, pure reducers/guards/updaters, `tests/transition/` corpus, and incremental benchmarks in [Performance](../PERFORMANCE.md#51-stage-3-state-transitions-and-incremental-stuttering-skip-benchmarks-2026-11-15).
- **I (Stage 4 — AI Agent Workspace, Authority & Anti-Weakening Gates, Audit Chain & MCP):** [09. Stage 4: AI Agents and MCP Integration](09_stage4_mcp_agent_tools.md), [AI agents and MCP](../tooling/06_mcp.md), `AgentWorkspace`, orthogonal `AuthorityPolicy` permissions + `computeRuleDelta` anti-rule-weakening gate, SHA-256 `AuditRecord` chain, `McpServerCore` + `decl mcp` stdio host, and `tests/mcp/` (`== mcp:` + `== mcp-stdio:`) parity.

Notice this implementation record closes the technical/engineering gates A–I under repository verification; the commercial and willingness-to-pay hypotheses in §9 remain empirical product questions outside conformance testing.

The first proposed work is a boundary analysis and a minimal Core/IR contract.
It precedes new public builders or temporal features. TypeScript-first work in
C and the faithful ports in D follow the repository's rule that observable
behavior changes land together. `make verify` remains the compatibility gate.

## 12 Proposed follow-up design brief

This brief is retained from the source plan as a candidate future task. It is
not an instruction to start implementation when reading or importing this document.

**Objective:** analyze the repository and prepare a design for Stage 1 Semantic
Core separation.

**Read first:** the root README and roadmap, design documents and specification,
the three implementation directories, and the shared tests.

**Tasks:**

1. Classify the current Core, Decl frontend, host adapters, domain libraries, and
   rendering boundaries by actual files and APIs.
2. Propose a common IR and core API contract that preserves types, numbers,
   references, derived values, constraints, diagnostics, and evaluation semantics.
3. Identify file, CLI, and library compatibility risks and the regression tests
   that cover them.
4. Define the smallest vertical slice, implementation sequence, and exit criteria.

**Constraints:** do not preemptively introduce domain keywords or temporal
semantics into Stage 1. Do not treat arbitrary host callbacks as portable
semantics. Preserve three-language parity and avoid large refactors before
design review.

**Outputs:** architecture analysis, alternatives, an IR/API draft, and a migration
and validation plan.

## 13 References and evidence boundaries

Repository references:

- [Project overview](../../README.md) and [development roadmap](../../ROADMAP.md).
- [Positioning](04_positioning.md) and [design decisions](02_design_decisions.md).
- [Relationships](../specification/07_relationships.md) and
  [evaluation semantics](../specification/09_semantics.md).
- [Shared conformance and parity tests](../../tests/README.md).
- [Performance measurements and limitations](../PERFORMANCE.md) and
  [comparison protocol](../../tests/benchmarks/COMPARE.md).
- [TypeScript API](../../decl-ts/README.md), [Rust API](../../decl-rs/README.md),
  and [Python API](../../decl-py/README.md).

Official ecosystem references retained from the source plan:
[Zod](https://zod.dev/), [TypeBox](https://github.com/sinclairzx81/typebox),
[Typia](https://typia.io/), [Effect](https://effect.website/),
[Pydantic](https://docs.pydantic.dev/), [XState](https://stately.ai/docs/xstate),
[Standard Schema](https://standardschema.dev/), and
[MCP](https://modelcontextprotocol.io/).

The original strategy draft was dated 2026-10-24, and technical delivery of
Work Packages A–I across `decl-ts`, `decl-rs`, and `decl-py` is recorded in
§11.1. Market demand, customer value, willingness to pay (§9), and any future
normative surface syntax extensions remain empirical or revision-gated matters
outside conformance testing.
