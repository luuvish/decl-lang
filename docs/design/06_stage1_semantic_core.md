# Stage 1 Design: Semantic Core Separation

Status: adopted architecture design — delivered (Stage 1 / Work Packages A–D, 2026-11-14).
Follow-up design for [05. Semantic Core Strategy](05_semantic_core_strategy.md) §5, §11 (Work Packages A–B), and §12.

## Framing and authority

The [normative specification](../specification/01_introduction.md) and the [design charter](02_design_decisions.md) remain the single source of truth for Decl semantics. This design specifies an internal architectural seam and a portable exchange contract (`decl-ir/v1`) for separating evaluation from `.decl` surface parsing and filesystem hosting.

Stage 1 enforces the constraints in [05. Semantic Core Strategy](05_semantic_core_strategy.md) §12:

- **No semantic revisions.** Existing types, evaluation order, `$referrers` rounds, numeric safety, and diagnostic ordering are preserved without altering any normative chapter.
- **No domain-specific keywords.** Network, hardware, and service-topology concepts remain library models.
- **No Stage 2 ergonomic adapters.** Host-native schema builders (Zod, Pydantic, `serde` styles) belong to Stage 2 once the core IR and execution contract are stable.
- **No Stage 3 temporal semantics.** Cross-snapshot transition contracts and persistent entity IDs remain excluded.
- **No arbitrary host callbacks in portable IR.** Any non-portable extension must be declared explicitly and rejected by default in portable compilation mode.
- **Three-language parity preserved.** Following [AGENTS.md](../../AGENTS.md), every observable change lands across TypeScript, Rust, and Python together and remains gated by `make verify`.

---

## 1. Current implementation boundary classification (Work Package A)

Auditing [`decl-ts/src/`](../../decl-ts/src), [`decl-rs/src/`](../../decl-rs/src), and [`decl-py/src/decl/`](../../decl-py/src/decl) shows that the evaluation engine is already roughly 90% syntax-independent: the checker, type resolver, subsumption engine, reference tree-walker, and incremental query engine (`qengine`) already operate on declaration records rather than `.decl` source text.

### 1.1 Module layer map

| Layer | TypeScript (`decl-ts/src/`) | Rust (`decl-rs/src/`) | Python (`decl-py/src/decl/`) | Current responsibility & Stage 1 disposition |
|---|---|---|---|---|
| **1. Decl surface frontend** | `tree-sitter-decl/`, `parse.ts`, `fmt.ts` | `parse.rs`, `fmt.rs` | `_tree_sitter/`, `parse.py`, `fmt.py` | CST parsing (`E2001`), CST→AST lowering, 0-based `Loc` attachment, canonical `.decl` formatting. Stays outside the Semantic Core. |
| **2. Semantic Core** | `ast.ts`, `semantics.ts`, `subsume.ts`, `infer.ts`, `checker.ts`, `engine.ts`, `qengine/*`, `pipeline.ts` (`runPipeline`) | `ast.rs`, `semantics.rs`, `semantics/*`, `subsume.rs`, `infer.rs`, `checker.rs`, `engine.rs`, `qengine/*`, `pipeline.rs` (`run_pipeline`) | dict AST (`parse.py`), `semantics.py`, `subsume.py`, `infer.py`, `checker.py`, `engine.py`, `qengine/*`, `pipeline.py` (`run_pipeline`) | Pure declaration/type/expression model, `std.units` SI catalog (`D15`), type resolution (`Env`), subsumption `⊑`, expression inference, static validation, lazy + incremental query evaluation ([qengine/DESIGN.md](../../decl-ts/src/qengine/DESIGN.md)), multi-round `$referrers`, root-cause invalidation, canonical JSON serialization, and `readJson`. |
| **3. Universe, linking & packages** | `host.ts`, `node.ts`, `module.ts`, `package.ts` | `module.rs`, `package.rs` | `module.py`, `package.py` | **Split point.** `loadModules` mixes filesystem I/O and `parseSource` (`E3004`, `E2001`) with pure graph linking (`E3001`, `E3005`, `E3006`, `E3007`, `E3018`, `E4073`). Pure `linkModules` moves into Core; file I/O and `decl.toml`/`decl.lock` stay in Host/Package. |
| **4. Host adapters, rendering & tooling** | `yaml.ts`, `render.ts`, `session.ts`, `repl.ts`, `lsp-core.ts`, `lsp.ts`, `lsp-web.ts`, `api.ts`, `cli.ts`, `conformance.ts`, `core.ts`, `index.ts` | `yaml.rs`, `render.rs`, `session.rs`, `repl.rs`, `lsp.rs`, `api.rs`, `cli.rs`, `conformance.rs`, `lib.rs` (+ runtime diagnostic modules) | `yaml.py`, `render.py`, `session.py`, `repl.py`, `lsp.py`, `api.py`, `cli.py`, `conformance.py`, `__init__.py` | YAML 1.2 Core Schema I/O, `@render` templates/fan-out (`E7xxx`), stateful undo/redo `Session`, REPL, LSP, CLI, corpus runner, and existing file-based library entries. Unchanged externally. |
| **5. Domain libraries & models** | `docs/examples/*.decl`, `examples/*/*.decl` | *(shared inputs)* | *(shared inputs)* | Pure user-space models (Service Graph, Hardware Interconnect, API/Config, Test Generation, Network Fabric). Zero domain rules in runtime source files. |

