# Stage 3 Design: State Transitions and Temporal Semantics

Status: adopted architecture design — delivered (Stage 3 / Work Packages G–H, 2026-11-15).
Follow-up design for [05. Semantic Core Strategy](05_semantic_core_strategy.md) §7, §10, and §11
(Work Packages G–H), building directly on
[06. Stage 1: Semantic Core Separation](06_stage1_semantic_core.md) and
[07. Stage 2: Schema and Validator Integration](07_stage2_schema_integration.md).

## Framing and authority

The [normative specification](../specification/01_introduction.md) (v0.4.6) and the
[design charter](02_design_decisions.md) remain the single source of truth for Decl semantics. Stage
1 isolated the pure evaluation kernel behind `decl-ir/v1` and `CompiledModel`; Stage 2 added
canonical `Type.*` schema descriptors, parser-free symbolic `Expr` builders, bidirectional
`dependencies()` / `traceDependencies()`, and JSON Schema 2020-12 bridges. Stage 3 extends that
single-snapshot foundation to contracts connecting immutable snapshots across time:

```text
State S_t + Event E_t --[Transition Contract]--> State S_(t+1)
```

Stage 3 enforces four non-negotiable invariants:

1. **No normative language revisions.** Existing `.decl` syntax, `decl-ir/v1` (`ir_version: "1.0"`),
   evaluation order, `$referrers` rounds, numeric safety, and
   [12. Errors and Diagnostic Codes](../specification/12_errors.md) stay untouched. Zero new `.decl`
   keywords or unapproved `.decl` annotations are introduced (note that
   [checker.ts](../../decl-ts/src/checker.ts#L738-L787) and its Rust/Python ports emit `W0001` for
   any annotation outside `@deprecated`, `@doc`, and `@render`). Cross-state validation reuses
   existing error classes (`E4001`–`E4006`, `E5001`–`E5009`, `E6001`–`E6004`, `W6001`, `I6001`) plus
   fail-closed IR framing checks (`E1001`–`E1003` in [ir.ts](../../decl-ts/src/ir.ts#L1064-L1072)).
2. **Zero new mandatory runtime dependencies.** `decl-ts`, `decl-py`, and `decl-rs` add no new
   required dependencies; host adapters for React/Redux/Zustand/XState (TypeScript), reducers/guards
   (Python), and typed/`serde` transitions (Rust) compile cleanly against the core packages alone.
3. **Strict purity and determinism.** Portable transition contracts disallow arbitrary host
   callbacks and retain Stage 1's fail-closed `extensions: []` rule. External wall-clock timestamps,
   UUIDs, random nonces, caller credentials, and network facts enter explicitly as typed fields inside
   the immutable `Event E_t` input; the core itself never performs I/O, timers, or mutation.
4. **Three-language byte-for-byte parity.** Per [AGENTS.md](../../AGENTS.md), transition IR parsing,
   entity identity alignment, identity-aware `ref<T>` comparison, relational/functional transition
   execution, diffs, merge conflict checks, and sorted diagnostics land across `decl-ts`, `decl-rs`,
   and `decl-py` together and are gated by `tests/transition/` in
   [tests/parity/differential.py](../../tests/parity/differential.py) (`make verify`).

Initial explicit non-goals match [05. Semantic Core Strategy](05_semantic_core_strategy.md) §7.2:
network I/O, async scheduling, effect runtimes, React subscription engines, full CRDT merge
algorithms, and unbounded temporal-logic / infinite-trace liveness model checking (`◇`, `□◇`).

---

## 1. Architecture, alternatives, and contract separation (Work Package G)

### 1.1 Architecture alternatives considered

| Option | Description | Evaluation | Decision |
|---|---|---|---|
| **A. Extend `.decl` grammar & `decl-ir/v1` directly** | Add `transition`, `precondition`, `postcondition`, `invariant`, or `$before`/`$after` keywords into `.decl` syntax and `decl-ir/v1`. | Forces an unapproved normative spec revision and deeply complicates single-snapshot `checker`, `infer`, `engine`, and `qengine` with temporal modes. | **Rejected** |
| **B. Host callback transition functions `(before, event, after) => bool`** | Represent transition guards and invariants as native TypeScript/Python/Rust closures. | Non-portable across the three runtimes, unserializable to JSON/MCP tools, opaque to static type checks, and breaks `dependencies()` / parity proofs. | **Rejected** |
| **C. Layered Transition Envelope (`decl-transition/v1`) compiled onto `decl-ir/v1`** | Keep `decl-ir/v1` unchanged; express state schemas, event schemas, preconditions, `compute` expressions, postconditions, and invariants via standard `IrType`, `IrExpr`, and `IrMember` nodes inside a versioned transition envelope compiled into cached `CompiledModel` runs. | Zero normative syntax changes, 100% static checking and expression reuse (`infer`, `subsumes`, `qengine`, `$referrers`), portable JSON interchange, inspectable dependency graphs, and clean three-language parity. | **Selected** |

**Why Option C works best:** Decl's type checker, `qengine` evaluator, and dependency graph already
understand typed records, `in` presence narrowing, `?.`/`??`, `$referrers`, `Assert`, and `When`.
By projecting snapshot views, identity-indexed entity maps (`before_entities` / `after_entities`),
and structural diff views (`DiffView`) as standard `decl-ir/v1` models, every temporal predicate,
derived post-state, and invariant inherits Decl's exact numeric rules, determinism, and diagnostic
semantics for free.

### 1.2 Distinct specification, computation, and validation contracts (§7.1)

Per [05. Semantic Core Strategy](05_semantic_core_strategy.md) §7.1, a transition contract can admit
a *set* of valid next states (`kind: 'relation'`, e.g., an operator or AI planner editing a topology
within invariant bounds), whereas a deterministic transition function (`kind: 'function'`) is the
special case whose `compute` rule yields *one* canonical $S_{t+1}$. Stage 3 keeps the four
operational contracts explicitly separate:

```text
  S_t ──────────────────► validateState(S_t)             single-snapshot + unique IDs
  S_t, S_{t+1} ─────────► diff(S_t, S_{t+1})             entity alignment + identity-aware ref diff
                        └─ checkInvariants(S_t, S_{t+1}) event-free invariant & graph safety
  S_t, E_t, S_{t+1} ────► check(S_t, E_t, S_{t+1})       relational or deterministic validation
  S_t, E_t ─────────────► apply(S_t, E_t)                computes unique S_{t+1} + validates all
```

| Contract | Kind | Inputs | Guarantees and primary use cases |
|---|---|---|---|
| **`validateState(state)`** | Snapshot | `S` | Validates single-snapshot structure, `ref<T>`, derived/$referrers, single-state `assert`s, plus cross-state persistent `IrEntityIdentity` uniqueness (`E6001` on duplicate keys). |
| **`diff(before, after)`** | Diff | `S_t, S_{t+1}` | Aligns entities across $S_t$ and $S_{t+1}$ using persistent domain keys, distinguishes `moved` from `modified`, normalizes `ref<T>` comparison via target identity, and returns semantic `StateDiff`. |
| **`checkInvariants(before, after)`** | Invariant | `S_t, S_{t+1}` | Validates both snapshots and checks `entity_invariants` + `state_invariants` without requiring a named transition or event (ideal for PR config diffs, manual edits, and state migrations). |
| **`check(before, event, after)`** | Relation (`relation` or `function`) | `S_t, E_t, S_{t+1}` | Checks $S_t$, $E_t$, `preconditions`, $S_{t+1}$, `entity_invariants`, `frame` policies, `postconditions`, and `state_invariants`. For `kind: 'function'`, also verifies `after == compute(S_t, E_t)` when `enforceDeterministicMatch` (default `true`) is enabled. |
| **`apply(before, event)`** | Function (`function` only) | `S_t, E_t` | Checks $S_t$, $E_t$, and `preconditions`; evaluates deterministic `compute` to materialize canonical `nextState`; runs Phase 5 snapshot validation and Phase 6 `frame`/invariant/`postcondition` checks. |

### 1.3 Mirrored module layout

Following [AGENTS.md](../../AGENTS.md), Stage 3 introduces one mirrored core module per
implementation with zero dependency on `parse.{ts,rs,py}` or tree-sitter WASM:

| Responsibility | TypeScript (`decl-ts/src/`) | Rust (`decl-rs/src/`) | Python (`decl-py/src/decl/`) | Public re-export surface |
|---|---|---|---|---|
| **Transition IR (`decl-transition/v1`), entity identity alignment, identity-aware `ref<T>` diff, 6-phase engine, bounded trace & 3-way merge check, host adapters** | `transition.ts` | `transition.rs` | `transition.py` | TS: [core.ts](../../decl-ts/src/core.ts) and [index.ts](../../decl-ts/src/index.ts); Rust: `decl_lang::transition` and `decl_lang::core` in [lib.rs](../../decl-rs/src/lib.rs); Python: `decl.transition` and `decl.core` in [core.py](../../decl-py/src/decl/core.py) |

---

## 2. Cross-state entity identity, reference normalization, and change tracking (§7.3 Q1)

### 2.1 Persistent domain IDs vs snapshot-local canonical paths

In [Relationships §7.2](../specification/07_relationships.md#72-canonical-paths) and
[Identity and relationships](../guide/06_identity_and_relationships.md), Decl intentionally defines
identity *within a single evaluation universe* as the canonical tree place (`$.services[0]`,
`graph.routers["r0"].ports["si0"]`). Moving an element in an array changes its snapshot path and
updates serialized reference strings. Therefore, inferring cross-state identity either from array
indices (`[0] -> [0]`) or from raw `ref<T>` path strings causes silent mis-alignment whenever a
collection reorders or shifts.

Stage 3 resolves Design Question #1 in
[05. Semantic Core Strategy](05_semantic_core_strategy.md#73-design-questions) by separating
**two orthogonal identity coordinates** without changing single-snapshot `ref<T>`:

1. **Snapshot-local place (`$.services[0]`)**: Preserved unchanged inside each single snapshot's
   `CompiledModel` (`ref<T>` validation, `$referrers`, `resolveRef`).
2. **Explicit cross-snapshot persistent key (`IrEntityIdentity`)**: Declared explicitly per keyed
   named record type `T` on the transition contract:

```json
{
  "type": "Service",
  "key": ["id"],
  "scope": "universe",
  "separator": "/"
}
```

Rules for `IrEntityIdentity`:

- **Explicit declaration (zero content guessing)**: Only named record types listed in
  `identities` carry cross-state entity identity. Equal field contents never invent identity for
  unkeyed value objects.
- **Eligible key members**: Each field in `key` (`length >= 1`) must resolve on `T` to a
  non-optional (required, defaulted, or deterministic derived) scalar (`string`, `int`, `uint`,
  `bool`) or a `ref<U>` where target `U` itself has an acyclic `IrEntityIdentity` (encoded via `U`'s
  canonical persistent key, not `U`'s snapshot path). Invalid key member specs fail at
  `compileTransition()` time with a compile diagnostic.
- **Canonical key serialization (`entityKey`)**: Always tagged deterministically from `CoreValue` so
  type collisions never occur (`"str:auth"` vs `"int:1"`, composite `["str:prod","str:auth"]`
  joined in canonical JSON tuple order when `key.length > 1`).
- **Two uniqueness scopes**:
  - `scope: "universe"`: Every instance of `T` across the entire snapshot root must yield a distinct
    `entityKey`.
  - `scope: "parent"`: Uniqueness holds within the owning parent entity (or parent collection path if
    the parent is unkeyed). The effective cross-state composite key is
    `<parentCompositeKey>/<localKey>`, e.g., `Router("r0")` owning `ports["si0"]` forms
    `"r0/si0"`, allowing [01_interconnect.decl](../examples/01_interconnect.decl) to move or duplicate
    port names across different routers while keeping cross-snapshot port identity exact.
- **Duplicate key diagnostic (`E6001`)**: If two instances in one snapshot share the same effective
  entity key within `scope`, `validateState` / Phase 1 / Phase 5 emits an `error` diagnostic at the
  second instance's path (`id: "<Model>.<Type>.__unique_identity"`, `code: "E6001"`, citing the
  conflicting earlier `before_path` or canonical path).

### 2.2 Lifecycle alignment and orthogonal `moved` vs `modified` tracking

Given validated snapshots $S_t$ and $S_{t+1}$, entity alignment pairs instances of each keyed type `T`
by effective persistent key:

| Classification | Presence in $S_t$ / $S_{t+1}$ | Orthogonal flags and semantics |
|---|---|---|
| **`added`** | Absent in $S_t$, present in $S_{t+1}$ | Records `after_path`, normalized field snapshot, and canonical key. |
| **`removed`** | Present in $S_t$, absent in $S_{t+1}$ | Records `before_path`, normalized field snapshot, and canonical key. |
| **`matched`** | Present in both $S_t$ and $S_{t+1}$ | `moved: boolean` (`before_path !== after_path`) and `modified: boolean` (`modifiedFields.length > 0`), tracked independently! Reordering `[A, B]` to `[B, A]` marks both `moved: true, modified: false`. |

### 2.3 Identity-aware `ref<T>` comparison across snapshots

Comparing two `matched` entities field by field must not compare raw `"$.services[0]"` path strings
when a field is `ref<T>`, because shifting an array updates canonical reference strings without
changing which domain entity is referenced:

- When field `m` has type `ref<T>` (or nested collection/union containing `ref<T>`) and target `T`
  has an `IrEntityIdentity`:
  - Resolve $r_{\text{before}}$ inside $S_t$ to target entity $e_t$ and extract `refKey_before = entityKey(e_t)`.
  - Resolve $r_{\text{after}}$ inside $S_{t+1}$ to target entity $e_{t+1}$ and extract `refKey_after = entityKey(e_{t+1})`.
  - $r_{\text{before}}$ and $r_{\text{after}}$ represent an **unchanged relationship** iff `refKey_before === refKey_after`.
- When target `T` has no declared `IrEntityIdentity`, comparison falls back explicitly to canonical
  snapshot-relative path equality.

**Proof on the Service Graph (`services[]` reorder / insertion):**

1. *False-diff elimination on reorder:* `Service(id: "svc-gateway")` moves from `$.services[0]` in
   $S_t$ to `$.services[1]` in $S_{t+1}$, and `Link(id: "lnk-1").source` updates cleanly from
   `"$.services[0]"` to `"$.services[1]"`. Because both paths resolve to `Service("svc-gateway")`,
   `Link("lnk-1")` classifies as `moved: false, modified: false` (or `moved: true, modified: false`
   if `links[]` also shifted), rather than falsely triggering `immutable(source)` or dirtying diff
   reports.
2. *Silent-retargeting detection on index collision:* `Service(id: "svc-metrics")` is inserted at
   `$.services[0]` in $S_{t+1}$ while `Link(id: "lnk-1").source` accidentally remains
   `"$.services[0]"`. Both raw paths match syntactically (`"$.services[0]"`), yet identity-aware
   comparison detects `refKey_before = "svc-gateway" != refKey_after = "svc-metrics"` and catches
   `Link("lnk-1")` as `modified: true` (`modifiedFields: ["source"]`), firing any
   `immutable` / relationship invariant on `source`!

---

## 3. Portable Transition IR (`decl-transition/v1`) and 6-phase pipeline

### 3.1 Wire format specification (`decl-transition/v1`)

A transition contract serializes as self-contained canonical UTF-8 JSON alongside its Stage 1 state
model:

```json
{
  "transition_ir_version": "1.0",
  "name": "TopologyTransitions",
  "state_model": { "ir_version": "1.0", "entry": "main", "modules": [], "extensions": [] },
  "state_type": "Topology",
  "identities": [
    { "type": "Service", "key": ["id"], "scope": "universe" },
    { "type": "Link", "key": ["id"], "scope": "universe" }
  ],
  "entity_invariants": [
    { "kind": "immutable", "name": "stable_service_id", "type": "Service", "fields": ["id"] },
    { "kind": "monotonic", "name": "epoch_never_decreases", "type": "Service", "field": "revision", "direction": "non_decreasing" }
  ],
  "state_invariants": [],
  "transitions": [
    {
      "name": "scale_service",
      "kind": "function",
      "tag_field": "type",
      "tag_value": { "k": "string", "v": "scale_service" },
      "event_type": { "k": "named", "name": "ScaleServiceEvent", "args": [] },
      "preconditions": [],
      "compute": { "e": "with", "base": { "e": "name", "name": "before" }, "patch": { "e": "obj", "entries": [] } },
      "frame": { "default": "preserve_unmentioned", "allow_add": ["Service"], "forbid_remove": ["Service"] },
      "postconditions": []
    }
  ],
  "diagnostics": [],
  "extensions": []
}
```

Core envelope schema rules:

- **`transition_ir_version`**: Fixed `"1.0"`. Unknown versions fail closed in `parseTransitionIr` /
  `compileTransition` with `E1001`.
- **`state_model` & `state_type`**: Standard Stage 1 `decl-ir/v1` `IrEnvelope` plus the root
  `IrType` name (or root `output`/`input` type) describing valid single snapshots $S$.
- **`identities`**: List of `IrEntityIdentity` descriptors (`type`, `key`, `scope`, optional
  `separator`). Keyed types referenced by `entity_invariants` or `frame` must appear here.
- **`entity_invariants`**: Declarative and general cross-state rules per keyed entity type `T`:
  - `immutable`: `{ kind: 'immutable', name, type, fields: string[], severity?, tail? }` — for every
    `matched` entity of `type`, each listed field's normalized value (and target `entityKey` for
    `ref<U>`) in `after` must equal `before`.
  - `monotonic`: `{ kind: 'monotonic', name, type, field, direction: 'non_decreasing' | 'strictly_increasing' | 'non_increasing' | 'strictly_decreasing', severity?, tail? }` — total order over `int`, `float`, or same-dimension `quantity<D>` values on `matched` entities.
  - `on_matched`: `{ kind: 'on_matched', name, type, cond: IrExpr, tail?, origin? }` — `cond` checked
    with `before`, `after`, `event?`, `before_entity`, `after_entity`, `entity_key`, and
    `modified_fields`.
  - `on_added` / `on_removed`: `{ kind: 'on_added' | 'on_removed', name, type, cond: IrExpr, tail?, origin? }` — checked for entities present only in `after` (`on_added`) or only in `before` (`on_removed`).
- **`state_invariants`**: Global `IrMember[]` (`assert` / `when` rules) over `(before, after, before_entities, after_entities, diff)` checked whenever state changes.
- **`transitions`**: List of `IrTransitionDef`:
  - **`kind`**: `'relation' | 'function'`. Both support `preconditions`, `frame`, and `postconditions`;
    `'function'` additionally requires deterministic `compute: IrExpr`.
  - **Multi-transition event dispatch**: Each transition may specify optional `tag_field` +
    `tag_value` (`IrScalar`) or distinct `event_type`; `dispatch(event)` uses Decl's hierarchical
    union discrimination rules ([§3.12](../specification/03_types.md#312-unions-and-discrimination))
    to select one transition unambiguously (emitting `E4013` / `E4014` at compile time when union
    event arms overlap).
  - **`frame` (`IrFramePolicy`, optional)**: Declarative frame conditions preventing unintended
    mutations in relational contracts and AI proposals:
    - `default`: `'preserve_unmentioned' | 'allow_all'`
    - `mutable_entities`: `{ type, keys_expr?, fields? }[]`
    - `allow_add` / `forbid_add` / `allow_remove` / `forbid_remove`: `string[]` (entity type names).
    Under `preserve_unmentioned`, any modification, addition, or removal not covered by an explicit
    allow rule emits deterministic `E6001` (`id: "<Model>.<Transition>.__frame"`) naming the exact
    entity key and unpermitted field.
- **`extensions`**: Defaults to `[]`; fail-closed unless an explicit host opt-in flag permits them.

### 3.2 Lowering transition contracts onto `decl-ir/v1` `CompiledModel` instances

Stage 3 reuses Stage 1's static checker, inference engine, and `CompiledModel` caching without
inventing a parallel expression interpreter:

1. **Snapshot evaluation model (`stateModel`)**:
   - Compiled once from `state_model` with single input `input state: StateType`.
   - Runs independently on raw `before` and raw `after` in separate `Engine` runs so snapshot-local
     canonical paths (`$.services[0]`), `$referrers` resolution (`inbound_count`), defaults, and
     derived fields (`endpoint`) stay cleanly isolated per snapshot without cross-universe leakage.
   - Because `hidden` members (`x$ = e`, D34) are excluded from serialized/projected state values
     ([§5.7](../specification/05_declarations.md#57-members)), projected `StateView` exposes only
     observable state fields while snapshot `validateState` still checks single-snapshot rules that
     read hidden members inside each snapshot.

2. **Cross-state view synthesis (`ViewTypes`)**:
   For each keyed type `T` in `state_model`, `compileTransition` derives a pure readonly view record
   `<T>View` where:
   - Every materialized `defaulted` and `derived` member becomes a `required` typed field (matching
     Stage 2's `mode: 'output'` projection in
     [07_stage2_schema_integration.md §4.4](07_stage2_schema_integration.md#44-core-json-schema-draft-2020-12-translation-rules)) and `hidden`
     members and single-snapshot `assert`/`when` rules are stripped so snapshot errors never
     double-fire during Phase 6.
   - Each `ref<U>` member is represented cleanly in two ways:
     - Inside `before` / `after` `StateView`, `ref<U>` remains `ref<UView>` so cross-state rules
       can navigate snapshot structure (`before.services[0].endpoint`, `std.ref.path(...)`).
     - Inside `<T>EntityView` maps (`before_entities.<T>` / `after_entities.<T>`:
       `{ [string]: <T>EntityView }`), every keyed target `ref<U>` field also materializes an
       accompanying canonical `<field>$key: string | null` helper field alongside the entity record,
       letting constraints compare target identities cleanly across moves without brittle path
       parsing.
   - `DiffView` exposes deterministic per-type collections (`diff.<T>.added: string[]`,
     `removed: string[]`, `modified: string[]`, `moved: string[]`, `unchanged: string[]`, each sorted
     canonically) plus aggregate `diff.has_changes: bool`.

3. **Compiled phase models**:
   - `preModel(tr)`: inputs `(before: StateView, before_entities: EntityIndexView, event: EventType)`
     checked via `checkModule` (`infer`, `subsumes`, `E4050` requiring `key in before_entities.<T>`
     before dereferencing!).
   - `computeModel(tr)` (for `kind: 'function'`): evaluates `tr.compute` against `(before,
     before_entities, event)` with all `derived` fields stripped before re-materializing in `after`
     so Decl re-computes `endpoint` and `$referrers` cleanly in Phase 5!
   - `postModel(tr)` and `invariantModel`: bind `(before, after, before_entities, after_entities,
     diff, event?)` and execute all `Assert`/`When` rules deterministically via cached `Programs`.

```text
Phase 1: validate(before) + unique entity keys (before)
   │ [error? ──► HALT, return Phase 1 issues]
   ▼
Phase 2: validate(event) (+ dispatch union arm)
   │ [error? ──► HALT, return Phase 1-2 issues]
   ▼
Phase 3: check preconditions(before, before_entities, event)
   │ [error? ──► HALT, return Phase 1-3 issues]
   ▼
Phase 4: kind == 'function' ? evaluate compute -> candidateAfter : take supplied after
   │ [eval error? ──► HALT, return Phase 1-4 issues]
   ▼
Phase 5: validate(candidateAfter) + unique entity keys (after)
   │ [error? ──► HALT, return Phase 1-5 issues (includes candidateAfter if function)]
   ▼
Phase 6: align entities(before, after) -> DiffView
         check frame policies + entity_invariants + postconditions + state_invariants
         [if function & check() & enforceDeterministicMatch: verify after == apply(before, event)]
```

Short-circuit guarantee: Phase 3 preconditions **never** observe an invalid `before` state or
malformed `event`; Phase 6 cross-state invariants **never** observe duplicate entity IDs or
dangling `ref<T>` pointers in `before` or `after` because Phases 1 and 5 already failed closed on
structural or reference integrity errors. Non-fatal `warn` (`W6001`) and `info` (`I6001`)
diagnostics never halt progression and accumulate across all executed phases.

### 3.3 Dual-path diagnostic contract (`TransitionIssue`)

Every Stage 3 operation returns a structured result with `ok: boolean` (false iff any `'error'` issue
exists), `portable: boolean`, optional `beforeState` / `afterState` / `diff`, `issues: TransitionIssue[]`,
and convenience slices `errors`, `warnings`, `infos`:

```ts
export type TransitionPhase =
  | 'ir'
  | 'compile'
  | 'before_state'
  | 'event'
  | 'precondition'
  | 'compute'
  | 'after_state'
  | 'identity'
  | 'frame'
  | 'entity_invariant'
  | 'postcondition'
  | 'state_invariant';

export type TransitionIssue = {
  phase: TransitionPhase;
  code?: string;
  id?: string;
  rule_id?: string;
  severity: 'error' | 'warn' | 'info';
  message: string;
  path: string;          // canonical stage-scoped path, e.g. "after.services[1]" or "entity.Service[\"auth\"]"
  decl_path: string;     // normalized model-relative path ("$.services[1]" / "$.port")
  before_path?: string;  // canonical path in before snapshot when applicable
  after_path?: string;   // canonical path in after snapshot when applicable
  event_path?: string;   // canonical path in event input when applicable
  entity?: { type: string; key: string };
};
```

Deterministic sorting across TS, Rust, and Python fixes total order on
`(PHASE_ORDER[phase], segmentCompare(path), id ?? '', message)`. Absent optional properties
(`before_path`, `after_path`, `event_path`, `entity`, `code`, `id`) are omitted in serialized JSON so
all three runtimes agree byte-for-byte.

---

## 4. Purity, incremental evaluation, concurrency, and verifiable properties (§7.3 Q2–Q5)

### 4.1 Purity boundary (§7.3 Q2)

- **No ambient clocks, randomness, or side effects**: Pure core transitions take `(before, event)`
  and return `(nextState, diff, issues)` with zero mutation of caller inputs.
- **Explicit effect boundary (Functional Core / Imperative Shell)**: When a host needs outgoing
  commands (emails, webhook emissions, DB writes), it can derive an optional pure `effects` /
  `outbox` member inside `apply` results or wrap `apply` in a host imperative shell that dispatches
  side effects only when `result.ok === true`. Failure/retry loops remain host responsibilities.

### 4.2 Incremental change scope and the Stuttering/Reflexivity Law (§7.3 Q3)

As established by [qengine/DESIGN.md](../../decl-ts/src/qengine/DESIGN.md) and Stage 2's
`CompiledModel` `Programs` caching + `dependencies()` graph, re-evaluating an entire 10,000-entity
state from scratch on every small event wastes work. Stage 3 enables safe incremental evaluation
across $S_t \to S_{t+1}$ using **static dependency & reflexivity analysis**:

1. **Pre-compiled warm `CompiledModel` reuse**: `compileTransition()` constructs and caches
   `stateModel`, `preModel`, `computeModel`, `postModel`, and `invariantModel` once with persistent
   `Programs`, zero recompilation per request.
2. **Stuttering / Reflexivity Law for skipping unchanged entities**:
   Skipping an invariant check on an `unchanged` entity (`modified === false` and not `added`/`removed`)
   is semantically sound **if and only if** that invariant is guaranteed *stutter-invariant*
   (evaluates identically whenever the entity and its read dependencies did not change):
   - **`immutable(fields)`**: Automatically reflexive over unchanged entities (value equality is
     reflexive) iff no listed `ref<U>` field targets an entity whose `entityKey` changed — trivially
     satisfied whenever `entityKey` is stable (`moved` without `modified` skips safely!).
   - **`monotonic` (`non_decreasing` / `non_increasing`)**: Automatically reflexive over unchanged
     entities (since $x \le x$ and $x \ge x$ hold trivially).
   - **`monotonic` (`strictly_increasing` / `strictly_decreasing`)**: **Not reflexive** ($x < x$ is
     `false`!). Must **never** be skipped on matched entities unless explicitly gated by `when modified`.
   - **General `on_matched` / `state_invariant` rules**: Using Stage 2's static
     `dependencies()` analysis, an `on_matched` rule may skip an unchanged entity **only when**:
     (a) it is guarded (`after != before` / `modified_fields.length > 0` / syntactic
     `diff.<T>.modified`), OR its predicate is statically proven reflexive, **and**
     (b) its `dependencies()` transitively touch neither `$referrers(...)` nor `before_entities` /
     `after_entities` lookups into other entity types whose membership changed! Whenever a rule
     reads `$referrers` or cross-entity maps, Stage 3 marks the rule `scope: 'affected_graph'` and
     re-evaluates every entity whose inbound referrers or referenced targets changed.
3. **Byte-identical observational equivalence invariant**: Every `tests/transition/` benchmark or
   test running with `incremental: true` (default) must produce the **exact same `nextState`, `diff`,
   and sorted `TransitionIssue[]`** as `incremental: false` (full brute-force evaluation).

### 4.3 Concurrent changes and semantic merge verification (§7.3 Q4)

A sequence counter (`version` or timestamp `t`) orders serialized transitions; it does **not** supply
CRDT merge properties. Stage 3 makes concurrency policy explicit via `MergePolicy`:

| Policy | Semantics | Verification contract |
|---|---|---|
| **`optimistic_serialize`** | Compare-and-swap sequence/hash precondition (`event.expected_state_hash === stateHash(before)` or monotonic `version`); stale writers fail with `E6001` and rebase in the host. | Enforced cleanly via standard precondition + `stateHash(S)`. |
| **`disjoint_entity_merge`** | Given `base = S_0` and two independent next states `left = S_a`, `right = S_b`, `checkConcurrentMerge(base, left, right, merged?)` aligns entities along both branches against `base`. Disjoint entity edits (and non-overlapping field patches on the same entity) merge deterministically in canonical declaration/key order. **Two conflict classes fail closed (`E6001`)**: (1) **field/lifecycle conflict** — both branches delete, both add differing entities with the same persistent key, or both modify the same field of the same entity; (2) **cross-entity semantic conflict** — e.g., `left` deletes `Service("auth")` while `right` adds `Link("l9")` referencing `Service("auth")`, caught automatically because the merged state must also satisfy full Phase 5 `validateState` (dangling `E6002` + `$referrers` invariants). | Built-in `checkConcurrentMerge` (verify mode + automatic disjoint auto-merge when conflict-free). |
| **`custom_domain_resolver`** | Domain-specific 3-way merge function supplied externally, validated afterward by `checkConcurrentMerge(base, left, right, candidateMerged)` to verify no invariants or semantic constraints were broken. | Verified against full `state_model` + `state_invariants` + `entity_invariants`. |

### 4.4 Verifiable property taxonomy (§7.3 Q5)

Stage 3 cleanly distinguishes three tractable property classes from out-of-scope temporal logic:

1. **Single-snapshot safety** (`validateState(S)`): Structural types, `ref<T>` integrity, `$referrers`
   invariants, unique persistent keys (`□P` at one point).
2. **Single-transition contract safety** (`check(S_t, E_t, S_{t+1})`, `apply(S_t, E_t)`): Guards,
   postconditions, frame preservation, `immutable` / `monotonic` entity rules (`□(P -> ○Q)` over
   one step).
3. **Bounded finite-trace safety** (`checkTrace(initialState, steps[])` / `simulateTrace(initialState, events[])`):
   Executes a concrete finite sequence $S_0 \xrightarrow{E_0} S_1 \xrightarrow{E_1} \dots \xrightarrow{E_{n-1}} S_n$,
   checking single-state + transition safety at every step **plus** cumulative trace monotonicity /
   end-state assertions (zero unbounded search).

Out of scope (explicitly rejected for core complexity control): unbounded symbolic state-space
exploration (CTL/LTL model checking over all reachable states) and infinite-trace eventuality /
liveness proofs (`◇P`, `□◇P` under fairness assumptions).

---

## 5. Host authoring surfaces (`Transition.*`) and ecosystem adapters (§7.4)

### 5.1 Canonical `Transition.*` builder API

Just as Stage 2 avoided parallel Zod/TypeBox grammars in favor of one `Type.*` surface built atop
`decl-ir/v1`, Stage 3 defines one canonical cross-language **`Transition.define(...)`** (TypeScript
/ Python) and **`TransitionBuilder`** (Rust) API accepting Stage 2 `Type.*` schemas directly and
using Stage 2's parser-free symbolic `Expr` / `tpl` / `std` / `Assert` / `When` / `Diagnostic`:

```ts
// TypeScript sketch preserving full Static<typeof State> and Static<typeof Event> inference
const TopoTransition = Transition.define({
  name: 'TopologyTransitions',
  state: Topology,
  identities: {
    Service: Transition.identity({ key: ['id'], scope: 'universe' }),
    Link: Transition.identity({ key: ['id'], scope: 'universe' }),
  },
  entityInvariants: [
    Transition.immutable('Service', ['id']),
    Transition.monotonic('Service', 'port', 'non_decreasing'),
  ],
  transitions: {
    add_service: Transition.fn({
      event: Type.Object({ type: Type.Literal('add_service'), service: Service }),
      precondition: ($) =>
        Expr.not(Expr.in($.event.service.id, $.beforeEntities.Service)),
      compute: ($) =>
        Expr.with($.before, {
          services: $.before.services.concat([$.event.service]),
        }),
      frame: { default: 'preserve_unmentioned', allowAdd: ['Service'] },
    }),
  },
});

const next = TopoTransition.apply(state0, { type: 'add_service', service: authSvc });
```

Python mirrors this directly (`Transition.define(...)`, compatible with both `Type.*` and
`schema_from_type(@dataclass / TypedDict)`), and Rust provides typed `CompiledTransition` methods
(`apply_typed`, `check_typed`, `diff_typed`, `check_trace_typed`, `check_concurrent_merge_typed`)
plus optional `--features serde` entry points (`apply_serde`, `check_serde`, `diff_serde`).

### 5.2 Pure zero-dependency ecosystem adapters (§7.4)

To answer Design §7.4 ("Evaluate integration with schema transformations, effect runtimes,
state-machine tools such as XState, and state stores such as Zustand or Jotai as separate
concerns"), `transition` exposes thin, pure wrapper helpers requiring **zero runtime dependencies**:

- **TypeScript**:
  - `compiled.toReducer()` / `compiled.toSafeReducer()`: Returns `(state: S, event: E) => S`
    (throwing `TransitionError` on invalid transition) or
    `(state: S, event: E) => TransitionApplyResult<S>` for React `useReducer`, Redux, or Zustand
    store actions.
  - `compiled.toGuard(transitionName?)`: Returns `(context: { state: S }, event: E) => boolean`
    matching XState v5 guard signatures while keeping XState's chart scheduling outside Decl Core.
  - `compiled.wrapUpdater(updater)`: Wraps any host state producer (e.g., Immer draft producer,
    Zustand `set(...)`, or an AI agent JSON-Patch proposal) as a Stage 3 **relational gate**
    (`check(before, event, candidateAfter)`) rejecting invariant/frame violations before state commits.
- **Python**:
  - `compiled.to_reducer()`, `compiled.to_guard(transition_name=None)`, and
    `compiled.wrap_updater(fn)` gating pure Python / FastAPI / LangGraph state transitions cleanly.
- **Rust**:
  - Typed (`FromCoreValue` / `IntoCoreValue`) and `#[cfg(feature = "serde")]` state-machine guard
    (`check_guard`) and pure transition step helpers.

Because Decl Core does not implement subscriptions, selectors, schedulers, or DOM bindings, it
acts cleanly as the **authoritative semantic & invariant verifier** beneath existing host state
managers rather than replacing their reactivity engines.

---

## 6. Conformance corpus (`tests/transition/`), gated sequence (Work Package H), and exit criteria

### 6.1 Shared `tests/transition/` parity corpus

Following [tests/README.md](../../tests/README.md), Stage 3 adds a dedicated corpus under
`tests/transition/` (`README.md`, `cases.json`, `expected.json`) wired into `== transition:` in
[tests/parity/differential.py](../../tests/parity/differential.py) across six parity scenarios:

1. **`ir_roundtrip`**: Serializes a `TopologyTransitions` contract to `decl-transition/v1` JSON,
   re-parses via `parseTransitionIr`, asserts normalized IR round-trip idempotence, and verifies
   fail-closed rejection (`E1001`–`E1003`) for unknown `transition_ir_version`, non-empty
   `extensions`, invalid identity key types, and overlapping union dispatch arms.
2. **`entity_identity_and_move`**:
   - Reordering `services` `[gateway, auth] -> [auth, gateway]` with updated `Link.source`
     `$.services[0] -> $.services[1]` reports `moved: true, modified: false` for `Service("gateway")`,
     and `moved: false, modified: false` for `Link("lnk-1")` (false-diff eliminated!).
   - Inserting `metrics` at `$.services[0]` without updating `Link("lnk-1").source` catches silent
     retargeting (`modified: true, modifiedFields: ["source"]`) and triggers `immutable(Link.source)`
     with dual paths (`before_path` + `after_path`).
   - Exercises parent-scoped hierarchical identities (`Router` -> `Port`) and rejects duplicate keys
     with `E6001` (`__unique_identity`).
3. **`precondition_and_deterministic_apply`**:
   - Exercises `apply(S_t, E_t)`: valid scale-up computes canonical next `State`, preserves document
     order / lossless `BigInt` (`9007199254740993`) / floats (`6.0`), and materializes post-state
     derived `endpoint` and `$referrers` `inbound_count`.
   - Precondition failure short-circuits cleanly at `phase: "precondition"` before `compute` or
     Phase 5–6 invariants execute.
   - Non-fatal `W6001` warnings propagate alongside `ok: true` unless promoted.
4. **`relational_contract_and_frame`**:
   - Candidate next states validated via `check(S_t, E_t, S_{t+1})`: valid multi-choice candidate
     passes `kind: 'relation'`, unpermitted cross-entity edits fail `phase: "frame"`, `kind: 'function'`
     divergence from deterministic `compute` is flagged cleanly.
5. **`relationship_invariant_across_states`**:
   - Checks `monotonic`, `on_matched`, `on_added`, `on_removed`, and cross-snapshot `state_invariants`
     (including Stuttering Law verification: `strictly_increasing` fails on unchanged entities while
     `non_decreasing` / `immutable` skips safely; `$referrers`-dependent `state_invariant` detects
     external edge changes; `incremental: true` === `incremental: false` byte-for-byte).
6. **`bounded_trace_and_concurrent_merge`**:
   - Runs a 3-step `checkTrace` / `simulateTrace` sequence (`add_service -> add_link -> scale_service`)
     checking step-by-step diagnostics and end-state invariants.
   - Verifies `checkConcurrentMerge(base, left, right)`: disjoint service edits auto-merge cleanly;
     same-field write-write conflicts and cross-entity dangling-ref conflicts (`left` removes `auth`,
     `right` adds `Link -> auth`) both fail deterministically with sorted dual-branch diagnostics.

### 6.2 Implementation sequence (Work Package H)

Executed in three gated steps matching Stages 1 and 2:

1. **Step 3A — Transition IR, engine, and host adapters in TypeScript (`decl-ts`) + `tests/transition/` corpus** *(Completed)*
   - Implemented `decl-ts/src/transition.ts` (`decl-transition/v1`, `Transition`, `CompiledTransition`,
     `validateState`, `diff`, `checkInvariants`, `check`, `apply`, `checkTrace`, `simulateTrace`,
     `checkConcurrentMerge`, `toReducer`, `toSafeReducer`, `toGuard`, `wrapUpdater`), re-exported from
     [core.ts](../../decl-ts/src/core.ts) and [index.ts](../../decl-ts/src/index.ts).
   - Authored `tests/transition/` corpus + `decl-ts/tests/transition_test.ts` (including incremental vs
     full differential equivalence and TypeScript `Static` inference tests).
   - Verified: `make format && make lint && npm test`.
2. **Step 3B — Faithful Rust (`decl-rs`) & Python (`decl-py`) ports + `differential.py` parity gate** *(Completed — commit `59e3956`)*
   - Implemented `decl-rs/src/transition.rs` + `decl-rs/tests/transition_test.rs` +
     `decl-rs/examples/transition_corpus.rs` (including optional `--features serde` typed adapters).
   - Implemented `decl-py/src/decl/transition.py` + `decl-py/tests/transition_test.py` +
     `decl-py/scripts/transition_corpus.py` (including `@dataclass` / `TypedDict` state & event
     integration via `schema_from_type`).
   - Added `== transition:` to [tests/parity/differential.py](../../tests/parity/differential.py) and
     verified `make format && make lint && make site && make verify` with 0 differences across all
     three implementations.
3. **Step 3C — Workflow integration examples, transition incremental benchmark, & Stage 3 readiness check** *(Completed)*
   - Added synthetic transition & incremental stuttering-skip workload (`tests/benchmarks/transition.json`)
     and cross-language drivers (`transition-bench.ts`, `tbench.rs`, `transition_bench.py`), eliminated
     quadratic cycle-collection / projection overhead in `decl-rs`, extended packaging smoke tests
     (`smoke-dist.mjs`, `smoke.py`), and recorded domain-neutral evidence in
     [PERFORMANCE.md](../PERFORMANCE.md#51-stage-3-state-transitions-and-incremental-stuttering-skip-benchmarks-2026-11-15).
   - Verified exit criteria below and established the Stage 3 baseline for Work Package I (AI/MCP
     `transition.check` & `model.impact` tool contracts).

### 6.3 Stage 3 exit criteria verification matrix

| [Strategy §7.5](05_semantic_core_strategy.md#75-exit-criteria) criterion | Satisfied by this design |
|---|---|
| 1. Transition contracts have a language-neutral IR and equivalent validation in all three implementations | `decl-transition/v1` envelope (`transition_ir_version: "1.0"`) layered cleanly over `decl-ir/v1` `CompiledModel`, compiled and validated identically by `transition.{ts,rs,py}` and gated by `tests/transition/` in `differential.py`. |
| 2. Allowed and forbidden transitions, pre/postconditions, and relationship invariants produce expected results and diagnostics | Explicit `relation` vs `function` separation, 6-phase pipeline with fail-closed Phase 1/2/3/5 short-circuiting, declarative `frame` policies, `$referrers`-aware cross-state invariants, and canonical `TransitionIssue` diagnostics carrying dual (`before_path`, `after_path`, `event_path`) coordinates. |
| 3. Cross-state entity identity and change-tracking rules are documented and tested | §2 defines universe- and parent-scoped `IrEntityIdentity` keys, `E6001` duplicate-key diagnostics, orthogonal `moved` vs `modified` alignment, and identity-aware `ref<T>` comparison verified by `entity_identity_and_move`. |
| 4. Pure transition core runs without external effects, with working examples of host-library adapters | Zero new dependencies, explicit `Event`-carried external context, and working `toReducer` / `toSafeReducer` / `toGuard` / `wrapUpdater` (TS), `to_reducer` / `to_safe_reducer` / `to_guard` / `wrap_updater` (Python), and typed/`serde` (Rust) adapters covered in Step 3A–3C. |

### 6.4 Stage 3 readiness baseline for Work Package I (AI/MCP tool contracts)

Stage 3 closes Work Package H with all semantic and operational prerequisites in place for Work Package I:

- **Parser-free transition contract validation**: `compileTransition` / `compile_transition` runs in pure data runtimes (`decl-lang/core`, `decl.transition`, `decl_lang::transition`) without tree-sitter or external dependencies, validated by packaging smoke checks (`smoke-dist.mjs`, `smoke.py`) and zero-parser isolation tests.
- **Pre/post tool-execution gating**: Host adapters (`toGuard` / `to_guard`, `wrapUpdater` / `wrap_updater`, `toReducer` / `to_reducer`, `toSafeReducer` / `to_safe_reducer`) enforce preconditions before dispatch and verify frame policies, invariants, and postconditions against canonical before/after snapshots.
- **Deterministic state identity and structural diffing**: Canonical SHA-256 `beforeHash`/`afterHash` digests, stuttering detection, identity-tracked `StateDiff` records, and 3-way `checkConcurrentMerge` (`disjoint_entity_merge`) provide structured machine-readable evidence for `transition.check` and impact-analysis contracts.
- **3-language byte-identical parity**: `tests/transition/` and `tests/parity/differential.py` verify identical pass/fail verdicts, canonical hashes, diffs, and sorted `TransitionIssue` diagnostics across TypeScript, Rust, and Python (`N = 50–200` stuttering skip up to `3.38x` in Rust, `7.07x` in TypeScript, `4.66x` in Python; `make verify` with `0 different`).
