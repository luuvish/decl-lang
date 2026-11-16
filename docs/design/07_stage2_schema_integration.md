# Stage 2 Design: Schema and Validator Integration

Status: adopted architecture design — delivered (Stage 2 / Work Packages E–F, 2026-11-15).
Follow-up design for [05. Semantic Core Strategy](05_semantic_core_strategy.md) §6 and §11 (Work Packages E–F), building directly on [06. Stage 1: Semantic Core Separation](06_stage1_semantic_core.md).

## Framing and authority

The [normative specification](../specification/01_introduction.md) and the [design charter](02_design_decisions.md) remain the single source of truth for Decl semantics. Stage 2 adds one canonical cross-language data-first schema surface (`Type.*`, inspired by TypeBox), typed host adapters (TypeScript static projections + Standard Schema v1, Python `@dataclass`/`TypedDict` + `Annotated`, Rust typed traits + optional `serde`), language-neutral syntax- and parser-free symbolic expression builders that lower deterministically to `decl-ir/v1` `IrExpr`, bidirectional forward/reverse inspection across types, constraints, references, and runtime instances (`dependencies()` and `traceDependencies()`), bidirectional JSON Schema Draft 2020-12 interchange with loss policies and active loss coverage, compiled execution caching, and benchmark comparisons on top of Stage 1's `decl-ir/v1` and `CompiledModel` contract.

Stage 2 preserves four non-negotiable invariants:

1. **No normative language revisions.** No new `.decl` keywords, evaluation rules, or diagnostic error codes are added to [12. Errors and Diagnostic Codes](../specification/12_errors.md). Schema validation reuses existing codes (`E4001`, `E4002`, `E4003`, `E4005`, `E4006`, `E4013`, `E4014`, `E5002`, `E5008`, `E6001`, `E6002`, `E6003`, `E6004`, `W0001`, `W0002`, `W6001`, `I6001`), while documentation metadata reuses Decl's existing annotations (`@doc`, `@deprecated`, and `///` doc comments per [§5.10](../specification/05_declarations.md#510-annotations-and-documentation)).
2. **Zero new mandatory runtime dependencies.** `decl-ts` retains `"dependencies": {}` ([decl-ts/package.json](../../decl-ts/package.json)); `decl-py` retains `dependencies = ["tree-sitter>=0.25"]` ([decl-py/pyproject.toml](../../decl-py/pyproject.toml)); `decl-rs` keeps `Cargo.lock` unchanged under `--locked`, exposing optional `serde` integration by reusing `serde` and `serde_json` already listed as optional crates in [decl-rs/Cargo.toml](../../decl-rs/Cargo.toml).
3. **Three-language parity.** All `Type.*` schema builders, language-neutral symbolic expression lowerings, value marshaling rules, JSON Schema emissions/re-hydration, loss reports, and diagnostic outputs land across TypeScript, Rust, and Python together and are gated by a shared `tests/schema/` corpus inside [tests/parity/differential.py](../../tests/parity/differential.py) (`make verify`).
4. **Repository and benchmark hygiene.** Per [Development handbook — Performance measurements](../DEVELOPMENT.md#performance-measurements), [Performance](../PERFORMANCE.md), and [Reproducible process comparisons](../../tests/benchmarks/COMPARE.md), in-repo benchmarks use self-contained synthetic workloads, while third-party comparison suites (Zod, TypeBox, Typia, Pydantic, `serde` + `validator`), frozen manifests, and raw measurement outputs remain strictly outside the repository (`../decl-analysis/stage2-compare/`).

---

## 1. Architecture and module layout (Work Package E)

### 1.1 Single canonical schema surface and host-idiomatic adapters

Stage 2 adopts **Style A — TypeBox-inspired data-first schema descriptors (`Type.*`)** as the **single canonical cross-language builder** across TypeScript (`Type.*`), Python (`Type.*`), and Rust (`Type::*`). Every schema node is a plain, immutable, inspectable descriptor carrying its `decl-ir/v1` `IrType` payload, documentation metadata, and member/type rules, backed by idiomatic zero-plugin adapters per host ecosystem:

```text
Authoring Surfaces
  ├─ TypeScript:  Type.* descriptors  + StaticInput / Static + RefPath<T> + Standard Schema v1
  ├─ Python:      Type.* descriptors  + schema_from_type(@dataclass / TypedDict + Annotated)
  ├─ Rust:        Type::* descriptors + FromCoreValue / IntoCoreValue / MaybeAbsent + opt serde
  └─ .decl text:  parseSource (Decl Lang frontend — sibling surface, never required by host schemas)
                    |
                    v   (all lower deterministically onto one decl-ir/v1 representation)
Stage 2 Adapter Layer (schema.{ts,rs,py}  <===>  json-schema / x-decl-* round-trip)
                    |
                    v
Stage 1 Semantic Core (ir + core_model + CompiledModel)
        |
   +----+---------------------------------------------+
   | Pure structural schema?                          | Full semantic model
   | (`isPureStructural(envelope) === true`)          | (defaults, derived, ref<T>,
   v                                                  |  $referrers, assert, when)
Fast Structural Path ('auto')                         v
   (byte-identical E4001/E4002/E4003 & path order)    Cached CompiledModel ('core')
                                                      (shared qengine Programs + Engine)
```

#### Design rationale — why one canonical builder instead of three parallel frontends

1. **Why duplicate Zod-style method chaining is dropped.** Maintaining a parallel fluent method grammar alongside `Type.*` across TypeScript, Rust, and Python doubles the public API surface, error surface, and parity burden without adding semantic expressiveness. Plain `Type.*` data descriptors are immediately serializable, inspectable by AI/tooling pipelines, map 1:1 to JSON Schema keywords and `decl-ir/v1`, and compose naturally as ordinary values.
2. **Why zero-plugin host source-code parsers are dropped.** Typia achieves type-first schemas in TypeScript because it hooks into a full `tsc` compiler-plugin AST pass. Building an ad-hoc zero-dependency source parser in TypeScript or Rust would fail on real-world type aliases, mapped utilities (`Pick`, `Omit`), generic instantiation, and cross-file imports, violating Invariant #2 (no compiler plugin or third-party parser dependency). Instead:
   - **TypeScript** treats `Type.*` as the single source of truth, projecting `StaticInput<typeof S>` and `Static<typeof S>` plus Typia-inspired phantom brand markers (`RefPath<Target>`, `Int`, `Uint`) under standard `tsc` and Standard Schema v1 (`~standard` + `withStandardOptions`).
   - **Python** natively retains type annotations at runtime in the standard library (`typing.get_type_hints(cls, include_extras=True)` and `dataclasses.fields(cls)`), so `schema_from_type(cls)` adapts `@dataclass` and `TypedDict` classes directly using `Annotated[T, Type.*]` metadata (reusing the same `Type.*` descriptors).
   - **Rust** pairs `Type::*` builders with `FromCoreValue` / `IntoCoreValue` (`MaybeAbsent<T>`, `RefPath`) and optional `--features serde` deserialization/validation (`serde` + `serde_json`), avoiding proc-macro bloat.
3. **Why docstrings and comments carry documentation metadata only, never executable logic.** Embedding defaults, derived formulas, or cross-field constraints inside comment strings sacrifices IDE syntax highlighting, static completion, and refactor safety. Comments and docstrings (`///` / `@doc` / `@deprecated` in `.decl`, `{ description, deprecated }` on `Type.*`, and `cls.__doc__` / PEP 257 field docstrings inspected by Python `schema_from_type`) stay strictly in the documentation channel (`@doc` / `@deprecated` -> JSON Schema `"description"` / `"deprecated": true`), while all computations and constraints use Decl's typed `IrExpr` layers (§3.2).

### 1.2 Mirrored files and public entrypoints

Following [AGENTS.md](../../AGENTS.md), Stage 2 introduces two mirrored modules per implementation plus upgrades to `core_model`:

| Responsibility | TypeScript (`decl-ts/src/`) | Rust (`decl-rs/src/`) | Python (`decl-py/src/decl/`) | Exported surface |
|---|---|---|---|---|
| **Data descriptors (`Type`), language-neutral symbolic `IrExpr` builders, host adapters, validator, fast path** | `schema.ts` | `schema.rs` | `schema.py` | TS: `Type`, `TypeCompiler` (`CompiledSchema` incl. `dependencies()`, `traceDependencies()`, `depsOf`, `dependentsOf`), `Expr`, `tpl`, `ctx`, `std`, `Assert`, `When`, `Diagnostic`, `resolveRef`, `withStandardOptions`, `StandardSchemaV1`, `Static`, `StaticInput`, `RefPath`, re-exported by [core.ts](../../decl-ts/src/core.ts) & [index.ts](../../decl-ts/src/index.ts); Rust: `decl_lang::schema` & `decl_lang::core` ([lib.rs](../../decl-rs/src/lib.rs)); Python: `decl.schema` & `decl.core` ([core.py](../../decl-py/src/decl/core.py), [`__init__.py`](../../decl-py/src/decl/__init__.py)) — zero dependency on `parse.{ts,rs,py}` or `tree-sitter` WASM |
| **Bidirectional JSON Schema 2020-12 (`toJsonSchema`, `fromJsonSchema`) & multi-boundary loss reporter** | `json-schema.ts` | `json_schema.rs` | `json_schema.py` | TS: `toJsonSchema`, `fromJsonSchema`, `exportHybridBundle`, `SchemaLossError` (`core.ts`, `index.ts`); Rust: `decl_lang::json_schema` & `decl_lang::core`; Python: `decl.json_schema` & `decl.core` |
| **Compiled program caching & bidirectional dependency inspection** | [core-model.ts](../../decl-ts/src/core-model.ts) | [core_model.rs](../../decl-rs/src/core_model.rs) | [core_model.py](../../decl-py/src/decl/core_model.py) | Upgrades `CompiledModel` to retain compiled query `Programs` across repeated `validate` / `evaluate` calls and exposes `CompiledModel.dependencies()` (`StaticDependencyGraph`), `CompiledModel.depsOf()`, `CompiledModel.dependentsOf()`, and `CompiledModel.traceDependencies()` (`RuntimeDependencyTrace`) covering types, constraints, diagnostics, references (`ref<T>` & `$referrers`), and runtime instances/per-constraint steps — keeping Stage 1's `CompiledModel.inspect(): ModelSummary` and `Session` `assert:<path>` keys unchanged |

---

## 2. Host-type, presence, identity, and documentation contract

As noted in [05. Semantic Core Strategy](05_semantic_core_strategy.md) §6.3, host languages blur semantics that Decl keeps distinct. Stage 2 makes every mapping explicit and provides runtime wrappers where host types alone are lossy.

### 2.1 Numeric precision and `int` vs `float`

| Decl IR type | Host JSON text (`parseJson`, [§10.2](../specification/10_interchange.md#102-input-binding)) | TypeScript in-memory (`parse`) | Python in-memory (`parse`) | Rust in-memory (`CoreValue` / typed traits) |
|---|---|---|---|---|
| `int` / `uint` via `Type.Integer()` / `Type.Uint()` | Integer JSON lexemes (arbitrary precision; `6.0` rejected with `E4001`; `uint` rejects `< 0`) | JS `number` checked with `Number.isSafeInteger(v)` (`\|v\| <= 2^53 - 1`); floats, `NaN`, `±Infinity`, `boolean`, and `bigint` rejected on input (`E4001`). **Decode overflow guard**: evaluated `CoreValue::Int` outside `±(2^53 - 1)` fails closed with `SchemaIssue` (`code: 'E5008'`) instead of rounding silently. | Python `int` with **`not isinstance(v, bool)`** guard (`True`/`False` rejected with `E4001`); arbitrary precision supported bidirectionally. | Exact `BigInt` in `CoreValue::Int`; `FromCoreValue` supports `BigInt`, `i64`, `u64`, `i32`, `u32`, returning an explicit range `SchemaIssue` (`E5008`) on overflow. |
| `int` / `uint` via `Type.BigInt()` | Identical to `int` / `uint` | Bidirectional TypeScript `bigint`, preserving arbitrary-precision integers (e.g. `9007199254740993n`) without loss. | Alias for arbitrary-precision `int` / `uint` (`bool` excluded). | Maps to `BigInt` (with `i128` helper). |
| `float` via `Type.Number()` | Finite float lexemes and binary64-exact integer lexemes per [§10.2](../specification/10_interchange.md#102-input-binding) (`D29 amended, v0.1.7`: `"500"` -> `500.0`, canonicalized to `"500.0"`) | Finite JS `number` (`Number.isFinite(v)`, `-0` normalized to `0`). In-memory `{ ratio: 6 }` converts to float `6.0` cleanly because JS has one runtime `number` primitive, whereas `parseJson` checks exact JSON lexemes. | Strict Python `float` (`math.isfinite(v)`; `bool` and `int` rejected on Python in-memory `Type.Number()`, while JSON text accepts exact binary64 integer lexemes per §10.2). | Exact `f64` (`v.is_finite()`, `-0.0` normalized to `0.0`). |

### 2.2 Three-state absence vs `null`, defaults, derived, and hidden members

| Decl member kind | Decl IR | TypeScript (`StaticInput<S>` → `Static<S>`) | Python (`TypedDict` / `@dataclass`) | Rust (`MaybeAbsent<T>` / `CoreValue`) | Runtime binding & serialization |
|---|---|---|---|---|---|
| **Required** `k: T` | `required` | `k: In` → `k: Out` | Required `k: T` | `T` | Missing key (or TS `{ k: undefined }`) triggers `E4002`; explicit `null` triggers `E4001`. |
| **Optional** `k?: T` | `optional` | `k?: In \| undefined` → `k?: Out \| undefined` | `NotRequired[T]` or `UNSET` dataclass default | `Option<T>` when inner `T` is non-null; `MaybeAbsent<T>` when inner allows `null` | Omitted stays absent on output (never becomes `null`); explicit `null` triggers `E4001`. |
| **Nullable** `k: T \| null` | `required` + `union([T, null])` | `k: In \| null` → `k: Out \| null` | Required `k: T \| None` | `Option<T>` (mapped cleanly when field is present) | Key must be present (`E4002` if missing); `null` is valid. |
| **Nullish** `k?: T \| null` | `optional` + `union([T, null])` | `k?: In \| null \| undefined` → `k?: Out \| null \| undefined` | `NotRequired[T \| None]` / default **`UNSET`** (distinguishes absent vs `None`!) | **`MaybeAbsent<T>`** (`Absent \| Null \| Value(T)`) | Preserves absent vs explicit `null` without conflation across Python dataclasses and Rust structs. |
| **Defaulted** `k?: T = expr` | `defaulted` | `k?: In \| undefined` → `k: Out` | `NotRequired[T]` on input → populated `T` on output | `Option<T>` on input → `T` on output | Core evaluates `expr` (including `$this` / `$referrers`) when absent. |
| **Derived** `k = expr` | `derived` | Excluded from `StaticInput<S>`; `readonly k: Out` in `Static<S>` | Excluded on input; populated on output | Excluded/optional on input; populated on output | Supplied value checked against computed value (`E4005` on mismatch, D4). |
| **Hidden** `k$ = expr` | `hidden` | Excluded from both `StaticInput<S>` and `Static<S>` | Excluded from both | Excluded from both | Rejected with `E4006` if supplied; never emitted (§5.7, D34). |

### 2.3 Typed references (`ref<T>`) and pure navigation (`resolveRef`)

- A typed reference serializes as a canonical Decl path string (`"$.services[0]"`) typed in TypeScript as `RefPath<Target = string>` (`string & { readonly __declRefTarget?: Target }`), in Python as `RefPath`, and in Rust as `RefPath`.
- Reference targets are verified against instances in the universe (`E6002` dangling/non-canonical path, `E6003` missing root, `E4001` wrong target type), preserving place identity even when two services share identical field contents.
- **Explicit anti-dereferencing rule**: `Schema.parse()` keeps `ref<T>` as `RefPath` instead of eagerly cloning target subtrees into an object tree (which would lose canonical path identity and break circular/multi-hop sharing). Hosts inspect referenced targets via the provided pure helper `resolveRef(root, refPath)` (`decl.{ts,py,rs}`), navigating canonical `Seg[]` segments against the parsed immutable output.

### 2.4 Documentation and deprecation metadata channel

Per [§5.10](../specification/05_declarations.md#510-annotations-and-documentation), Decl treats `///` doc comments (extracted by [lsp-core.ts](../../decl-ts/src/lsp-core.ts)), `@doc("...")`, and `@deprecated` (recognized in [checker.ts](../../decl-ts/src/checker.ts)) as semantics-free metadata annotations (`W0002` on deprecated use). Stage 2 uses this channel consistently across all authoring paths:
- `Type.*` descriptor options (`{ description, deprecated }`), Python `cls.__doc__` / PEP 257 field docstrings (collected by `schema_from_type`), and Rust builder `.doc(...)` / `.deprecated(...)` helpers emit `@doc` / `@deprecated` `IrAnnotation` entries on `IrDecl` and `IrMember`.
- `toJsonSchema` maps `@doc` to `"description"` and `@deprecated` to `"deprecated": true` with zero semantic loss, and `fromJsonSchema` restores them into `@doc` / `@deprecated` annotations.

---

## 3. Canonical `Type.*` API and layered portable expressions

### 3.1 Unified issue, warning sideband, and path normalization contract

All Stage 2 validators and host adapters share one `SchemaIssue` and `SafeParseResult` contract:
- **`SchemaIssue`**: `{ code?, id?, severity: 'error' | 'warn' | 'info', message, path: (string | number)[], decl_path: string }`.
- **Synthetic root prefix stripping**: Standalone schemas compile with a single internal root `export input __value: __Root` (avoiding a second `output` root so root-binding errors never trigger cascading `E5006` unbound-input diagnostics). Any leading `__value` segment in reported `Diag.path` is stripped using `parsePath` (`semantics`), normalizing root errors to `decl_path: "$"`, `path: []` and nested errors to `decl_path: "$.services[1].port"`, `path: ["services", 1, "port"]` (preserving keys containing `.`).
- **Standard Schema v1 warning sideband**: Standard Schema v1's `{ value } | { issues }` result cannot represent non-fatal warnings (`W6001`, `I6001`) alongside a valid `value`. To prevent silent warning loss when integrating with tRPC, Hono, or TanStack:
  - By default, `~standard.validate(value)` succeeds with `{ value }` when zero errors occur (non-fatal warnings stay accessible on `schema.safeParse(value).warnings`), and fails with `{ issues }` when any error occurs.
  - `schema.withStandardOptions({ failOnWarn: true })` promotes warnings into blocking Standard Schema `issues`, while `schema.withStandardOptions({ onWarnings: (w) => ... })` delivers structured `W6001`/`I6001` diagnostics through an explicit sideband callback without violating Standard Schema's binary contract.

### 3.2 Language-neutral portable expression architecture (zero runtime closures, zero Decl syntax/parser, 3 pure `IrExpr` tiers)

Per [05. Semantic Core Strategy](05_semantic_core_strategy.md) §1, §3 (Principle 4), §4.1, and §5.1, Stage 2 enforces **two** boundary exclusions so host schema APIs stay truly portable, peer frontends over `decl-ir/v1`:

1. **No arbitrary runtime host closures**: Runtime host functions (`(v) => v.replicas <= 16`, `lambda v: ...`, `|v| ...`) are prohibited inside portable schemas (`portable: true`, the default). Host closures cannot serialize to `decl-ir/v1`, cannot execute identically across TypeScript, Rust, and Python, defeat `checkSemanticModule` static checking (`E3003` unknown name, `E4071` operand types, `E5007` cycles), hide `$referrers(Link, "target")` edges from universe snapshots, and break `qengine` incremental dependency tracking. (If host-only post-validation hooks are ever needed outside portable semantics, they must live in explicit non-portable wrappers.)
2. **No embedded `.decl` syntax strings (`expr("...")`) inside host schemas**: Decl Lang (`parseSource` / `parseExprText` in `parse.{ts,rs,py}`) and the TypeScript / Python / Rust Schema APIs are **sibling frontends** targeting the same `decl-ir/v1` core. Requiring or offering `.decl` text strings inside `schema` would subordinate host APIs back to `.decl` grammar, bypass host static type checking (`tsc`, `mypy`, `rustc`) and IDE refactoring inside strings, and re-couple browser/edge `decl-lang/core` schemas to `tree-sitter.wasm` (`initParser()`). `.decl` text parsing stays strictly inside the `.decl` frontend (`parse.{ts,rs,py}`), while `schema.{ts,rs,py}`, `json-schema.{ts,rs,py}`, and `core-model.{ts,rs,py}` have **zero parser or WASM dependency**.

Instead, Stage 2 compiles all schema expressions (`default`, `derived`, `hidden`, `assert`, `when`, and refinement predicates) onto Stage 1's pure **`IrExpr`** AST via three parser-free converging tiers covering **all 20 `IrExpr` node kinds** (`lit`, `quantity`, `template`, `name`, `ctx`, `referrers`, `obj`, `arr`, `comp`, `mapcomp`, `bin`, `un`, `if`, `lambda`, `call`, `member`, `index`, `with`, `pattern`, `match`):

#### Tier 0 — Literal auto-lifting (zero expression syntax for common defaults)

Plain host constants (`8080`, `8080n`, `'prod'`, `true`, `null`, arrays, and plain JSON objects) passed to `Type.Default(schema, literal)` automatically lift into `IrExpr` (`lit`, `arr`, `obj`). Static literal defaults export cleanly to standard JSON Schema `"default"` with zero semantic loss.

#### Tier 1 (Primary) — Host-idiomatic, `IrExpr`-complete symbolic `Expr` builder (zero parser / zero WASM)

A construction-time symbolic scope builder executes **once when the schema descriptor is created** (never at validation runtime) and emits pure, serializable `IrExpr` AST nodes using each host language's native types and IDE tooling:

- **TypeScript (`($) => ...` symbolic scope + typed `Expr<T>` methods + `` tpl`...` `` + comprehensions + `match` + `qty`)**:
  - Passing `($) => ({ derived, hidden, asserts, when })` to `Type.Object(props, ...)` supplies `$` mapped strictly from `props` keys to typed `Expr<T>` symbolic handles (referencing `$.typo` is a `tsc` compile-time error!).
  - **Operators & member navigation**: `.eq`, `.ne`, `.lt`, `.le`, `.gt`, `.ge`, `.add`, `.sub`, `.mul`, `.div`, `.mod`, `.bitAnd`, `.bitOr`, `.bitXor`, `.shl`, `.shr`, `.and`, `.or`, `.not`, `.neg`, `.bitNot`, `.prop`, `.optProp` (`?.`), `.at` (`[...]`), `.has` (`"m" in e`), `.coalesce` (`??`), `.in` (membership), `.matches` (regex pattern), `.with` (non-destructive record update), `.ifThenElse`, plus `Expr.if(cond, t, f)`, `Expr.qty(500, 'ms')`, `Expr.range(lo, hi, { excl })`, and `Expr.obj` / `Expr.arr` / `Expr.spread`.
  - **Comprehensions (`comp`, `mapcomp`)**: Array comprehensions via `$.services.select((s) => s.prop('endpoint'), { where: (s) => s.prop('port').ge(8000n), as: 's' })`, map comprehensions via `.toMap((s) => ..., (s) => ..., { where, as })`, and multi-clause nesting via `Expr.comp(...)` / `Expr.mapComp(...)` — with `tsc` checking `s.prop(...)` fields directly against `Service`!
  - **Pattern/union branching (`match`)**: `Expr.match($.mode, [Expr.arm(HttpConfig, (x) => x.prop('url')), Expr.otherwise(() => Expr.lit('disabled'))])`.
  - **Templates, context, and stdlib**: Tagged templates `` tpl`${$.name}:${$.port}` ``, `ctx` handles (`ctx.this`, `ctx.parent`, `ctx.root`, `ctx.key`, `ctx.path`, `ctx.referrers('Link', 'target')`), and typed `std` helpers (`std.array.count`, `std.array.filter($.services, (s) => ...)`, `all`, `any`, `fold`, `sortBy`, `std.string.*`, `std.math.*`, `std.map.*`, `std.object.*`, `std.ref.*`).
  - Crucially, **Tier 1 covers every Decl semantic expression while running synchronously in browser/edge `decl-lang/core` with zero `tree-sitter` WASM (`initParser()`) dependency**.
- **Python (`FieldProxy` `F` with native operator overloading + complete combinators)**:
  Python's data model allows symbolic comparison and arithmetic operators (`F.replicas <= 16`, `F.source != F.target`, `F.port + 1000`) to construct `IrExpr` nodes directly alongside `tpl(F.name, ":", F.port)`, `.select(lambda s: s.endpoint, where=lambda s: s.port >= 8000, as_="s")`, `.to_map(...)`, `Expr.match(...)`, `Expr.qty(500, "ms")`, `Expr.range(...)`, and `std.array.count(ctx.referrers("Link", "target"))`. Because Python syntax forces `and`/`or`/`not`/`in` to coerce results to `bool`, logical and membership operations use explicit `.and_(...)` / `&`, `.or_(...)` / `|`, `~`, `.in_(...)`, `.has(...)`, `.opt_prop(...)`, `.coalesce(...)`, `.matches(...)`, and `.with_(...)` helpers.
- **Rust (`Expr` fluent combinators)**:
  `field("replicas").le(16)`, `field("source").ne(field("target"))`, `field("services").select_where_as("s", |s| s.prop("port").ge(8000), |s| s.prop("endpoint"))`, `.to_map(...)`, `Expr::match_on(...)`, `Expr::qty(500, "ms")`, `Expr::range(...)`, `.with_patch(...)`, `tpl![...]`, `referrers("Link", "target")`, and `std_call("array", "count", [...])` construct identical `IrExpr` ASTs without proc-macros or runtime parsing overhead.
- **Deterministic binder hygiene across hosts**: Whenever `.select`, `.toMap`, `Expr.arm`, or a `std.array` higher-order callback omits an explicit variable label, Tier 1 assigns deterministic lexical-depth binder names (`"_v0"`, `"_v1"`, ...) rather than inspecting reflection/source text — guaranteeing immunity to JS minification, freedom from Decl's no-shadowing rule (`E3019`), and byte-identical `decl-ir/v1` across TS, Python, and Rust — while supporting optional `{ as: 's' }` / `as_="s"` / `*_as("s", ...)` when authors want explicit readable or `.decl`-matching variable names.

#### Tier 2 (Foundation — Stage 1) — Low-level 1:1 `e.*` `IrExpr` constructors

Stage 1's 1:1 `e.*` constructors in [core-model.ts](../../decl-ts/src/core-model.ts) (and Rust/Python equivalents) remain the compilation target beneath Tiers 0–1 and the direct AST builder for code generators, AST transformers, AI agents, and external DSL compilers emitting raw `decl-ir/v1`.

| Tier | Surface | Primary use case | Decl syntax / Parser WASM needed (TS browser) | Static host field checking | JSON Schema & `decl-ir/v1` |
|---|---|---|---|---|---|
| **Tier 0** | Literal auto-lift (`8080`, `'prod'`) | Constant `Type.Default` values | **Never** | Host literal type | Exact (`"default"`); `decl-ir/v1` `IrExpr` |
| **Tier 1** | Symbolic `Expr` (`$`, `F`, `field()`) + `tpl` + `ctx` + `std` + `.select` / `.toMap` / `Expr.match` / `Expr.qty` | All domain logic: comparisons, arithmetic, templates, `ref` / `$referrers`, comprehensions, `match`, quantities, `assert`, `when` | **Never** | Yes (`tsc` checks `$` & comprehension/arm keys in TS; Python `FieldProxy`) | Exact `decl-ir/v1`; JSON Schema `x-decl-*` lossless |
| **Tier 2** | Raw `e.*` constructors | Codegen, programmatic AST synthesis | **Never** | Structural AST types | Exact `decl-ir/v1`; JSON Schema `x-decl-*` lossless |

### 3.3 Cross-language Service Graph examples

Every host form below lowers onto the **identical normalized `decl-ir/v1` module** and runs through the same `CompiledModel` gate.

#### Canonical `.decl` module (reference baseline)

```decl
/// Valid TCP/UDP service port
type Port = 1024..65535

diagnostic self_link(endpoint: string) {
    severity = error
    message = `self link on ${endpoint}`
}

type Service = {
    @doc("Canonical service id")
    name: /[a-z][a-z0-9-]*/
    port?: Port = 8080
    replicas?: 1..64 = 1
    endpoint = `${name}:${port}`
    inbound_count = std.array.count($referrers(Link, "target"))

    assert scaled: replicas <= 16
        else warn `${name} has ${replicas} replicas`
}

type Link = {
    source: ref<Service>
    target: ref<Service>

    assert different_services: source != target
        else self_link(source.endpoint)
}

type Topology = {
    services: Service[]
    links: Link[]
    high_ports = [s.endpoint for s in services if s.port >= 8000]
}

export output demo: Topology = {
    services: [{ name: "gateway" }, { name: "auth", port: 9001 }]
    links: [{ source: services[0], target: services[1] }]
}
```

#### TypeScript (`Type.*` + Tier 0 literal defaults + Tier 1 symbolic `Expr`)

```ts
import {
  Assert,
  Diagnostic,
  Type,
  TypeCompiler,
  ctx,
  std,
  tpl,
  type Static,
  type StaticInput,
} from 'decl-lang/core';

const Port = Type.Integer({
  minimum: 1024n,
  maximum: 65535n,
  description: 'Valid TCP/UDP service port',
});

const selfLink = Diagnostic(
  'self_link',
  [{ name: 'endpoint', type: Type.String() }],
  { severity: 'error', message: (p) => tpl`self link on ${p.endpoint}` },
);

const Service = Type.Object(
  {
    name: Type.String({ pattern: '[a-z][a-z0-9-]*', description: 'Canonical service id' }),
    port: Type.Default(Type.RefType('Port', Port), 8080n), // Tier 0 literal default
    replicas: Type.Default(Type.Integer({ minimum: 1n, maximum: 64n }), 1n),
  },
  ($) => ({
    derived: {
      // Tier 1 symbolic Expr: $.name / $.port type-checked by tsc; zero WASM required
      endpoint: [Type.String(), tpl`${$.name}:${$.port}`],
      inbound_count: [Type.Integer(), std.array.count(ctx.referrers('Link', 'target'))],
    },
    asserts: [
      Assert('scaled', $.replicas.le(16n), {
        severity: 'warn',
        message: tpl`${$.name} has ${$.replicas} replicas`,
      }),
    ],
  }),
  { additionalProperties: false },
);

const Link = Type.Object(
  {
    source: Type.Ref(Service),
    target: Type.Ref(Service),
  },
  ($) => ({
    asserts: [
      Assert('different_services', $.source.ne($.target), {
        diag: selfLink($.source.prop('endpoint')),
      }),
    ],
  }),
);

const Topology = Type.Object(
  {
    services: Type.Array(Service),
    links: Type.Array(Link),
  },
  ($) => ({
    derived: {
      // Tier 1 typed symbolic comprehension (zero .decl string, zero WASM) -> identical IrExpr
      high_ports: [
        Type.Array(Type.String()),
        $.services.select((s) => s.prop('endpoint'), {
          where: (s) => s.prop('port').ge(8000n),
          as: 's',
        }),
      ],
    },
  }),
);

export type ServiceInput = StaticInput<typeof Service>;
export type ServiceOutput = Static<typeof Service>;

const CompiledTopology = TypeCompiler.compile({
  types: { Port, Service, Link },
  diagnostics: [selfLink],
  root: Topology,
});
const result = CompiledTopology.parseJson(rawJsonText);
```

#### Python (`Type.*`, symbolic `FieldProxy`, and native `@dataclass` via `schema_from_type`)

```python
from dataclasses import dataclass
from typing import Annotated

from decl.schema import UNSET, Assert, F, RefPath, Type, TypeCompiler, ctx, schema_from_type, std, tpl

@dataclass
class Service:
    name: Annotated[str, Type.String(pattern="[a-z][a-z0-9-]*")]
    """Canonical service id"""
    port: Annotated[int, Type.Integer(minimum=1024, maximum=65535)] = 8080
    replicas: Annotated[int, Type.Integer(minimum=1, maximum=64)] = 1
    endpoint: str | type(UNSET) = UNSET  # derived metadata attached on ServiceSchema

ServiceSchema = schema_from_type(
    Service,
    derived={
        "endpoint": (Type.String(), tpl(F.name, ":", F.port)),
        "inbound_count": (Type.Integer(), std.array.count(ctx.referrers("Link", "target"))),
    },
    asserts=[
        Assert("scaled", F.replicas <= 16, severity="warn", message=tpl(F.name, " has ", F.replicas, " replicas"))
    ],
)

TopologySchema = Type.Object(
    {"services": Type.Array(ServiceSchema), "links": Type.Array(LinkSchema)},
    derived={
        "high_ports": (
            Type.Array(Type.String()),
            F.services.select(lambda s: s.endpoint, where=lambda s: s.port >= 8000, as_="s"),
        )
    },
)
```

*(Notice that PEP 257 field docstrings inside `Service` carry documentation text (`@doc`) only, while `derived`, comprehensions, and `Assert` stay typed host constructs using `F.*` / `.select` / `tpl` with zero Decl syntax strings.)*

#### Rust (`Type::*`, fluent `Expr` methods, `MaybeAbsent<T>`, and optional `serde`)

```rust
let service = Type::object([
    ("name", Type::string().pattern("[a-z][a-z0-9-]*").doc("Canonical service id")),
    ("port", Type::default(Type::ref_type("Port"), 8080)),
    ("replicas", Type::default(Type::integer().range(1, 64), 1)),
])
.derived("endpoint", Type::string(), tpl![field("name"), ":", field("port")])
.derived("inbound_count", Type::integer(), std_call("array", "count", [referrers("Link", "target")]))
.assert_rule("scaled", field("replicas").le(16), ElseTail::warn(tpl![field("name"), " has ", field("replicas"), " replicas"]));

let topology = Type::object([
    ("services", Type::array(service.clone())),
    ("links", Type::array(link.clone())),
])
.derived(
    "high_ports",
    Type::array(Type::string()),
    field("services").select_where_as("s", |s| s.prop("port").ge(8000), |s| s.prop("endpoint")),
);
```

### 3.4 Public forward and reverse dependency inspection API (`dependencies` & `traceDependencies`)

Because all Stage 2 types, constraints, and expressions (Tiers 0–2) compile to pure `decl-ir/v1` declarations and `IrExpr` AST nodes with no opaque host closures, both `CompiledModel` (`core-model.{ts,rs,py}`) and `CompiledSchema` (`schema.{ts,rs,py}`) expose **static schema-level** and **opt-in runtime instance-level** bidirectional dependency graphs covering **types, members, constraints, diagnostics, references (`ref<T>` and `$referrers`), and runtime instances** directly to host applications. Stage 1's existing `CompiledModel.inspect(): ModelSummary` shape and `Session` `assert:<path>` step keys remain unchanged for backward compatibility with `tests/ir/expected.json` and existing engine/session suites.

#### 1. Static schema-level bidirectional graph (`model.dependencies()` / `compiledSchema.dependencies()`)

Computed deterministically at compile time from the linked `IrEnvelope` together with resolved types and lexical scopes (honoring local bindings introduced by `for` comprehensions, `lambda` parameters, and `match` arms), requiring **zero** input data:

- **Canonical node ID grammar** (identical across TypeScript, Rust, and Python; synthetic standalone schema wrappers `__Root` / `__value` map cleanly to `$root`):
  - **Named / root types**: `"type:<Type>"` or `"type:$root"` (`kind: 'type'`)
  - **Record value members** (`required`, `optional`, `defaulted`, `derived`, `hidden`): `"<Type>.<member>"` or `"$root.<member>"` (`kind: 'member'`, optional `memberKind`)
  - **Record constraints** (`assert`, including `assert` members nested inside `when`, which also depend on their enclosing `when` condition(s)): `"<Type>#<assertName>"` or `"$root#<assertName>"` (`kind: 'assert'`, optional `severity`)
  - **Diagnostics**: `"diagnostic:<name>"` (`kind: 'diagnostic'`, optional `severity`)
  - **Dimensions & units**: `"dimension:<name>"`, `"unit:<name>"`
  - **Module value/function/root declarations**: `"const:<name>"`, `"func:<name>"`, `"input:<name>"`, `"output:<name>"`
- **Typed edge kinds (`via: DependencyEdgeKind`)** — covering structural types, bounds, diagnostics, expressions, and relationships uniformly:
  - `'type'`: record member/collection composition, alias target, union arm, intersection/inheritance base, and `input`/`output` root type (e.g., `Topology.services -> type:Service`, `Service.port -> type:Port`, `output:demo -> type:Topology`)
  - `'bound'`: symbolic `const` range/array bound or `quantity<D>` dimension/unit reference (e.g., `type:BoundedPort -> const:MAX_PORT`, `Request.timeout -> dimension:Time`)
  - `'member'`: direct or nested record/collection field read in expressions (e.g., `Service.endpoint -> Service.name`, `Topology.high_ports -> Service.port`)
  - `'ref'`: static `ref<Target>` relationship typing (`Link.source -> type:Service`) and expression dereferencing across `ref<Target>` (`Link#different_services -> Service.endpoint` inside `else self_link(source.endpoint)`)
  - `'referrers'`: inverse relationship query `$referrers(SourceType, "member")` (e.g., `Service.inbound_count -> Link.target`)
  - `'when'`: enclosing `when <cond>` guard expression feeding into nested `assert` / member nodes
  - `'diagnostic'`: `assert` or `type ... else` referencing a `diagnostic` declaration (e.g., `Link#different_services -> diagnostic:self_link`)
  - `'context'`, `'const'`, `'func'`, `'root'`: context navigation (`$parent`, `$root`, `$key`, `$this`), module constants, helper functions, and root references
- **Deterministic return contract (`StaticDependencyGraph`)** — sorted lexicographically for byte-for-byte parity across TS, Rust, and Python:

  ```ts
  export type DependencyEdgeKind =
    | 'type'
    | 'bound'
    | 'member'
    | 'ref'
    | 'referrers'
    | 'when'
    | 'diagnostic'
    | 'context'
    | 'const'
    | 'func'
    | 'root';

  export type StaticDependencyNode = {
    id: string;
    module: string;
    kind:
      | 'type'
      | 'member'
      | 'assert'
      | 'diagnostic'
      | 'dimension'
      | 'unit'
      | 'const'
      | 'func'
      | 'input'
      | 'output';
    memberKind?: 'required' | 'optional' | 'defaulted' | 'derived' | 'hidden';
    severity?: IrSeverity;
  };

  export type StaticDependencyEdge = {
    from: string;
    to: string;
    via: DependencyEdgeKind;
  };

  export type StaticDependencyGraph = {
    nodes: StaticDependencyNode[];               // sorted by id
    edges: StaticDependencyEdge[];               // deduplicated, sorted by (from, to, via)
    forward: Record<string, string[]>;           // direct upstream targets referenced/read by node
    reverse: Record<string, string[]>;           // direct downstream dependents of node
    forwardTransitive: Record<string, string[]>; // transitive upstream closure
    reverseTransitive: Record<string, string[]>; // transitive downstream impact closure
  };
  ```

- **Convenience queries** on both `CompiledModel` and `CompiledSchema`:
  - `depsOf(id, options?: { transitive?: boolean }): string[]` (`deps_of` in Python/Rust)
  - `dependentsOf(id, options?: { transitive?: boolean }): string[]` (`dependents_of` in Python/Rust)

  On the §3.3 Service Graph example:
  - `Topology.dependentsOf('type:Service')` returns `["Link.source", "Link.target", "Topology.services"]`.
  - `Topology.dependentsOf('diagnostic:self_link')` returns `["Link#different_services"]`.
  - `Topology.dependentsOf('Service.port', { transitive: true })` returns `["Link#different_services", "Service.endpoint", "Topology.high_ports"]`.
  - `Topology.dependentsOf('Link.target')` returns `["Link#different_services", "Service.inbound_count"]`.

#### 2. Opt-in runtime instance, reference, and per-constraint trace (`traceDependencies`)

When concrete input data is supplied, callers frequently need exact instance-level topology, bound `ref<T>` pointers, and individual constraint provenance (e.g., `"all Service instances created"`, `"every Link pointing at $.services[1]"`, or `"exact slot reads behind assert:$.links[0]#different_services"`):

- `model.traceDependencies(inputs?)` (`CompiledModel`) and `compiledSchema.traceDependencies(input)` / `traceDependenciesJson(jsonText)` (`CompiledSchema`) enable **`track = true`** together with an opt-in engine flag **`tracePerConstraint = true`** (leaving `Session` and standard `Engine` callers at `tracePerConstraint = false` so `assert:<path>` tests remain 100% untouched).
- Normal `parse`, `safeParse`, `validate`, and `evaluate` keep `track = false` so steady-state validation pays **zero** observation overhead.
- **What `RuntimeDependencyTrace` exposes** (with standalone synthetic root prefix `__value` normalized to `$` per §3.1):
  1. **Instance & type topology** from `Env.registry` (`RecInst[]`):
     - `instances`: every bound record instance `{ path, type, parent }` in canonical Decl path order (both instance-to-type membership and the parent-child composition tree).
     - `instancesByType`: reverse type-to-instances index (e.g., `{ "Service": ["$.services[0]", "$.services[1]"] }`).
  2. **Bidirectional instance-to-instance `ref<T>` graph** from bound `RefV` slots (populated even when no `$referrers` expression is present in the schema):
     - `refs`: sorted `{ from, member, slotPath, to, targetType }` records.
     - `outboundRefs`: forward references grouped by source `from` instance path (`$.links[0] -> $.services[1]`).
     - `inboundRefs`: reverse incoming references grouped by target `to` instance path (`$.services[1] <- $.links[0].target`).
  3. **Per-constraint execution steps (`assert:<instancePath>#<assertName>`)**:
     - Under `tracePerConstraint = true`, each constraint runs in its own tracked step `"assert:<instancePath>#<assertName>"`, recording any enclosing `when` guard reads, its condition reads, and — lazily **only when the condition fails** — its `else` template/argument reads (so passing checks in `Link#different_services` omit `source.endpoint`, whereas failing self-links record reading `$.services[0].endpoint`).
     - `constraints`: sorted per-instance statuses `{ id, instance, type, name, severity, status: 'passed' | 'failed' | 'skipped', reads }`.
  4. **Slot/root/const/edge read graph**:
     - `forward`, `reverse`, `forwardTransitive`, and `reverseTransitive` over all observed runtime keys (`$.services[0].endpoint`, `assert:$.links[0]#different_services`, `edge:Link|target|$.services[1]`, `root:$`, `const:...`).

  ```ts
  export type RuntimeInstanceNode = {
    path: string;
    type?: string;
    parent: string | null;
  };

  export type RuntimeRefEdge = {
    from: string;       // source record instance path, e.g. "$.links[0]"
    member: string;     // member name, e.g. "target"
    slotPath: string;   // full canonical ref path, e.g. "$.links[0].target"
    to: string;         // target instance path, e.g. "$.services[1]"
    targetType?: string;
  };

  export type RuntimeConstraintStatus = {
    id: string;         // e.g. "assert:$.links[0]#different_services"
    instance: string;
    type?: string;
    name: string;
    severity: IrSeverity;
    status: 'passed' | 'failed' | 'skipped';
    reads: string[];
  };

  export type RuntimeDependencyTrace<Out = unknown> = {
    ok: boolean;
    value?: Out;                              // present on CompiledSchema trace when ok === true
    outputsValue?: Record<string, CoreValue>; // present on CompiledModel trace when ok === true
    issues: SchemaIssue[];                    // diagnostics in canonical (§12.2 / §3.1) order
    instances: RuntimeInstanceNode[];
    instancesByType: Record<string, string[]>;
    refs: RuntimeRefEdge[];
    outboundRefs: Record<string, RuntimeRefEdge[]>;
    inboundRefs: Record<string, RuntimeRefEdge[]>;
    constraints: RuntimeConstraintStatus[];
    forward: Record<string, string[]>;        // observed reader -> sorted read targets
    reverse: Record<string, string[]>;        // observed target -> sorted dependent readers
    forwardTransitive: Record<string, string[]>;
    reverseTransitive: Record<string, string[]>;
  };
  ```

Static `dependencies()` and runtime `traceDependencies()` complement one another completely: **`dependencies()`** gives a conservative schema-wide graph across types, bounds, diagnostics, references, and conditional constraints before any data exists (UI dirty propagation, documentation, Stage 3 transitions, AI/MCP impact analysis), while **`traceDependencies()`** captures the exact instances, bound `ref<T>` links, `$referrers` edges, and evaluated constraints on a concrete document.

---

## 4. Explicit semantic loss across boundaries and loss-coverage architecture

Semantic loss is **not** exclusively a JSON Schema problem. Whenever a rich semantic model crosses a less expressive boundary — JSON Schema, OpenAPI, Standard Schema v1, host static types, host runtime values, or foreign imports — fidelity drops unless that boundary explicitly reports **and covers** what changed.

### 4.1 Four boundaries where semantic loss occurs

| Boundary | Direction | What gets lost without explicit handling |
|---|---|---|
| **1. Schema / Contract Interchange** | `Decl IR ↔ JSON Schema 2020-12 / OpenAPI / Standard Schema v1` | `ref<T>` integrity & target identity (`$`), `$referrers` reverse queries, `derived` formulas & D4 checks (`E4005`), `hidden` exclusion (`E4006`), computed `default` expressions (Tier 1–2; Tier 0 constant literals remain lossless), cross-field/graph `assert`s, `quantity<D>` unit math, arbitrary-precision `bigint` (> `2^53 - 1`), generic `type Foo<T>`, and Standard Schema v1 dropping `warn`/`info` severities. |
| **2. Host Static Type Projections** | `Decl IR → TS / Python / Rust static types` | Range intervals (`1024..65535` erases to `number`/`int`), regexes (`/[a-z]+/` erases to `string`), `int` vs `float` in JS (`number`), closed vs open record enforcement at compile time, `StaticInput<S>` vs `Static<S>` asymmetry if collapsed to one type. |
| **3. Host Runtime Value Marshaling** | `CoreValue ↔ JS / Python / Rust values` | JS `number` rounding > `2^53 - 1` and conflating `6` vs `6.0`; Python `isinstance(True, int) == True`; Python `None` / Rust `Option<T>` conflating *absent key* with *explicit `null`*; eager reference dereferencing erasing canonical place identity (`$.services[0]` vs `$.services[1]`). |
| **4. Reverse Foreign Import** | `JSON Schema / Host types → Decl IR` | Non-portable host runtime callbacks, PCRE/JS lookarounds (`(?=...)` rejected by Decl §3.6 `E4119`), ambiguous unions failing Decl's hierarchical discriminator (`E4013`/`E4014`), JSON Schema `not`/`if-then-else`/`patternProperties` lacking direct Decl equivalents. |

### 4.2 Operational loss policy (`lossPolicy`) and `ConversionReport<T>`

Every loss-prone boundary operation (`toJsonSchema`, `fromJsonSchema`, and strict foreign schema import) takes `lossPolicy?: 'report' | 'strict' | 'embed'` and returns `{ ..., losses, fidelity }` (canonicalized identically across TS, Rust, and Python):

- **`SchemaLoss`**:
  ```ts
  export type SchemaLossBoundary =
    | 'json-schema'
    | 'standard-schema'
    | 'host-type'
    | 'host-value'
    | 'foreign-import';

  export type SchemaLossImpact =
    | 'unvalidated-rule'    // constraint / ref integrity not checked by target format
    | 'precision-risk'      // arbitrary-precision int or float distinction degraded
    | 'missing-computation' // default expression or derived field will not materialize
    | 'structural-widening' // closed record, union discriminator, or generic narrowed/widened
    | 'rejected-construct'; // foreign feature cannot enter portable core

  export type SchemaLossKind =
    | 'reference_target'
    | 'reverse_query'
    | 'derived_computation'
    | 'hidden_member'
    | 'computed_default'
    | 'semantic_constraint'
    | 'unit_quantity'
    | 'int64_precision'
    | 'generic_declaration'
    | 'warning_severity_dropped'
    | 'non_portable_regex'
    | 'unsupported_combinator';

  export type SchemaLoss = {
    boundary: SchemaLossBoundary;
    path: string;           // e.g. "#/properties/services/items/properties/inbound_count"
    kind: SchemaLossKind;
    impact: SchemaLossImpact;
    construct: string;      // exact Decl/foreign token, e.g. "ref<Service>", "assert scaled"
    message: string;
    recovery: string;       // concrete mechanism covering the loss (e.g. "x-decl-ref / hybrid CompiledModel")
  };
  ```
- **Three `lossPolicy` modes** (default `'report'`):
  1. **`'report'` (default)**: Emits the best structural approximation together with a sorted, machine-readable `losses: SchemaLoss[]` array and `fidelity`:
     - `'exact'` — zero semantic loss (`losses.length === 0`, or 100% recoverable via `x-decl-*`),
     - `'extended'` — plain structural validator widens semantic guarantees, while `x-decl-*` extensions carry lossless Decl metadata for Decl-aware consumers,
     - `'degraded'` — pure external format without `x-decl-*` extensions; caller must cover `losses` via the semantic gate.
  2. **`'strict'`**: Fails closed (`SchemaLossError` in TS/Python, `Err(SchemaLossError)` in Rust) whenever any loss occurs whose `kind` is not explicitly listed in `allowLosses?: SchemaLossKind[]` — ideal for CI compliance gates so teams never unknowingly rely on a weakened JSON Schema.
  3. **`'embed'`**: Automatically embeds portable Decl semantics (`IrType`, `IrMember`, Tier 1–2 `IrExpr`, `IrDecl` diagnostics) inside `x-decl-*` extension keywords alongside standard JSON Schema 2020-12 structural constraints so external tools get maximal JSON Schema validation **and** Decl tools restore 100% exact semantics cleanly.

### 4.3 Five concrete mechanisms that COVER semantic loss

Stage 2 does not merely *warn* about losses — it actively **covers** them across all four boundaries:

1. **Cover 1 — Vendor extensions (`x-decl-*`) + lossless `fromJsonSchema` round-trip (`lossPolicy: 'embed'`)**:
   When exporting with `lossPolicy: 'embed'`, `toJsonSchema` attaches a compact, versioned `decl-ir/v1`-compatible extension vocabulary directly onto the standard Draft 2020-12 schema:
   - `"x-decl-version": "1.0"` on the root schema, plus `"x-decl-diagnostics"` & `"x-decl-types"` for standalone diagnostics/generics
   - `"x-decl-ref": "Service"` on `ref<Service>` strings
   - `"x-decl-derived": <IrExpr>` on `derived` properties and `"x-decl-hidden": [ ... ]` on `hidden` members
   - `"x-decl-default": <IrExpr>` on computed Tier 1–2 defaults (while Tier 0 constant defaults use standard JSON Schema `"default"` with zero loss)
   - `"x-decl-constraints": [ { name, cond, tail } ]` on records and types (retaining `warn`/`info`/`error` severities, Tier 1–2 `IrExpr` predicates, and templates)
   - `"x-decl-quantity": { dim: "Time" }` on `quantity<Time>`
   - `"x-decl-int": true` on arbitrary-precision integers (paired with optional `"bigintJson": "string-pattern"` mode `"^-?(0|[1-9][0-9]*)$"` so JSON transports do not corrupt `> 2^53 - 1`).
   Standard validators (AJV, OpenAPI docs, VS Code JSON, LLM structured decoding) safely ignore `x-decl-*` per JSON Schema 2020-12 rules, while **`fromJsonSchema(schema)`** reads `x-decl-*` extensions back and reconstructs the **byte-identical normalized `decl-ir/v1` `IrEnvelope`** (`fidelity: 'exact'`).

2. **Cover 2 — Tightest structural narrowing in plain JSON Schema (even without `x-decl-*`)**:
   Every semantic feature compiles to the strongest standard Draft 2020-12 equivalent available so standalone JSON Schema validators catch as many errors early as possible:
   - `ref<T>` emits canonical path regex `"pattern": "^(?:\\$|[a-zA-Z_][A-Za-z0-9_$]*)(?:\\.[A-Za-z_$][A-Za-z0-9_$]*|\\[(?:0|[1-9][0-9]*|\"(?:[^\"\\\\]|\\\\.)*\")\\])*$"` so non-canonical paths like `"services[0]"` or `"$.a[01]"` are rejected structurally before core linking!
   - `quantity<D>` resolves known SI/declared units from `Env` and emits `"unit": { "type": "string", "enum": [...] }` (for fixed catalogs without dynamic imports) alongside `"value": { "type": "number" }` and `"additionalProperties": false`.
   - `derived` members emit `"readOnly": true` in Draft 2020-12 so OpenAPI / schema UIs mark them computed outputs.
   - `uint` emits `"type": "integer", "minimum": 0`, whole-string patterns emit `"^(?:" + re + ")$"`, `@doc` emits `"description"`, `@deprecated` emits `"deprecated": true`.

3. **Cover 3 — Two-stage hybrid validation pattern (Edge/UI + Semantic Gate)**:
   Documented as a first-class workflow in `json-schema` (`exportHybridBundle(model)`):
   - **Stage A (Frontend / Edge / LLM Constrained Decoding)**: Consume `bundle.jsonSchema` (plain Draft 2020-12) for fast field-level feedback, IDE autocompletion, or LLM grammar-constrained JSON generation.
   - **Stage B (Authoritative Core Gate)**: Feed the resulting document into `CompiledModel` / `TypeCompiler` (`bundle.ir`), which fills computed defaults, materializes `derived` / `$referrers`, checks `ref<T>` place integrity and graph `assert`s, and emits `E6001` / `W6001` / `I6001` diagnostics. Because `bundle.jsonSchema` was exported in `mode: 'input'`, UI forms never mistakenly demand `derived` or `hidden` properties before submission!

4. **Cover 4 — Host type & runtime sentinel covers**:
   - **`StaticInput<S>` vs `Static<S>`**: Eliminates schema duplication while preventing TypeScript callers from being forced to pass derived fields or receiving optional defaults on validated outputs.
   - **Branded `RefPath<'Service'>` + `resolveRef(root, path)`**: Keeps target types and canonical-place identity visible in TypeScript/Python/Rust without mutating object trees into cyclic references.
   - **`UNSET` (Python) and `MaybeAbsent<T>` (Rust) + `Type.BigInt()`**: Eliminates absent-vs-null conflation and `2^53 - 1` precision loss cleanly inside host runtimes.

5. **Cover 5 — Standard Schema v1 warning sideband (`withStandardOptions`)**:
   Prevents `W6001`/`I6001` diagnostics from vanishing behind Standard Schema v1's `{ value } | { issues }` interface via `{ failOnWarn, onWarnings }`.

### 4.4 Core JSON Schema Draft 2020-12 translation rules

| Decl IR node | Plain JSON Schema 2020-12 output | Notes (`mode: 'input'` vs `'output'`) |
|---|---|---|
| `prim(string \| bool \| null)` | `{ "type": "string" \| "boolean" \| "null" }` | `exact` (`losses: []`). |
| `prim(int)` / `prim(uint)` | `{ "type": "integer" }` (`"minimum": 0` for `uint`); or string pattern under `bigintJson: 'string-pattern'` | Records `int64_precision` unless `bigintJson: 'string-pattern'` covers arbitrary-precision transport. |
| `prim(float)` | `{ "type": "number" }` | Finite RFC 8259 numbers. |
| `lit(v)` | `{ "const": v }` | Records `int64_precision` if integer `\|v\| > 2^53 - 1`. |
| `range(lo, hi, excl)` | `{ "type": "integer" \| "number", "minimum": lo, "maximum" \| "exclusiveMaximum": hi }` | Exact when numeric; symbolic `const` bounds resolved statically where possible. |
| `pattern(re)` | `{ "type": "string", "pattern": "^(?:" + re + ")$" }` | Preserves Decl §3.6 whole-string anchored semantics. |
| `array(elem, lo, hi, excl)` | `{ "type": "array", "items": ..., "minItems"?: lo, "maxItems"?: adjHi }` | Exact. |
| `map(key, val)` | `{ "type": "object", "additionalProperties": valSchema, "propertyNames"?: keySchema }` | Exact for structural validation. |
| `record(members, open)` | `{ "type": "object", "properties": ..., "required": [...], "additionalProperties": open }` | `mode: 'input'`: `required` only; `defaulted` optional (Tier 0 constants get `"default"`, Tier 1–2 record `computed_default`); `derived` optional with `"readOnly": true`; `hidden` omitted. `mode: 'output'`: both `defaulted` and typed `derived` in `required`. |
| `union(arms)` / `isect(arms)` | `{ "anyOf": [...] }` / `{ "allOf": [...] }` | Structural match preserved (`fromJsonSchema` verifies Decl `E4013`/`E4014` discriminability on re-import). |
| `named` type declarations | Emitted under `"$defs": { "<Name>": ... }` referenced via `{ "$ref": "#/$defs/<Name>" }` | Annotations `@doc` -> `"description"`, `@deprecated` -> `"deprecated": true`. |
| `named("ref", [T])` | Canonical Decl path `pattern` + `"x-decl-ref"` (under `'embed'`) | Records `reference_target` (covered by `'embed'` + `CompiledModel` hybrid gate). |
| `named("quantity", [D])` | `{ "type": "object", "properties": { "value": { "type": "number" }, "unit": { "type": "string", "enum"?: [...] } }, "required": ["value", "unit"], "additionalProperties": false }` | Records `unit_quantity` (covered by `'embed'` + `CompiledModel`). |

---

## 5. Execution paths, caching, and performance architecture

Per [05. Semantic Core Strategy](05_semantic_core_strategy.md) §6.2 & §10 ("Consider separate execution paths for simple structural checks and relationship/derived evaluation when measurements justify them"), Stage 2 pairs two optimizations under strict differential verification:

### 5.1 Upgrading `CompiledModel` (`Programs`, linked template reuse, and dependency inspection)

Currently in [decl-ts/src/core-model.ts](../../decl-ts/src/core-model.ts) (and Rust/Python ports), `CompiledModel.runWithInputs` re-runs `linkModules` from scratch on every `validate` / `evaluate` invocation and discards `qengine` `Programs` ([decl-ts/src/qengine/programs.ts](../../decl-ts/src/qengine/programs.ts)) after each call. Stage 2 upgrades `CompiledModel` internals so:
1. A persistent `Programs` cache (`programsCache`) is constructed once per `CompiledModel` and passed into each `Engine` run (reusing compiled `Op` closures and `MemberPlan` layouts across calls while keeping mutable per-run `Env` roots, registries, and diagnostics isolated).
2. `StaticDependencyGraph` (`dependencies()`) is computed lazily once per `CompiledModel` / `CompiledSchema` and cached on the compiled handle, while `traceDependencies(...)` selectively enables `Engine` read tracking (`track = true`) only for that call so normal validation stays zero-overhead.
3. `TypeCompiler.compile(schema)` (TypeBox parity entry) aliases `schema.compile()` and returns the warm `CompiledSchema` handle holding cached `Programs`, precompiled structural validators, and dependency inspection methods (`dependencies`, `depsOf`, `dependentsOf`, `traceDependencies`).

### 5.2 Proven-equivalent structural fast path (`engineMode: 'auto' | 'core'`)

Schemas that describe pure structural shapes (matching typical Zod / TypeBox / Pydantic / JSON config workloads) do not need multi-round `$referrers` snapshotting, dependency slot graphs, or `qengine` framing on every request.

- **Static eligibility predicate (`isPureStructural(envelope)`)**: Computed once at schema compilation time. Returns `true` iff every declaration/type/member in the universe contains **none** of:
  - `ref<...>` types or `$referrers` expressions
  - `defaulted`, `derived`, `hidden`, `context`, `assert`, or `when` members
  - `type`-level `else` tails, refinement `preds`, `quantity<D>`, `dimension`, `unit`, `func`, or cross-module `import` / `re_export`.
- **Two execution modes**:
  - `engineMode: 'core'`: Always runs the full `CompiledModel` Semantic Core (`Env` + `qengine` + `Engine`).
  - `engineMode: 'auto'` (default): Uses the **fast structural validator** when `isPureStructural(envelope)` is `true` (precompiled pattern regex cache, closed-record known-key set check, pre-computed hierarchical union discriminator, canonical `(path, id)` diagnostic emission) and routes all relational/derived/constraint schemas through cached `CompiledModel` (`'core'`).
- **Strict differential invariant**: For every test input over a pure structural schema, `safeParse(input, { engineMode: 'auto' })` and `safeParse(input, { engineMode: 'core' })` **must produce identical parsed values and identical `SchemaIssue` lists** (same `code`, `severity`, `message`, `decl_path`, and canonical order). Both modes are cross-checked on every structural case in `tests/schema/`.

---

## 6. Conformance, benchmarks, and competitive comparison plan (Work Packages E & F)

### 6.1 Shared `tests/schema/` corpus & three-language parity

Following the pattern of `tests/api/` and `tests/ir/` ([tests/README.md](../../tests/README.md)):

- **Shared files**: `tests/schema/README.md`, `tests/schema/cases.json`, `tests/schema/expected.json`.
- **Per-language drivers and unit suites**:
  - `decl-ts/scripts/schema-corpus.ts` + `decl-ts/tests/schema_test.ts` (including TS `Static` / `StaticInput` inference, Tier 1 symbolic `$` scope, `tpl`, `.select` / `Expr.match` / `Expr.qty`, `~standard` + `withStandardOptions` warning sideband, and JSON Schema round-trip tests with zero WASM parser setup)
  - `decl-rs/examples/schema_corpus.rs` + `decl-rs/tests/schema_test.rs` (including `MaybeAbsent<T>`, `FromCoreValue`/`IntoCoreValue`, Tier 1 `field(...)` / `.select_where` / `Expr::match_on` / `Expr::qty`, and `--features serde` tests)
  - `decl-py/scripts/schema_corpus.py` + `decl-py/tests/schema_test.py` (including `Type.*`, `FieldProxy` `F`, `.select` / `Expr.match` / `Expr.qty`, `@dataclass`/`TypedDict` `schema_from_type` docstring metadata extraction, `UNSET`, and `bool`-not-`int` tests)
- **Parity integration**: [tests/parity/differential.py](../../tests/parity/differential.py) adds a `== schema:` section verifying byte-identical output across TS, Rust, and Python on:
  1. **Multi-source IR convergence**: `.decl` ([tests/ir/service_graph.decl](../../tests/ir/service_graph.decl)) == TypeScript `Type.*` + Symbolic `Expr` == Python `Type.*` / `@dataclass` `schema_from_type` + `F` == Rust `Type::*` + `Expr` == `fromJsonSchema` (`x-decl-*` round-trip, normalized IR excluding provenance).
  2. **Structural fast path vs Core parity**: `'auto'` and `'core'` agree byte-for-byte on valid nested configs, missing required keys (`E4002`), unknown closed keys (`E4003`), `open` records, type mismatches (`E4001`), union discrimination, range bounds, and patterns.
  3. **Host boundary precision & 3-state absence**: `9007199254740993` via `Type.BigInt()`, `E5008` overflow decoding large ints into bounded `number`, lexical `6.0` vs `"6"` JSON rules, Python `True` rejected by `Type.Integer()`, `UNSET` / `MaybeAbsent::Absent` distinct from explicit `null`, and `@doc`/`@deprecated` annotation preservation.
  4. **Service Graph relational validation & identity**: valid derivation (`endpoint`, `inbound_count`, `high_ports`), `self_link` error (`E6001`), distinct-place identity (`$.services[0]` vs `$.services[1]` with equal content + `resolveRef`), `W6001` warning (`failOnWarn` false vs true), `E4005` derived mismatch, `E4006` hidden supplied.
  5. **Bidirectional JSON Schema & Loss policy**: `lossPolicy: 'report'` sorting (`SchemaLoss[]`), `lossPolicy: 'strict'` raising `SchemaLossError` cleanly, `lossPolicy: 'embed'` emitting `x-decl-*` + `fromJsonSchema` reconstructing byte-identical normalized `decl-ir/v1` (`fidelity: 'exact'`), plus foreign non-portable regex rejection (`E4119`).
  6. **Forward/reverse dependency inspection**: byte-identical `dependencies()` (`nodes`, `edges` covering `'type'`, `'bound'`, `'ref'`, `'referrers'`, `'when'`, and `'diagnostic'`, plus `forward`, `reverse`, `forwardTransitive`, `reverseTransitive`), `depsOf()` / `dependentsOf()`, and `traceDependencies()` runtime traces (covering `instances`, `instancesByType`, `refs`, `outboundRefs`, `inboundRefs`, `constraints`, and per-constraint `assert:path#name` `forward` / `reverse` maps) across TS, Rust, and Python on the Service Graph.
  7. **`moltar`-aligned validation modes (`moltar_modes`)**: `moltar_nested_validation_modes` exercises union-arm propagation and the five structural validation modes (`assert_loose`, `assert_strict`, `parse_open`, `parse_strict`, `invalid_strict`) across TS, Rust, and Python.

### 6.2 In-repository synthetic validator benchmark (`tests/benchmarks/validator.json`)

Matches [tests/benchmarks/README.md](../../tests/benchmarks/README.md) with zero external packages:
- Manifest: `tests/benchmarks/validator.json` defining self-contained `moltar_structural` (`assert_loose`, `assert_strict`, `parse_open_auto`, `parse_strict_auto`, `parse_strict_core`, `invalid_strict_auto`) and `service_graph` (`CompiledModel` cached vs uncached) workloads at sizes `N = 100` and `N = 1000` (Service Graph capped at `min(N, 200)` topologies).
- Drivers: `decl-ts/scripts/validator-bench.ts`, `decl-rs/examples/vbench.rs` (including optional `--features serde` paths), and `decl-py/scripts/validator_bench.py`, checking accepted/rejected counts, warnings, and derived fields on every timed iteration.

### 6.3 Isolated external competitive comparison campaign (Work Package F)

Third-party comparison libraries and raw benchmark artifacts remain strictly outside git in `../decl-analysis/stage2-compare/`, executed via both `tests/benchmarks/compare.py` ([COMPARE.md](../../tests/benchmarks/COMPARE.md), Series A process runs) and warm in-process drivers (Series B):

1. **Preflight**: `python3 tests/benchmarks/compare_test.py -v` passes before timing, and `../decl-analysis/stage2-compare/preflight.py` verifies 100% boolean verdict, `W6001` warning count, and derived `url` equivalence across all 11 engine/library variants while recording the `moltar` `parseSafe` extra-key stripping vs Decl Specification §3.10 `open` preservation boundary.
2. **Workloads & candidates across [05. Semantic Core Strategy §6.4](05_semantic_core_strategy.md#64-comparison-experiments)**:
   - **Workload W1 (`moltar` nested `Fixture`, `N = 1000` across 5 modes: `assert_loose`, `assert_strict`, `parse_open`, `parse_strict`, `invalid_strict`)**:
     - TypeScript (`v24.21.0`): `decl-lang` (`TypeCompiler` `auto` & `core`), **TypeBox** `0.34.52`, **Typia** `15.4.1` (AOT-compiled via `ttsc` with `typescript@7.0.2`), and **Zod** `4.6.7`.
     - Python (`3.12.14`): `decl-lang` (`auto` & `core`), **Pydantic v2** `2.14.3` (`pydantic-core` `2.50.4`).
     - Rust (`1.97.1`): `decl-lang` (`CoreValue` & `serde_json::Value`, `auto` & `core`), **`serde` `1.0.229` (`serde_json`)** in an external isolated `--target-dir`.
   - **Workload W2 (`Service Graph`, `200` cyclic topologies)**:
     - Compares **authoring + workaround LOC**, **feature capability matrix** (`ref<T>`, `$referrers`, non-fatal `W6001` warnings, `When`, derived `url`, JSON Schema export, dependency graph tracing), **Series A one-shot process latency & child `maxrss`** via `compare.py` (`warmups: 1`, `samples: 5`, rotated process order, SHA-256 frozen manifests), and **Series B warm in-process throughput** (`warmups: 2`, `samples: 9`).
3. **Summary publication**: Domain-neutral measurements and explicit performance/ergonomic limits are recorded in [docs/PERFORMANCE.md](../PERFORMANCE.md#50-stage-2-schema-validators-and-cross-library-comparisons-2026-11-15).

---

## 7. Implementation sequence and Stage 2 exit criteria matrix

Implemented in three gated steps:

1. **Step 2A — `CompiledModel` caching + TypeScript reference (`decl-ts`) + `tests/schema/` corpus** — Completed.
2. **Step 2B — Rust (`decl-rs`) & Python (`decl-py`) ports + `differential.py` parity gate (`make format && make lint && make site && make verify`)** — Completed.
3. **Step 2C — In-repo `validator.json` benchmarks + isolated Work Package F `compare.py` & warm comparison (`../decl-analysis/stage2-compare/`) & [docs/PERFORMANCE.md](../PERFORMANCE.md) summary** — Completed.

### Stage 2 exit criteria verification matrix

| [Strategy §6.5](05_semantic_core_strategy.md#65-exit-criteria) criterion | Satisfied by this design |
|---|---|
| 1. Each language supports basic validator scenarios without file-based Decl | `schema.{ts,rs,py}` provide canonical TypeBox-inspired `Type.*` descriptors, language-neutral portable expressions (Tiers 0–2, zero parser/WASM), public `dependencies()` / `traceDependencies()` inspection, Python `schema_from_type` (`@dataclass`/`TypedDict`), and Rust traits/`serde`. |
| 2. Examples cover both ordinary checks and relationships/derivation with accurate capability/limit comparisons | W1 (structural config) & W2 (Service Graph with `ref<T>`, `$referrers`, derived values, forward/reverse dependency queries, and `warn` vs `error`) compare expressiveness, workaround code, and edge cases across Zod, TypeBox, Typia, Pydantic v2, and `serde`. |
| 3. Representative workloads have reproducible, correctness-checked benchmarks | `tests/benchmarks/validator.json` and `../decl-analysis/stage2-compare/` via `compare.py` enforce frozen SHA-256 manifests, output/diagnostic validation on every sample, and AB/BA ordering. |
| 4. Host-type mapping limits are documented and handled explicitly | §2 specifies JS `53-bit` / `bigint` / `E5008`, `6` vs `6.0`, Python `bool` exclusion, `UNSET`/`MaybeAbsent`, and `resolveRef`; §4 classifies all 4 loss boundaries, `lossPolicy` modes, and 5 active loss-coverage mechanisms (`x-decl-*` round-trip, structural narrowing, hybrid validation, host covers, warning sideband). |
| 5. Diagnostic and error contracts work with selected integration interfaces | Unified `SchemaIssue` (`$` root normalization), Standard Schema v1 (`~standard` + `withStandardOptions`), Python `@dataclass`/`TypedDict`, Rust `serde`/errors, and Draft 2020-12 `toJsonSchema` / `fromJsonSchema` all emit consistent diagnostics. |