Note on existing entry points: [`decl-ts/src/core.ts`](../../decl-ts/src/core.ts) already provides a platform-neutral browser bundle (`decl-lang/core`) backed by [`Host`](../../decl-ts/src/host.ts), while [`decl-ts/src/pipeline.ts`](../../decl-ts/src/pipeline.ts) splits `runPipeline(decls)` (AST-level) from `evaluateSource(source)` (parser + checker + evaluator). However, `core.ts` still assumes `.decl` source strings or internal unversioned AST objects rather than a portable, file-free semantic IR contract.

### 1.2 Concrete coupling points discovered in code

Inspection across the three codebases identified five specific seams where syntax, host marshaling, or parser-specific representations leak into the semantic layer:

1. **Syntax-only `paren` node and `E4052` precedence check ([`checker.ts`](../../decl-ts/src/checker.ts#L152-L161)).**
   `walkExpr` in `checker.{ts,rs,py}` emits `E4052` (`??` mixed with `&&`/`||` without parentheses) whenever a `??` node has a direct `&&` or `||` child. Currently `parse` wraps parenthesized subexpressions in `{ e: 'paren', x }` so `walkExpr` sees `paren` instead of `&&`/`||`, while `engine.{ts,rs,py}` and `qengine/programs` unwrap `paren` transparently. Because `E4052` enforces a `.decl` source-text disambiguation rule and expression trees already represent precedence unambiguously, `E4052` belongs in a pre-IR surface-syntax check (`checkSurface`) over parsed ASTs. Portable IR then omits `paren` completely without generating false `E4052` errors on programmatic expression trees.

2. **Inconsistent array-size bound lowering ([`parse.ts`](../../decl-ts/src/parse.ts#L293-L319)).**
   `parse` lowers `range_type` endpoints using `BigInt` (`constNum`) and keeps `excl: boolean`, whereas `array_type` converts literal bounds via JavaScript `Number(...)` and eagerly decrements `..<` (`hi - 1`), keeping `excl` only when `hi` is a symbolic `const` name. Portable IR must represent both `range` and `array` bounds uniformly with tagged lossless integers/floats/`const` references and an explicit `excl` flag, preserving exact values during lowering.

3. **Implicit five-kind member encoding ([`ast.ts`](../../decl-ts/src/ast.ts#L27-L33), [`parse.ts`](../../decl-ts/src/parse.ts#L433-L458)).**
   `MemberAst` encodes the five semantic member kinds (D4 amended, D34) through combinations of booleans: `{ m: 'value', opt: false }` (required), `{ m: 'value', opt: true, dflt: undefined }` (optional), `{ m: 'value', opt: true, dflt }` (defaulted), `{ m: 'derived', hidden: undefined }` (derived), and `{ m: 'derived', hidden: true }` (hidden). Portable IR makes all five member kinds distinct variants (`required`, `optional`, `defaulted`, `derived`, `hidden`) so invalid combinations cannot be constructed. Also, object spread entries currently use sentinel key `"..."` paired with `{ e: 'spread', expr }` ([`parse.ts`](../../decl-ts/src/parse.ts#L583-L586)); IR replaces that sentinel with an explicit `{ kind: 'kv' | 'spread' }` union.

4. **Lossy host JSON marshaling in [`api.ts`](../../decl-ts/src/api.ts#L106-L162) and [`api.py`](../../decl-py/src/decl/api.py#L121-L188).**
   In the existing high-level API, passing an in-memory object routes through `JSON.stringify(doc)` before `readJson(...)`, which throws on TypeScript `bigint` and collapses integral floats such as `6.0` into `"6"` (which `readJson` then interprets as integer `6`). Conversely, `evaluate()` deserializes canonical engine output with `JSON.parse(eng.serialize(...))`, silently rounding integers outside `±(2^53 - 1)` in JavaScript. The Stage 1 Core API must support lossless canonical JSON text (`CoreInput::Json`, `outputsJson`) and lossless typed `CoreValue` structures alongside optional host-native convenience helpers.

5. **File-path assumptions in `Diagnostic` ([`api.ts`](../../decl-ts/src/api.ts#L59-L75), [`ast.rs`](../../decl-rs/src/ast.rs#L22-L39)) and `loadModules` ([`module.ts`](../../decl-ts/src/module.ts#L27-L200)).**
   `api.{ts,rs,py}` formats `§12.2` reports by calling `tagged(file, d)` and attaches `location: { file, line, col }` whenever `d.loc` exists; in Rust, expression locations live in thread-local `EXPR_LOCS` keyed by `Rc<Expr>` pointer address. File-free models require an explicit, portable provenance descriptor (`IrOrigin`) carried directly on IR nodes (using 1-based line/column coordinates when present) and a deterministic `file` fallback rule when no source file exists. Meanwhile, `loadModules` must be decomposed into I/O resolution (`openModules`) and a pure linking pass (`linkModules`) that operates on in-memory `IrModule[]` / `Decl[]`.

---

## 2. Architecture alternatives considered

| Option | Description | Evaluation | Decision |
|---|---|---|---|
| **A. Direct `ast.{ts,rs}` JSON dump** | Serialize the current parser AST directly as JSON. | Leaks `.decl`-specific `paren` nodes (`E4052`), tree-sitter 0-based UTF-16 `Loc`, unserializable `bigint` values, sentinel `"..."` spread keys, and Rust's thread-local `EXPR_LOCS`. | **Rejected** |
| **B. Post-resolution / `qengine` bytecode IR** | Lower declarations into resolved `RT` graphs and `qengine` instruction plans. | Eliminates uninstantiated generic declarations (`type Vec<T, N: int>`), bypasses static-checker rules (`E4013`, `E4030`, `E4094`), and cannot serve `inspect` / `model.describe` metadata queries. | **Rejected** |
| **C. Declaration-level Semantic IR (`decl-ir/v1`)** | Versioned, syntax-free declaration/module-graph IR isomorphic to normalized semantic declarations, lowered directly in memory into `Env` + `checker` + `qengine`/`Engine`. | Preserves 100% of static checks, generic parameterization, `$referrers`, annotations, and exact numeric semantics without `.decl` syntax or file I/O coupling. | **Selected** |

**Why Option C works best for Decl:** Decl's static type system (`subsumes`, hierarchical union discrimination, `$parent`/`$root`/`$key` context obligations, generic instantiation) operates on declaration-level types and expressions before evaluation. Keeping `decl-ir/v1` at the declaration/module-graph level lets both the `.decl` parser and future Stage 2 host builders target one semantic contract with zero loss of checking power.

---

## 3. Portable Semantic IR v1 draft (`decl-ir/v1`, Work Package B)

`decl-ir/v1` is a JSON-serializable, language-neutral data contract representing a self-contained evaluation universe.

### 3.1 Top-level envelope and module graph

```json
{
  "ir_version": "1.0",
  "entry": "main",
  "modules": [
    {
      "id": "main",
      "declarations": [],
      "origin": { "source": "main.decl" }
    }
  ],
  "extensions": []
}
```

- **`ir_version`**: Fixed string `"1.0"` for v1. Unknown versions fail closed during `parseIr` / `compileModel` with an IR validation error before checking or evaluation.
- **`entry`**: The `id` of the entry `IrModule` in `modules`. Exported `output` declarations on the entry module define the default outputs of the universe (§5.5).
- **`modules`**: Ordered list of self-contained `IrModule` objects (`{ id, declarations, origin? }`). Within `import` and `re_export` declarations, `from` names another `IrModule.id` inside the same envelope, allowing multi-module universes (including `examples/svcgraph/` and package graphs already resolved by a host) to cross language boundaries without filesystem access.
- **`extensions`**: Declared list of non-portable extension identifiers required by the model (default `[]`). In Stage 1, any non-empty `extensions` list is rejected by `compileModel` unless an explicit opt-in capability flag is supplied, and evaluation reports `portable: false` whenever non-portable extensions are permitted.

### 3.2 Lossless scalar, quantity, and bound encoding

To preserve arbitrary-precision integers and the strict `int` vs `float` distinction across TypeScript (where JSON numbers collapse `6.0` and round beyond `2^53 - 1`), Python, and Rust:

- **`IrScalar`**: Always tagged by kind `"k"`:
  - `{ "k": "int", "v": string }` — canonical base-10 integer matching `^-?(0|[1-9][0-9]*)$` (arbitrary precision, e.g. `"-9007199254740993"`).
  - `{ "k": "float", "v": string }` — finite IEEE-754 decimal lexeme containing `.` or exponent (`e`/`E`), e.g. `"6.0"`, `"0.25"`. `NaN` and `±Infinity` are invalid in IR and rejected on deserialization.
  - `{ "k": "bool", "v": boolean }`
  - `{ "k": "string", "v": string }`
  - `{ "k": "null" }`
- **`IrBound`** (for `range` types and `array` size constraints):
  - `{ "k": "int", "v": string }` | `{ "k": "float", "v": string }` | `{ "k": "const", "name": string }`.
- **Quantity literals** (expressions):
  - `{ "e": "quantity", "num": string, "unit": string }` where `num` is canonical finite numeric text (parsed as float magnitude in the given unit, matching §3.16 / `unitlit`).

### 3.3 Core node schemas

#### Types (`IrType`, discriminated by `"k"`)
- `prim`: `{ "k": "prim", "name": "int" | "uint" | "float" | "bool" | "string" | "null" }`
- `lit`: `{ "k": "lit", "value": IrScalar }`
- `range`: `{ "k": "range", "lo": IrBound, "hi": IrBound, "excl": boolean }`
- `pattern`: `{ "k": "pattern", "re": string }`
- `record`: `{ "k": "record", "members": IrMember[], "open": boolean }`
- `map`: `{ "k": "map", "key": IrType, "val": IrType }`
- `array`: `{ "k": "array", "elem": IrType, "lo"?: IrBound, "hi"?: IrBound, "excl"?: boolean }`
- `union`: `{ "k": "union", "arms": IrType[] }`
- `isect`: `{ "k": "isect", "arms": IrType[] }`
- `func`: `{ "k": "func", "params": IrType[], "ret": IrType }`
- `named`: `{ "k": "named", "name": string, "args": IrType[], "preds"?: IrExpr[], "ext"?: IrType }`

#### Members (`IrMember`, discriminated by `"m"`)
Every member kind from D4/D34 is explicit; annotations and optional provenance may attach to any member:
- `required`: `{ "m": "required", "name": string, "type": IrType }`
- `optional`: `{ "m": "optional", "name": string, "type": IrType }`
- `defaulted`: `{ "m": "defaulted", "name": string, "type": IrType, "expr": IrExpr }`
- `derived`: `{ "m": "derived", "name": string, "type"?: IrType, "expr": IrExpr }`
- `hidden`: `{ "m": "hidden", "name": string, "type"?: IrType, "expr": IrExpr }` *(where `name` carries its trailing `$`, e.g. `"weight$"` per D34)*
- `context`: `{ "m": "context", "variable": "$parent" | "$root" | "$key", "type": IrType }`
- `assert`: `{ "m": "assert", "name": string, "cond": IrExpr, "tail"?: IrElseTail }`
- `when`: `{ "m": "when", "cond": IrExpr, "body": IrMember[] }`

#### Expressions (`IrExpr`, discriminated by `"e"`)
- `lit`: `{ "e": "lit", "value": IrScalar }`
- `quantity`: `{ "e": "quantity", "num": string, "unit": string }`
- `template`: `{ "e": "template", "parts": ({ "k": "text", "v": string } | { "k": "expr", "expr": IrExpr })[] }`
- `name`: `{ "e": "name", "name": string }`
- `ctx`: `{ "e": "ctx", "name": "$this" | "$parent" | "$root" | "$key" | "$path" }`
- `referrers`: `{ "e": "referrers", "type": string, "member": string }`
- `obj`: `{ "e": "obj", "entries": ({ "kind": "kv", "key": string, "val": IrExpr } | { "kind": "spread", "expr": IrExpr })[] }`
- `arr`: `{ "e": "arr", "items": { "spread": boolean, "expr": IrExpr }[] }`
- `comp`: `{ "e": "comp", "head": IrExpr, "clauses": { "v": string, "iter": IrExpr, "filters": IrExpr[] }[] }`
- `mapcomp`: `{ "e": "mapcomp", "key": IrExpr, "val": IrExpr, "clauses": { "v": string, "iter": IrExpr, "filters": IrExpr[] }[] }`
- `bin`: `{ "e": "bin", "op": string, "l": IrExpr, "r": IrExpr }`
- `un`: `{ "e": "un", "op": string, "x": IrExpr }`
- `if`: `{ "e": "if", "c": IrExpr, "t": IrExpr, "f": IrExpr }`
- `lambda`: `{ "e": "lambda", "params": string[], "body": IrExpr }`
- `call`: `{ "e": "call", "fn": IrExpr, "args": IrExpr[] }`
- `member`: `{ "e": "member", "x": IrExpr, "name": string, "safe"?: boolean }`
- `index`: `{ "e": "index", "x": IrExpr, "i": IrExpr }`
- `with`: `{ "e": "with", "base": IrExpr, "patch": IrExpr }`
- `pattern`: `{ "e": "pattern", "re": string }`
- `match`: `{ "e": "match", "subject": IrExpr, "arms": { "v": string, "type"?: IrType, "body": IrExpr }[] }`

Note: There is **no `paren` expression** in `decl-ir/v1`.

#### Declarations (`IrDecl`, discriminated by `"d"`)
All declarations share optional `"exported"?: boolean`, `"annotations"?: IrAnnotation[]`, and `"origin"?: IrOrigin`:
- `type`: `{ "d": "type", "name": string, "params"?: { "name": string, "type"?: IrType }[], "type": IrType, "tail"?: IrElseTail }`
- `const`: `{ "d": "const", "name": string, "type"?: IrType, "expr": IrExpr }`
- `func`: `{ "d": "func", "name": string, "params": { "name": string, "type": IrType }[], "ret"?: IrType, "body": IrExpr }`
- `output`: `{ "d": "output", "name": string, "type": IrType, "expr": IrExpr }`
- `input`: `{ "d": "input", "name": string, "type": IrType, "fallback"?: IrExpr }`
- `diagnostic`: `{ "d": "diagnostic", "name": string, "params": { "name": string, "type": IrType }[], "severity": "error" | "warn" | "info", "template": TemplatePart[] }`
- `dimension`: `{ "d": "dimension", "name": string, "terms"?: { "name": string, "exp": number }[] }`
- `unit`: `{ "d": "unit", "name": string, "dim"?: string, "factor"?: IrExpr, "base"?: string }`
- `import`: `{ "d": "import", "from": string, "names"?: { "name": string, "as"?: string }[], "ns"?: string }`
- `re_export`: `{ "d": "re_export", "from": string, "names": { "name": string, "as"?: string }[] }`

Where `IrElseTail` is `{ "t": "inline", "severity": "error" | "warn" | "info", "template": TemplatePart[] } | { "t": "ref", "name": string, "args": IrExpr[] }`, and `IrAnnotation` is `{ "name": string, "args": IrExpr[], "origin"?: IrOrigin }`. Annotations remain inert metadata (`D4`, §5.10) for downstream tooling (`render`) and inspection, while `checkModule` continues emitting `W0001` for unrecognized annotation names unless disabled/handled per §5.10.

### 3.4 Versioning, canonicalization, and runtime representation rule

- **Canonical wire format**: `serializeIr` emits compact single-line UTF-8 JSON with deterministic field order per schema object, matching Decl's canonical JSON conventions (§10.6). Optional fields (`exported: false`, empty `annotations`, absent `origin`, absent `safe`) are omitted in canonical form so structurally identical models yield identical IR bytes once provenance is stripped or normalized.
- **Validation on `parseIr`**: Deserialization validates schema shape, required keys, discriminator values, finite numeric lexemes, non-empty identifiers, valid `ir_version`, and module `id` uniqueness/reference existence, failing closed with structured diagnostics rather than throwing untyped exceptions across FFI/language boundaries.
- **No JSON round-trip in hot paths**: In-memory execution (`ModelBuilder` → `compileModel` → `CompiledModel`) builds native IR structs and lowers directly to `Decl[]` / `Env` / `qengine` `Programs` without serializing to JSON strings ([05_semantic_core_strategy.md](05_semantic_core_strategy.md) §4.2).

### 3.5 Provenance (`IrOrigin`) and diagnostic equivalence contract

To reconcile file-based `.decl` reports (§12.2) with file-free host models:

- `IrOrigin = { "source": string, "line"?: number, "col"?: number, "end_line"?: number, "end_col"?: number }` uses **1-based** `line` and `col` (unlike internal tree-sitter `Loc` which is 0-based). Lowering converts `sl + 1` / `sc + 1` at the frontend boundary and translates back only when populating internal `Loc` spans for LSP/CLI compatibility.
- **Diagnostic `file` resolution**:
  - When evaluating `.decl` modules through `cli` / `api`, existing file tagging rules remain byte-identical (entry module uses the path given; imported modules use absolute paths).
  - For file-free Core models, `Diagnostic.file` resolves to `decl.origin?.source ?? module.origin?.source ?? module.id` (default `module.id` is `"<model>"` for single-module builders).
  - `Diagnostic.location` is populated if and only if `origin` supplies `line` and `col` on a compile-time finding.
- **Cross-frontend equivalence rule** ([05_semantic_core_strategy.md](05_semantic_core_strategy.md) §5.3 item 1): When comparing a `.decl` model with an equivalent builder-constructed model, equivalence asserts exact equality of:
  1. Normalized `IrEnvelope` (with `origin` fields omitted),
  2. Evaluated canonical JSON outputs (`outputsJson`) in declaration order, and
  3. Sorted `Diagnostic[]` over `(code, id, severity, message, path)`, while `file` and `location` are checked separately against each frontend's provenance policy.

---

## 4. Common core builder and execution API contract (Work Package B)

Stage 1 exposes a shared low-level Core API from each language's core namespace:
- **TypeScript**: [`decl-lang/core`](../../decl-ts/src/core.ts) (`decl-ts/src/ir.ts`, `decl-ts/src/core-model.ts`)
- **Rust**: `decl_lang::core` ([`decl-rs/src/lib.rs`](../../decl-rs/src/lib.rs) re-exporting `ir` and `core_model`)
- **Python**: `decl.core` ([`decl-py/src/decl/__init__.py`](../../decl-py/src/decl/__init__.py) / `decl/ir.py`, `decl/core_model.py`)

Names follow each language's casing conventions (`camelCase` in TypeScript, `snake_case` in Rust and Python) while matching exact semantics and data shapes.

### 4.1 Programmatic model construction (`defineModel` / `ModelBuilder`)

A low-level semantic builder constructs `IrEnvelope` directly without string code generation or parsing:

```ts
// Conceptual TypeScript shape (mirrors Rust & Python builders 1:1)
const envelope: IrEnvelope = defineModel('main', (m) => {
  m.type('Port', t.range(t.int(1024n), t.int(65535n)));
  m.type('Service', t.record([
    m.required('name', t.pattern('[a-z][a-z0-9-]*')),
    m.defaulted('port', t.named('Port'), e.int(8080n)),
    m.derived('endpoint', e.template([e.name('name'), ':', e.name('port')])),
  ]));
  m.output('demo', t.named('Service'), e.obj({ name: e.str('gateway') }), { exported: true });
});
```

- Constructor helpers cover all `IrType` (`t.*`), `IrMember` (`m.*`), `IrExpr` (`e.*`), and `IrDecl` (`d.*`) forms 1:1.
- Multi-module models are composed by passing multiple `IrModule` entries into `defineUniverse(entryId, modules)` or adding module units to a universe builder.

### 4.2 Frontend bridge and wire serialization

| Operation | Signature (conceptual) | Behavior |
|---|---|---|
| `sourceToIr` | `(source: string, moduleId?: string) -> IrParseResult` | Parses `.decl`, runs surface-syntax checks (`E4052`), lowers AST to single-module `IrEnvelope` (or returns parse/surface errors). |
| `universeToIr` | `(entryPath: string) -> IrParseResult` | Uses host `loadModules` to parse an entry `.decl` and its imports/packages into a self-contained multi-module `IrEnvelope`. *(Lives in host-enabled modules outside browser/pure-IR paths.)* |
| `serializeIr` | `(envelope: IrEnvelope) -> string` | Validates and writes canonical compact UTF-8 JSON for `decl-ir/v1`. |
| `parseIr` | `(jsonText: string) -> Result<IrEnvelope, CoreDiagnostic[]>` | Parses via lossless lexical JSON (`readJson`), validates `ir_version`, scalars, references, and `extensions`; fails closed on invalid input. |

### 4.3 Compilation, execution, validation, and inspection

1. **Lossless Input & Value Types (`CoreInput`, `CoreValue`)**:
   - `CoreInput` explicitly distinguishes `{ kind: 'json', text: string }` (parsed via `readJson`, keeping `6.0` as float and large ints exact), `{ kind: 'yaml', text: string }` *(optional host adapter helper, outside minimal pure core)*, and `{ kind: 'value', value: CoreValue }` (a tagged lossless value representation supporting `BigInt` / arbitrary-precision ints, floats, strings, bools, null, arrays, and ordered maps — never routed through `JSON.stringify`).
2. **`compileModel(envelope, options?) -> CompileResult`**:
   - Validates the IR envelope (including rejecting non-empty `extensions` in default portable mode).
   - Lowers each `IrModule` into `Decl[]`, runs pure `linkModules` (checking `E3001`, `E3005`, `E3006`, `E3007`, `E3018`, `E4073`), executes `checkModule` (without re-running `E4052`), and prepares shared `qengine` `Programs`.
   - Returns `{ ok, model?, diagnostics, portable }` where `diagnostics` uses `§12.2` field order and canonical path sorting.
3. **Methods on `CompiledModel`**:
   - `model.check() -> Diagnostic[]`: returns static diagnostics recorded at compile time.
   - `model.validate(inputs?) -> ValidateResult`: binds `inputs` (`Record<string, CoreInput>`), runs evaluation + constraint validation, and returns `{ ok, diagnostics, portable }`.
   - `model.evaluate(options?) -> EvaluateResult`: binds `inputs`, forces requested `outputs` (default: entry module's exported outputs), and returns `{ ok, outputsJson: Record<string, string>, outputsValue: Record<string, CoreValue>, diagnostics, portable }`. Each entry in `outputsJson` is byte-identical to `Engine.serialize` canonical JSON.
   - `model.inspect() -> ModelSummary`: returns a deterministic, versioned structural description of the compiled model — modules, declared `types` (with member kinds, types, defaults, derived flags, `ref<T>` edges, and `$referrers` queries), `constraints` (`assert` IDs and type-level `else` rules), `diagnostics` templates, `inputs`, and `outputs` — laying the foundation for Stage 2 adapters and MCP `model.describe` without adding new core semantics.

---

## 5. Compatibility risks and regression plan

| Risk | Affected area | Mitigation | Regression coverage |
|---|---|---|---|
| **CLI / LSP / REPL byte-for-byte parity breaks** | `api`, `cli`, `lsp`, `repl`, `session` | Keep existing public APIs and CLI entrypoints intact; extract pure `linkModules` and `ast <-> ir` lowering underneath without changing existing diagnostic messages or formatting. | Full `make verify` gate (1,316 differential rows across `validation/`, `modules/`, `packages/`, `golden/`, `cli/`, `api/`, `lsp/`, `repl/`, `render/`, `internal/`). |
| **`E4052` precedence false positives or misses** | `.decl` parser / static checker | Run `checkSurface` (`E4052`) on parsed ASTs *before* stripping `paren` during lowering to IR; keep `checkModule` on pure semantic rules. | Existing `tests/validation/invalid/` fixtures for `E4052` + new `tests/ir/` test confirming programmatic `bin('??', bin('&&', ...))` does not spuriously trigger `E4052`. |
| **Integer `> 2^53` or `6.0` vs `6` precision loss** | IR JSON wire, `CoreInput`, `CoreValue`, `array` bounds | Represent IR numbers as tagged `{ k: 'int' | 'float', v: string }` strings; normalize `array_type` bounds without JS `Number(...)` truncation; accept `CoreInput` JSON text or lossless `CoreValue` without `JSON.stringify`. | Existing [`tests/internal/checks.json`](../../tests/internal/checks.json) (`semantics.number_text`, `parse.json_documents`) + new `tests/ir/` large-integer (`9007199254740993`) and integral-float (`6.0`) fixtures. |
| **Incremental `qengine` identity & Rust `EXPR_LOCS` side table** | `qengine/programs`, `decl-rs/src/ast.rs` | `compileModel` lowers `IrEnvelope` once into immutable AST/plan nodes shared across `model.validate`/`model.evaluate` calls; IR origins convert cleanly to optional `Loc` during lowering without relying on pointer identity for semantics. | `engine.shared_programs`, `engine.reference_round_reuse`, `session.retained_edits` in `tests/internal/checks.json`. |
| **Rust/Python/TS lint & doc gates** | `decl-rs`, `decl-py`, `decl-ts` | Every new public symbol gets rustdoc (`#![warn(missing_docs)]` in [`decl-rs/src/lib.rs`](../../decl-rs/src/lib.rs#L5)), Python docstring (`ruff` D1) + `mypy` annotations, and TSDoc + ESLint compliance. | `make lint` (`tsc`, `eslint`, `prettier`, `cargo fmt`, `clippy`, `rustdoc`, `ruff`, `mypy`, `scripts/version.mjs`). |

---

## 6. Smallest vertical slice, implementation sequence, and exit criteria (Work Packages C & D)

### 6.1 Smallest vertical slice

The minimal end-to-end proof uses the canonical **Service Graph** model (adapted from [`site/src/samples/hero.decl`](../../site/src/samples/hero.decl)) extended with two boundary checks (`scaled` warning assertion and a `> 2^53` `trace_id` integer):

- **Types**: `Service` (required `name: /[a-z][a-z0-9-]*/`, defaulted `port?: 1024..65535 = 8080`, defaulted `replicas?: 1..64 = 1`, optional `trace_id?: int`, derived `endpoint = "${name}:${port}"`, derived `inbound_count = std.array.count($referrers(Link, "target"))`, warning constraint `assert scaled: replicas in 1..16 else warn ...`), `Link` (`source: ref<Service>`, `target: ref<Service>`, error constraint `assert different_services: source != target else error ...`), `Topology` (`services: Service[]`, `links: Link[]`).
- **Roots**: `export output demo: Topology` (generating `gateway` + `auth` with `trace_id: 9007199254740993` and a link between them) and `input deployed: Topology`.

Shared conformance cases added under a new corpus `tests/ir/` and verified across TypeScript, Rust, and Python:

1. **`ir_roundtrip`**: Parse the `.decl` Service Graph with `sourceToIr`, strip `origin`, serialize with `serializeIr`, and assert byte-for-byte equality with `serializeIr` of the `ModelBuilder`-constructed `IrEnvelope` (and `parseIr(serializeIr(env))` round-trip idempotence).
2. **`eval_default`**: Compile both `.decl`-sourced IR and builder-sourced IR via `compileModel` and assert byte-identical `outputsJson["demo"]` (verifying derived `endpoint`, `$referrers` `inbound_count`, and exact `9007199254740993` serialization).
3. **`validate_bound_inputs`**: Validate three `deployed` documents (valid document; self-link error; over-replica warning) via both `.decl` and builder IR and assert identical sorted `(code, id, severity, message, path)` diagnostics.
4. **`fail_closed_ir`**: Verify `parseIr` and `compileModel` deterministically reject an unknown `ir_version` (`"2.0"`), a non-canonical float (`"NaN"`), and an unpermitted non-empty `extensions` list (`["host.db"]`).

### 6.2 Implementation sequence

1. **Slice Step 1 — Internal seams (no public IR API yet)** *(Completed — commit `9eabcbf`)*:
   - Extract pure `linkModules` from file I/O in `module.{ts,rs,py}`.
   - Split surface check `checkSurface` (`E4052`) out of `checkModule` in `checker.{ts,rs,py}` (called automatically by `evaluateSource`, `api`, `cli`, `lsp`, `session` so external behavior is unchanged).
   - Gate: `make lint && make verify` green across all three implementations.
2. **Slice Step 2 — Reference implementation (`decl-ts`) + shared `tests/ir/` corpus** *(Completed — commit `9eabcbf`)*:
   - Implement `decl-ts/src/ir.ts` (`decl-ir/v1` types, `sourceToIr`, `universeToIr`, `parseIr`, `serializeIr`, `irToDecls`) and `decl-ts/src/core-model.ts` (`defineModel` builders, `compileModel`, `CompiledModel`, `ModelSummary`, lossless `CoreInput`/`CoreValue`), re-exported from [`decl-ts/src/core.ts`](../../decl-ts/src/core.ts).
   - Author the `tests/ir/` corpus and expected golden outputs + `decl-ts/tests/ir_test.ts`.
3. **Slice Step 3 — Faithful Rust & Python ports + parity harness integration** *(Completed — commit `9eabcbf`)*:
   - Port `ir.{rs,py}` and `core_model.{rs,py}` in [`decl-rs/src/`](../../decl-rs/src) and [`decl-py/src/decl/`](../../decl-py/src/decl), exported via `decl_lang::core` and `decl.core`.
   - Add `decl-rs/tests/ir_test.rs` and `decl-py/tests/ir_test.py`, and add `ir` rows to `tests/parity/differential.py` (following [`tests/README.md`](../../tests/README.md) and [`tests/api/README.md`](../../tests/api/README.md)).
   - Gate: `make lint && make verify` green with 0 differences across all three implementations.

### 6.3 Stage 1 exit criteria verification matrix

| [Strategy §5.3](05_semantic_core_strategy.md#53-exit-criteria) criterion | How this design satisfies and proves it |
|---|---|
| 1. `.decl` and host API produce equivalent IR, values, and diagnostics with explicit provenance handling | `tests/ir/` `ir_roundtrip`, `eval_default`, and `validate_bound_inputs` assert identical normalized `decl-ir/v1`, canonical JSON outputs, and `(code, id, severity, message, path)` diagnostics; §3.5 defines explicit `IrOrigin` provenance. |
| 2. Existing service graphs, configs, generation, and hardware examples retain behavior | Zero changes to CLI/LSP/REPL/YAML/`@render`; existing `tests/golden/`, `tests/render/`, and `tests/validation/` remain unmodified and pass. |
| 3. Host functions cannot enter portable core implicitly; non-portable extensions identified explicitly | `IrEnvelope.extensions` defaults to `[]`; non-empty lists fail closed in portable `compileModel`, and permitted extensions mark `portable: false` on compile and evaluation results. |
| 4. Decisions and tests cover IR versions, numbers, reference paths, and diagnostics | `decl-ir/v1` specifies `ir_version: "1.0"`, tagged `int`/`float` string scalars, canonical `$.` reference paths (§7.2), and §12.2 diagnostics; verified by `fail_closed_ir` and `tests/ir/`. |
| 5. All three implementations pass their suites and parity gate | Sequence lands `decl-ts`, `decl-rs`, and `decl-py` together with `tests/ir/` in `tests/parity/differential.py`, gated by `make lint` and `make verify`. |
