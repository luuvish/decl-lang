# Stage 4 Design: AI Agents and MCP Integration

Status: adopted architecture design — delivered (Stage 4 / Work Package I, 2026-11-16).
Follow-up design for [05. Semantic Core Strategy](05_semantic_core_strategy.md) §8, §10, and §11
(Work Package I), building directly on
[06. Stage 1: Semantic Core Separation](06_stage1_semantic_core.md),
[07. Stage 2: Schema and Validator Integration](07_stage2_schema_integration.md), and
[08. Stage 3: State Transitions and Temporal Semantics](08_stage3_state_transitions.md).

## Framing and authority

The [normative specification](../specification/01_introduction.md) (v0.4.6) and the
[design charter](02_design_decisions.md) remain the single source of truth for Decl semantics. As
established in [05. Semantic Core Strategy](05_semantic_core_strategy.md) §8 and
[Using the semantic model](../guide/07_using_the_model.md), MCP (Model Context Protocol) and host
LLM tool schemas are **interfaces for structured tool access, not the location of Decl's
semantics**. Stages 1–3 already supply:

- Portable single-snapshot contracts (`decl-ir/v1`, `CompiledModel`, canonical SHA-256 digests, and
  lossless `CoreValue` / JSON representations),
- Data-first schema validation, bidirectional static and runtime dependency inspection
  (`dependencies()`, `depsOf()`, `dependentsOf()`, `traceDependencies()`), and loss-reported Draft
  2020-12 JSON Schema bridges (`CompiledSchema`, `toJsonSchema()`), and
- Multi-state transition contracts (`decl-transition/v1`, `CompiledTransition`, persistent entity
  identity alignment, identity-aware `StateDiff` with stuttering detection, 3-way semantic conflict
  checking, and pure host adapters).

Stage 4 exposes those verified capabilities through one deterministic, permission-gated
**`AgentWorkspace`** and **MCP / tool-calling layer** across TypeScript, Rust, and Python while
enforcing four non-negotiable invariants:

1. **No normative language or IR revisions.** Existing `.decl` syntax, `decl-ir/v1`
   (`ir_version: "1.0"`), `decl-transition/v1` (`transition_ir_version: "1.0"`), evaluation
   semantics, diagnostic ordering, and [12. Errors and Diagnostic Codes](../specification/12_errors.md)
   stay untouched. Tool invocations reuse existing diagnostic codes (`E1001`–`E7004`, `W0001`,
   `W0002`, `W6001`, `I6001`) paired with deterministic authority/protocol error codes (`AUTH_*`,
   standard JSON-RPC 2.0 codes).
2. **Zero new mandatory runtime dependencies.** `decl-ts` keeps `"dependencies": {}`
   ([decl-ts/package.json](../../decl-ts/package.json)); `decl-py` keeps
   `dependencies = ["tree-sitter>=0.25"]` ([decl-py/pyproject.toml](../../decl-py/pyproject.toml));
   `decl-rs` keeps `Cargo.lock` unchanged with no new crates in
   [decl-rs/Cargo.toml](../../decl-rs/Cargo.toml). The JSON-RPC 2.0 dispatcher and stdio framing run
   with pure standard library code, keeping `decl-lang/core` runnable in browsers and edge workers.
3. **Strict authority separation and deterministic reproducibility.** Data-validation and read
   permissions are strictly separated from rule-registration/mutation permissions, non-portable
   extensions, and host filesystem/secret access. Core workspaces pin contract SHA-256 digests,
   reject rule-weakening mutations by default, record a tamper-evident hash-chained audit trail,
   and perform zero ambient I/O or wall-clock reads inside core dispatch.
4. **Three-language byte-for-byte parity.** Per [AGENTS.md](../../AGENTS.md), tool schemas,
   authority checks, explain/impact reports, rule-delta analyses, audit chains, JSON-RPC messages,
   and canonical stdio framing land across `decl-ts`, `decl-rs`, and `decl-py` together and are
   gated by `tests/mcp/` and scripted `decl mcp` stdio sessions inside
   [tests/parity/differential.py](../../tests/parity/differential.py) (`make verify`).

Explicit non-goals for Stage 4 match [05. Semantic Core Strategy](05_semantic_core_strategy.md) §8.2
and [Using the semantic model](../guide/07_using_the_model.md): bundling vendor LLM HTTP clients or
API keys, heuristic/probabilistic auto-repair inside Core, implicit host filesystem/database/network
mutation during `validate`/`check` calls, or duplicating editor IDE features already served by
[03. Language server](../tooling/03_lsp.md) (`decl-lsp`).

---

## 1. Architecture, alternatives, and module layout

### 1.1 Architecture alternatives considered

| Option | Description | Evaluation | Decision |
|---|---|---|---|
| **A. Depend on external MCP SDK packages per language** | Pull `@modelcontextprotocol/sdk` (npm), `rmcp` (crates.io), and `mcp` (PyPI). | Violates Invariant #2 (zero new dependencies), breaks `decl-lang/core` browser portability, drags async/HTTP framework assumptions into synchronous engines, and risks subtle JSON serialization divergence across languages. | **Rejected** |
| **B. Add a separate `decl-mcp` binary without an in-process workspace API** | Ship only a standalone CLI server binary alongside `decl` and `decl-lsp`. | Requires packaging/installer changes across npm `bin`, Cargo `[[bin]]`, PyPI scripts, and Homebrew; furthermore, many AI agents run **in-process** via OpenAI/Anthropic function-calling tool definitions rather than spawning a subprocess over stdio. | **Rejected** |
| **C. Transport-neutral `AgentWorkspace` + `McpServerCore` in `mcp.{ts,rs,py}` + `decl mcp` CLI subcommand** | Provide one parser-free `AgentWorkspace` + `McpServerCore` library core across TypeScript, Rust, and Python with native tool projections (`mcp`, `openai`, `anthropic`), wired to newline-delimited JSON-RPC 2.0 stdio under `decl mcp`. | Zero new dependencies, zero packaging churn, works identically in-process and over MCP stdio, keeps `decl-lang/core` free of `parse`/wasm/fs, and mirrors `lsp-core` + `lsp` architecture cleanly. | **Selected** |

### 1.2 Layered architecture

```text
  In-Process Agent Runtimes                External MCP Clients (Claude / Cursor / CLI Hosts)
  (OpenAI / Anthropic / LangGraph / Vercel)                |
                  |                        Newline-delimited JSON-RPC 2.0 stdio (`decl mcp`)
                  |                                        v
                  +----------------------->   McpServerCore (mcp.{ts,rs,py})
                                                initialize, tools/*, resources/*, ping
                                                           |
                                                           v
                                            AuthorityPolicy + AuditChain Gate
                                              rule_policy / data_policy /
                                              extension_policy / secret_policy
                                                           |
                                                           v
                                            AgentWorkspace Registry (pinned SHA-256)
                                            ├─ Models      (CompiledModel / IrEnvelope)
                                            ├─ Schemas     (CompiledSchema + JSON Schema)
                                            └─ Transitions (CompiledTransition / IR v1)
                                                           |
                                                           v
                                         Parser-free Semantic Core (Stages 1–3)
                                      core-model + schema + json-schema + transition
```

### 1.3 Provider-safe tool naming and Strategy §8.1 aliases

[05. Semantic Core Strategy](05_semantic_core_strategy.md) §8.1 introduces conceptual dotted tool
names (`model.describe`, `model.validate`, `model.evaluate`, `model.explain`, `model.impact`,
`transition.check`). However, major LLM function-calling APIs (OpenAI tool definitions and
Anthropic tool schemas) restrict tool names to **`^[a-zA-Z0-9_-]{1,64}$`** and reject dots (`.`),
while MCP hosts pass tool names directly to model providers.

To serve both MCP hosts and direct LLM tool adapters cleanly without translation bugs:

- **Canonical advertised names** use underscores and match `^[a-zA-Z0-9_-]{1,64}$`:
  - Read / Explain / Impact: `registry_list`, `model_describe`, `model_explain`, `model_impact`,
    `transition_describe`, `audit_log`
  - Validate / Evaluate / Transition check & compute: `model_validate`, `model_evaluate`,
    `transition_check`, `transition_apply`
  - Governed rule registration (hidden when `rule_policy == 'locked'` unless requested):
    `policy_register_model`, `policy_register_transition`
- **Conceptual dotted aliases accepted on dispatch**: Every `callTool` / `tools/call` entrypoint
  transparently accepts the Strategy §8.1 dotted equivalents (`model.describe` → `model_describe`,
  `model.validate` → `model_validate`, `model.evaluate` → `model_evaluate`, `model.explain` →
  `model_explain`, `model.impact` → `model_impact`, `transition.check` → `transition_check`, and
  analogous dotted aliases `registry.list`, `transition.describe`, `transition.apply`,
  `policy.register_model`, `policy.register_transition`, `audit.log`), normalizing the recorded
  canonical name in responses and `AuditRecord.tool`.

### 1.4 Mirrored module layout

Following [AGENTS.md](../../AGENTS.md), Stage 4 introduces one mirrored core module per implementation
while extending existing CLI entrypoints with `decl mcp`:

| Responsibility | TypeScript (`decl-ts/src/`) | Rust (`decl-rs/src/`) | Python (`decl-py/src/decl/`) | Public re-export & parser isolation |
|---|---|---|---|---|
| **Workspace registry, authority gate, hash-chained audit trail, tool dispatcher (`AgentWorkspace`), LLM tool projections, and transport-neutral JSON-RPC 2.0 `McpServerCore`** | `mcp.ts` | `mcp.rs` | `mcp.py` | TS: re-exported from [core.ts](../../decl-ts/src/core.ts) & [index.ts](../../decl-ts/src/index.ts); Rust: `decl_lang::mcp` & `decl_lang::core` in [lib.rs](../../decl-rs/src/lib.rs); Python: `decl.mcp` & `decl.core` in `core.py` & `__init__.py` — **zero dependency on `parse.{ts,rs,py}` or `tree-sitter`**. |
| **CLI `decl mcp` stdio host (`initialize` / `tools/*` / `resources/*`)** | [cli.ts](../../decl-ts/src/cli.ts) | `cli.rs` | `cli.py` | Parses `--model`, `--transition`, `--pin`, `--rule-policy`, `--inspect-only`, `--allow-rule-weakening`, `--allow-extension`; pre-compiles `.decl` / `.ir.json` / `.transition.json` before locking `AuthorityPolicy`. |

> **Design constraint on CLI vs Core**: `decl-ts/src/mcp.ts` (and `decl-rs/src/mcp.rs` /
> `decl-py/src/decl/mcp.py`) accepts pre-parsed `IrEnvelope`, `CompiledModel`, `CompiledSchema`,
> `TransitionIrEnvelope`, or `CompiledTransition` contracts directly so that pure agent runtimes and
> browser workers never pull in `tree-sitter`. Parsing `.decl` source files passed via CLI flags
> (`decl mcp --model topology.decl`) stays cleanly inside `cli.{ts,rs,py}` *before* handing the
> resulting `IrEnvelope` + source provenance into `AgentWorkspace` and sealing `AuthorityPolicy`.

---

## 2. Authority model, permissions, and tamper-evident audit trail (§8.2 & §10)

### 2.1 Four orthogonal permission axes (`AuthorityPolicy`)

Per [05. Semantic Core Strategy](05_semantic_core_strategy.md) §8.2 and §10, Stage 4 separates four
independent authority axes inside one immutable `AuthorityPolicy` configuration:

```text
AuthorityPolicy
  ├─ rule_policy          : 'locked' (default) | 'append_only' | 'mutable'
  │    forbid_rule_weakening : boolean (default true)
  ├─ data_policy          : 'validate_and_evaluate' (default) | 'inspect_only'
  ├─ extension_policy     : { allow_non_portable: false, allowed_extensions: [] }
  └─ secret_policy        : { allow_dynamic_files: false, allowed_roots: [], redact_paths: [] }
```

| Axis | Allowed values | Default | Enforcement behavior and deterministic denial code |
|---|---|---|---|
| **Rule authority** (`rule_policy`, `forbid_rule_weakening`, per-entry `pinned`, `expected_sha256`) | `'locked'` \| `'append_only'` \| `'mutable'` | `'locked'`, `forbid_rule_weakening: true` | `'locked'` refuses all `policy_register_*` mutations with `AUTH_RULE_LOCKED`. `'append_only'` permits new IDs (`policy_register_*`) but refuses overwriting existing IDs with `AUTH_RULE_PINNED`. If a caller supplies `expected_sha256` on an entry and the canonical IR SHA-256 differs, compilation/registration fails closed with `AUTH_HASH_MISMATCH`. Even under `'mutable'`, if `forbid_rule_weakening: true` and `computeRuleDelta` detects a weakened invariant/constraint/frame (`§2.2`), registration is denied with `AUTH_RULE_WEAKENED`. |
| **Data & transition execution authority** (`data_policy`) | `'validate_and_evaluate'` \| `'inspect_only'` | `'validate_and_evaluate'` | `'inspect_only'` allows read-only schema/contract inspection (`registry_list`, `model_describe`, `transition_describe`, static `model_impact`, `audit_log`) while refusing data evaluation, validation, and transition execution (`model_validate`, `model_evaluate`, `model_explain`, runtime `model_impact`, `transition_check`, `transition_apply`) with `AUTH_DATA_DENIED`. |
| **Non-portable extension authority** (`extension_policy`) | `{ allow_non_portable: boolean, allowed_extensions: string[] }` | `false`, `[]` | By default (`allow_non_portable: false`), any IR envelope naming `extensions` or attempting registration with extensions outside `allowed_extensions` fails with `AUTH_EXTENSION_DENIED`. When permitted, every tool result continues to surface `portable: false` explicitly per Strategy §5.3 #3. |
| **Host filesystem & secret isolation** (`secret_policy`) | `{ allow_dynamic_files: boolean, allowed_roots: string[], redact_paths: string[] }` | `false`, `[]`, `[]` | Tool calls inside `AgentWorkspace` never accept arbitrary filesystem paths unless the CLI/host pre-loaded them into the workspace registry; any dynamic file-path parameter (`file`, `path`, `source_path`) or sensitive URI outside `allowed_roots` / inside `redact_paths` is rejected fail-closed with `AUTH_SECRET_PATH_DENIED`. Tool arguments containing `$env` or host secret directives never read environment variables. |

Every workspace also supports explicit **read-only secret path redaction** (`secret_policy.redact_paths`): matching paths inside echoed `value`/`outputs`/`after_state` previews in `AuditRecord` or diagnostics are scrubbed before emission if configured by the host.

### 2.2 Structural rule-weakening analyzer (`computeRuleDelta`)

To prevent an agent from silently weakening validation rules to make generated data pass
([05. Semantic Core Strategy](05_semantic_core_strategy.md) §8.2), any attempt to replace an
existing model or transition contract under `rule_policy: 'mutable'` computes a deterministic
`RuleDelta` comparing the previous contract (`prev`) against the candidate contract (`next`):

```text
RuleDelta {
  rule_weakened: boolean
  reasons: string[]
  added_constraints: string[]
  removed_constraints: string[]
  downgraded_severities: { id: string, from: 'error' | 'warn' | 'info', to: 'error' | 'warn' | 'info' }[]
  loosened_frames: string[]
  removed_identities: string[]
  added_extensions: string[]
}
```

A transition or model update is classified as **`rule_weakened: true`** whenever **any** of the
following structural conditions holds:

1. **Constraint removal or guard omission**: A named or anonymous `assert` rule ID/body,
   `when` guard block, range/pattern/length refinement, or `entity_invariants` /
   `state_invariants` / `preconditions` / `postconditions` assertion present in `prev` is absent in
   `next`.
2. **Severity downgrade**: Any constraint, `diagnostic`, or type predicate severity weakens in order
   `error` → `warn` → `info`.
3. **Member / transition type widening**: Under Decl's existing subsumption judgment `⊑`
   (`subsumes(prevRoot, nextRoot)`), `next` strictly admits values that `prev` rejected without an
   offsetting stronger constraint (for instance dropping a `required` member, converting `required`
   to `optional`, widening numeric bounds, or removing a `forbid_insert`/`forbid_delete` frame
   clause).
4. **Entity identity removal or frame loosening**: Removing an `IrEntityIdentity` key (which would
   hide entity moves/merges), adding new types into a `frame` allowlist (`entities` / `fields`),
   or switching `enforce_deterministic_match` off.
5. **Lowering portability**: Adding entries into `extensions` when `prev` had fewer extensions.

When `forbid_rule_weakening` is `true` (default), `RuleDelta.rule_weakened === true` rejects the
update **before mutating the registry**, records a `'denied'` entry (`auth_code: 'AUTH_RULE_WEAKENED'`)
in the audit chain, and returns structured `RuleDelta` details to the caller.

### 2.3 Deterministic hash-chained `AuditRecord` & `verifyAuditChain()`

Every tool call (permitted or denied) and every initial CLI/host registration appends an immutable
`AuditRecord` to the workspace's audit log. To guarantee three-language byte-identical parity and
deterministic testability, core `AuditRecord` entries contain **no wall-clock timestamps** or random
UUIDs:

1. Exact field set and canonical JSON hashing order for `AuditRecord`:
   - `seq`: non-negative integer (`0, 1, 2, ...`)
   - `action`: `'init_register' | 'tool_call'`
   - `tool`: canonical normalized tool name (e.g., `'model_validate'`, `'policy_register_model'`)
   - `target_id`: optional registered model or transition ID
   - `status`: `'allowed' | 'denied' | 'error'`
   - `auth_code`: optional denial code (`'AUTH_RULE_LOCKED'`, `'AUTH_RULE_PINNED'`,
     `'AUTH_RULE_WEAKENED'`, `'AUTH_HASH_MISMATCH'`, `'AUTH_DATA_DENIED'`,
     `'AUTH_EXTENSION_DENIED'`, `'AUTH_SECRET_PATH_DENIED'`)
   - `prev_artifact_sha256`: optional SHA-256 of prior contract before mutation
   - `artifact_sha256`: optional SHA-256 of active contract
   - `args_sha256`: lowercase hex SHA-256 of canonical single-line JSON of normalized tool arguments
   - `result_ok`: boolean
   - `rule_delta`: optional `RuleDelta` object (present on `policy_register_*`)
   - `prev_entry_hash`: previous entry's `entry_hash` (`64` `'0'` chars for `seq === 0`)
   - `entry_hash`: lowercase hex SHA-256 over the canonical single-line JSON object containing every
     field above in fixed order (excluding `entry_hash` itself)
2. Hosts that run external long-lived servers may attach wall-clock telemetry *outside* Core in their
   transport logger without altering `AuditRecord.entry_hash`.
3. `workspace.verifyAuditChain()` (also returned as `chain_valid: boolean` by `audit_log`) recomputes
   every `prev_entry_hash` link and SHA-256 digest from `seq = 0`, detecting any truncation or
   tampering.

---

## 3. Structured tool contracts and the generate–validate–repair loop (§8.1)

Every registered artifact carries an immutable `contract_sha256` (lowercase hex SHA-256 of canonical
`serializeIr(envelope)` or `serializeTransitionIr(envelope)`), `kind: 'model' | 'schema' | 'transition'`,
`portable: boolean`, and optional source provenance.

### 3.1 Tool catalog

| Canonical name (`tools/list`) | Dotted alias (§8.1) | Policy class | MCP annotations (`readOnly`, `destructive`, `idempotent`) | Primary purpose |
|---|---|---|---|---|
| `registry_list` | `registry.list` | inspect | `true`, `false`, `true` | List registered models, schemas, and transitions with IDs, versions, `contract_sha256`, `pinned`, and `portable`. |
| `model_describe` | `model.describe` | inspect | `true`, `false`, `true` | Inspect structural summary (`ModelSummary`), inputs/outputs, type relationships, constraints, dependency counts, and optional Draft 2020-12 JSON Schema + loss report. |
| `model_validate` | `model.validate` | data | `true`, `false`, `true` | Validate inputs (on a `CompiledModel`) or value payload (on a `CompiledSchema`), returning `ok`, `portable`, `contract_sha256`, `fail_on_warn`-aware error gating, and sorted `AgentDiagnostic`s. |
| `model_evaluate` | `model.evaluate` | data | `true`, `false`, `true` | Evaluate inputs/fallbacks to compute defaults and derived members, returning canonical `outputs_json`, decoded `outputs`, `int_precision_loss` flags (when JS IEEE-754 cannot preserve `> 2^53 - 1` integers, returning exact `CoreValue` / JSON text), and sorted diagnostics. |
| `model_explain` | `model.explain` | data | `true`, `false`, `true` | Explain validation failures by fusing `CompiledModel.dependencies()` + `traceDependencies()` to list violated constraints, reads, inbound/outbound `ref<T>`/`$referrers` context, and **`editable_inputs`** (excluding `derived` and `hidden` fields). |
| `model_impact` | `model.impact` | inspect (static) / data (with `inputs`) | `true`, `false`, `true` | Given symbol IDs (`"type:Port.speed"`, `"const:MAX"`) or runtime JSON paths (`"$.switches[0].ports[1]"`), compute affected derived members, affected constraints, inbound referrers, and required re-validation checks. |
| `transition_describe` | `transition.describe` | inspect | `true`, `false`, `true` | Summarize a `CompiledTransition` contract (`state_type`, `identities`, transitions + `kind` + `frame` policies, `entity_invariants`, `state_invariants`). |
| `transition_check` | `transition.check` | data | `true`, `false`, `true` | Execute read-only transition verification across four explicit modes: single-step `'check'`, event-free `'invariants'`, multi-step `'trace'`, or 3-way `'merge'`, returning canonical `before_hash`/`after_hash`, `stuttering`, `StateDiff`, conflicts, and dual-path `TransitionIssue`s. |
| `transition_apply` | `transition.apply` | data | `true`, `false`, `true` | Purely compute canonical `after_state` + `after_state_json` for `kind: 'function'` transitions (`operation: 'apply' | 'simulate_trace'`), returning hashes, `StateDiff`, and all 6-phase diagnostics without mutating workspace state. |
| `policy_register_model` | `policy.register_model` | rule | `false`, `true` (if replacing), `false` | Validate and register or update a `decl-ir/v1` envelope (`model_ir_json`) subject to `rule_policy`, `expected_sha256`, `extension_policy`, and `computeRuleDelta`. |
| `policy_register_transition` | `policy.register_transition` | rule | `false`, `true` (if replacing), `false` | Validate and register or update a `decl-transition/v1` envelope (`transition_ir_json`) subject to `rule_policy`, `expected_sha256`, `extension_policy`, and `computeRuleDelta`. |
| `audit_log` | `audit.log` | inspect | `true`, `false`, `true` | Return ordered `AuditRecord` entries, `chain_valid` boolean, and allowed/denied/error counters. |

> **Lossless JSON transport rule (`*_json` vs decoded JSON values):** Whenever an AI tool passes or
> receives integers outside JS `±(2^53 - 1)` or distinguishes canonical float `6.0` vs integer `6`
> ([§10.2](../specification/10_interchange.md#102-input-binding)), callers may pass raw lossless JSON
> strings via `input_json` / `value_json` / `before_json` / `event_json` / `after_json` (which bind
> through `CoreInput { kind: 'json', text }`), and outputs always expose canonical `outputs_json` /
> `after_state_json` alongside standard parsed JSON values so 100% numeric precision is preserved
> even over Node/JSON-RPC MCP transports.

### 3.2 Contract details for key tools

#### `model_describe`

- **Parameters**:
  `{ model_id: string, include_json_schema?: boolean, include_dependencies?: boolean, loss_policy?: 'annotate' | 'reject' | 'strip' }`
- **Response**:
  ```json
  {
    "model_id": "service_graph",
    "kind": "model",
    "contract_sha256": "<64-hex>",
    "pinned": true,
    "portable": true,
    "summary": { "ir_version": "1.0", "entry": "...", "modules": [ ... ] },
    "dependency_overview": {
      "node_count": 42,
      "edge_count": 68,
      "inputs": ["input:deployed"],
      "outputs": ["output:deployed"],
      "constraints": ["assert:Service.nonempty_endpoints"]
    },
    "json_schema": { "$schema": "https://json-schema.org/draft/2020-12/schema", ... },
    "loss_report": { "losses": [] }
  }
  ```

#### `model_validate` and `model_evaluate`

- **Parameters (`model_validate`)**:
  `{ model_id: string, inputs?: Record<string, unknown>, input_json?: Record<string, string>, value?: unknown, value_json?: string, fail_on_warn?: boolean }`
- **Parameters (`model_evaluate`)**:
  `{ model_id: string, inputs?: Record<string, unknown>, input_json?: Record<string, string>, outputs?: string[] }`
- **Diagnostics**: Sorted identically to [§12.2](../specification/12_errors.md#122-machine-readable-report)
  (`{ file, code, id, severity, message, path, location }`) enriched optionally with `rule_node_id`
  matching `RuntimeConstraintStatus.id` (`assert:...`). When `fail_on_warn` is `true`, any `'warn'`
  diagnostic flips `ok` to `false` without altering `severity`.

#### `model_explain`

Designed specifically for the **Validate → Explain → Repair** loop: when an evaluation or validation
fails (for example, a constraint or dangling `ref<T>` or `$referrers` invariant fails), `model_explain`
calls `traceDependencies()` and joins static constraint graphs with runtime instances:

- **Parameters**:
  `{ model_id: string, inputs?: Record<string, unknown>, input_json?: Record<string, string>, value?: unknown, value_json?: string, target_path?: string, diagnostic_id?: string, max_depth?: number }`
- **Response**:
  - `ok`: boolean, `contract_sha256`: string, `diagnostics`: `AgentDiagnostic[]`
  - `violations`: array of `{ diagnostic, rule_node_id, instance_path, constraint_name, severity, reads: string[], ref_edges: RuntimeRefEdge[], upstream_deps: string[], downstream_dependents: string[] }` (filtered by `target_path` / `diagnostic_id` if provided)
  - **`editable_inputs`**: array of `{ path, type_name, member, member_kind: 'required' | 'optional' | 'defaulted', reason }` identifying the concrete supplied input slots along the failing dependency slice, explicitly excluding `derived` and `hidden` fields so an LLM does not trigger `E4005` ("supplied value disagrees with derived value") or `E4006` ("cannot supply hidden member").

#### `model_impact`

Computes blast radius **either statically** from schema/symbol IDs or **with runtime precision** when
`inputs` / `input_json` are also supplied:

- **Parameters**:
  `{ model_id: string, changed_paths?: string[], symbol_ids?: string[], inputs?: Record<string, unknown>, input_json?: Record<string, string>, transitive?: boolean }`
- **Response**:
  - `contract_sha256`, `mode: 'static' | 'runtime'`
  - `seed_nodes`: normalized graph keys for `changed_paths` / `symbol_ids`
  - `affected_symbols`: transitive downstream type/member/output nodes from `dependentsOf(..., { transitive: true })`
  - `affected_slots`: concrete runtime slot paths impacted (present in `'runtime'` mode)
  - `affected_constraints`: `{ id, instance, name, severity, current_status }[]` — exact invariants/assertions needing re-check
  - `inbound_references`: `{ from, member, slotPath, to }[]` (`$referrers` and `ref<T>` dependents pointing into any changed instance path)
  - `required_checks`: deduplicated sorted list of affected constraint IDs / output roots

#### `transition_check` and `transition_apply`

Wraps Stage 3 `CompiledTransition` with canonical `contract_sha256`, loss-free JSON support, and
audit integration:

- **Parameters (`transition_check`)**:
  - `transition_id: string`, `operation?: 'check' | 'invariants' | 'trace' | 'merge'` (default `'check'`)
  - `transition?: string`, `incremental?: boolean`, `enforce_deterministic_match?: boolean`
  - Depending on `operation`:
    - `'check'`: `before` / `before_json`, `event` / `event_json`, `after` / `after_json`
    - `'invariants'`: `before` / `before_json`, `after` / `after_json`
    - `'trace'`: `states` / `states_json`, `steps`
    - `'merge'`: `base` / `base_json`, `left` / `left_json`, `right` / `right_json`, `policy?: 'disjoint_entity_merge' | 'fail_on_conflict'`
- **Parameters (`transition_apply`)**:
  - `transition_id: string`, `operation?: 'apply' | 'simulate_trace'` (default `'apply'`)
  - `before` / `before_json`, `event` / `event_json`, `transition?: string`, `incremental?: boolean`, `steps?: TraceStepInput[]`, `stop_on_error?: boolean`, `max_steps?: number`
- **Response**: Returns Stage 3's exact `ok`, `portable`, `contract_sha256`, `before_hash`,
  `after_hash`, `stuttering`, canonical `diff` (`StateDiff`), `after_state_json`, `after_state`,
  `conflicts` (on `'merge'`), and dual-coordinate sorted `issues`.

### 3.3 End-to-end Generate → Validate → Explain → Impact → Repair → Transition-Check loop

Suppose a topology model enforces `$referrers` port-capacity conservation (each switch's uplink
allocation cannot exceed its `capacity_gbps`), and a contract model governs safe mutations over
immutable snapshots:

```text
  Step 1 (Describe):  agent calls model_describe("fabric")
                      -> receives types, ref<Port> edges, and derived total_allocated rules

  Step 2 (Validate):  agent proposes candidate JSON and calls model_validate("fabric", inputs)
                      -> ok: false, diagnostics: [{ code: "E6001", path: "switches[0]",
                         id: "Port.overbooked", message: "allocated 120 > capacity 100" }]

  Step 3 (Explain):   agent calls model_explain("fabric", inputs, diagnostic_id: "Port.overbooked")
                      -> reveals reads: ["switches[0].capacity_gbps", "servers[2].uplink"],
                         inbound $referrers from "servers[2].uplink",
                         and marks switches[0].total_allocated as derived (NOT in editable_inputs!)

  Step 4 (Impact):    before editing "$.servers[2].uplink", agent calls model_impact("fabric",
                         changed_paths: ["$.servers[2].uplink"], inputs)
                      -> lists every downstream derived sum and constraint affected

  Step 5 (Repair):    agent edits only editable input ("servers[2].uplink" moved to switches[1])
                      and calls model_validate("fabric", repaired) -> ok: true

  Step 6 (Commit gate): host executes transition_check("fabric_ops", operation: "check",
                         before: s0, event: reassign_event, after: repaired)
                      -> verifies preconditions, entity identities, frame policy (no unauthorized
                         switch deletion), postconditions, and invariants before host persistence
```

Because `rule_policy` defaults to `'locked'`, an agent **cannot** invoke `policy_register_model` to
delete `Port.overbooked` during Step 5; every check continues to execute against the pinned SHA-256
contract.

---

## 4. MCP wire protocol, resources, CLI `decl mcp`, and host SDK adapters

### 4.1 MCP JSON-RPC 2.0 lifecycle (`McpServerCore`)

`McpServerCore` implements transport-neutral JSON-RPC 2.0 request handling matching `lsp-core` in
style and following the MCP `2025-03-26` specification (with backward compatibility for
`2024-11-05`):

1. **Initialization & lifecycle**:
   - Client sends `initialize` (`{ protocolVersion, capabilities, clientInfo }`). Server responds
     with negotiated `protocolVersion` (`"2025-03-26"` if requested/newer, else `"2024-11-05"` if
     requested), `serverInfo: { name: "decl-mcp", version: VERSION }`, and
     `capabilities: { tools: { listChanged: false }, resources: { subscribe: false, listChanged: false } }`.
   - Client sends `notifications/initialized` (notification — no JSON-RPC response emitted).
   - `ping` returns `{}`.
2. **`tools/list`**:
   - Returns `{ tools: ToolDefinition[] }` where each entry includes `{ name, description, inputSchema, annotations }`.
   - When `rule_policy === 'locked'`, `policy_register_model` and `policy_register_transition` are
     omitted from `tools/list` by default (configurable via `advertise_locked_policy_tools?: boolean`),
     so agents do not waste context window tokens on permanently forbidden tools; calling them directly
     still fails closed with `AUTH_RULE_LOCKED`.
3. **`tools/call`**:
   - Accepts `{ name, arguments }` (normalizing dotted aliases to canonical underscore names).
   - Distinguishes cleanly between **invocation/authority errors (`isError: true`)** vs **domain
     validation/transition outcomes (`isError: false`)**:
     - Unknown tool (`tool not found`), missing/unknown `model_id`/`transition_id`, malformed
       arguments, `AUTH_RULE_LOCKED`, `AUTH_RULE_PINNED`, `AUTH_RULE_WEAKENED`,
       `AUTH_HASH_MISMATCH`, `AUTH_DATA_DENIED`, `AUTH_EXTENSION_DENIED`, or
       `AUTH_SECRET_PATH_DENIED` return a JSON-RPC `result` with `isError: true` and structured
       `{ ok: false, error: { code, message, ... } }` inside `structuredContent` and JSON text
       `content[0]`. (Protocol-level unknown JSON-RPC methods or malformed JSON-RPC framing return
       standard JSON-RPC `error` `-32601` / `-32600` / `-32700`.)
     - A valid tool invocation where input data fails schema/model constraints or transition
       invariants (`ok: false` from `model_validate`, `model_explain`, `transition_check`,
       `transition_apply`) returns **`isError: false`** with the full machine-readable payload in
       `structuredContent` and canonical single-line JSON in `content: [{ type: 'text', text }]`,
       allowing agent frameworks to continue the generate–validate–repair loop cleanly instead of
       aborting as a tool crash.
4. **`resources/list` and `resources/read`**:
   - Exposes read-only MCP resources for registered contracts, JSON Schemas, and the audit trail:
     - `decl://models/<id>/summary` (`application/json`) — `ModelSummary` + `contract_sha256`
     - `decl://models/<id>/ir` (`application/json`) — canonical `decl-ir/v1` envelope
     - `decl://models/<id>/schema` (`application/schema+json`) — Draft 2020-12 JSON Schema
     - `decl://transitions/<id>/summary` (`application/json`) — transition contract summary
     - `decl://transitions/<id>/ir` (`application/json`) — canonical `decl-transition/v1` envelope
     - `decl://audit/log` (`application/json`) — hash-chained `AuditRecord[]` + `chain_valid`

### 4.2 Canonical stdio framing (`decl mcp`)

Per the MCP stdio transport specification, messages are **newline-delimited (`\n`) single-line UTF-8
JSON-RPC 2.0 objects** (note: unlike LSP's `Content-Length` headers in `decl-lsp`, MCP stdio uses
one JSON object per line with no embedded newlines, serialized through Decl's canonical integer/float
serializer). `decl mcp` supports:

- `decl mcp --version` → prints `decl-mcp <VERSION>` (matching `decl --version` / `decl-lsp --version`
  conventions) and exits `0`.
- `decl mcp --help` → prints usage and flags and exits `0`.
- Startup preloading flags:
  - `--model [id=]path` (repeatable; accepts `.decl` module entry, `.ir.json` `decl-ir/v1`, or
    `.schema.json` `CompiledSchema`-ready JSON Schema; default ID derived from file stem)
  - `--transition [id=]path` (repeatable; `.transition.json` `decl-transition/v1`)
  - `--pin [id=]sha256` (repeatable; verifies preloaded or runtime artifact digest, failing startup
    with non-zero exit if preloaded digest mismatches)
  - `--rule-policy locked|append-only|mutable` (default `locked`)
  - `--allow-rule-weakening` (sets `forbid_rule_weakening: false`; rejected unless explicitly requested)
  - `--inspect-only` (sets `data_policy: 'inspect_only'`)
  - `--allow-extension <name>` (repeatable; enables `extension_policy` only for named extensions)

### 4.3 In-process host SDK adapters

Application developers using LangGraph, Vercel AI SDK, OpenAI Agents SDK, Anthropic SDK, FastAPI,
or native Rust orchestrators can use `AgentWorkspace` directly without spawning a subprocess:

- **TypeScript (`decl-ts/src/mcp.ts`, re-exported from `decl-lang/core` & `decl-lang`)**:
  - `new AgentWorkspace({ policy })` / `workspace.registerModel(...)` / `workspace.registerSchema(...)`
    / `workspace.registerTransition(...)`
  - `workspace.toToolDefinitions('mcp' | 'openai' | 'anthropic')`
  - `workspace.callTool(name, args)` (async-safe / pure synchronous execution, returns typed `AgentToolResult`)
  - `connectMcpServer(workspace, io)` (`McpServerCore`, browser/worker/Node-compatible)
- **Python (`decl-py/src/decl/mcp.py`)**:
  - `AgentWorkspace(policy=...)` with `register_model`, `register_schema`, `register_transition`
  - `workspace.to_tool_definitions(format="mcp" | "openai" | "anthropic")`
  - `workspace.call_tool(name, args)` (returns structured result + supports Pydantic/FastAPI/LangGraph `@tool` wrappers)
  - `McpServerCore` + `connect_mcp_server(...)`
- **Rust (`decl-rs/src/mcp.rs`)**:
  - `AgentWorkspace::new(policy)` with `register_model`, `register_schema`, `register_transition`
  - `workspace.to_tool_definitions(ToolSchemaFormat::{Mcp, OpenAi, Anthropic})` returning lossless `CoreValue` (and optional `--features serde` `serde_json::Value` helpers `call_tool_serde`, `to_tool_definitions_serde`)
  - `McpServerCore` driving stdio and in-memory JSON-RPC slices

---

## 5. Conformance corpus, implementation sequence, and exit criteria

### 5.1 Shared corpus (`tests/mcp/`) and parity gate

Following Stages 1–3 (`tests/ir/`, `tests/schema/`, `tests/transition/`, `tests/lsp/`), Stage 4 adds
a shared corpus under `tests/mcp/` driven across TypeScript, Rust, and Python and verified by
`== mcp:` and `== mcp-stdio:` sections in
[tests/parity/differential.py](../../tests/parity/differential.py):

1. `tests/mcp/expected.json` covering:
   - Tool schema generation (`toToolDefinitions` for `'mcp'`, `'openai'`, and `'anthropic'`) confirming every tool name matches `^[a-zA-Z0-9_-]{1,64}$`
   - Full `registry_list` + `model_describe` (including JSON Schema + loss report)
   - `model_validate` (`ok: true`, constraint failure, `fail_on_warn`, >53-bit `BigInt` lossless `input_json`)
   - `model_evaluate` (defaults/derived computation + canonical `outputs_json`)
   - `model_explain` (violation diagnosis, `$referrers` edges, and `editable_inputs` excluding `derived` and `hidden` fields)
   - `model_impact` (static symbol impact and runtime slot blast radius + inbound `ref<T>`)
   - `transition_describe`, `transition_check` (`check`, `invariants`, `trace`, 3-way `merge`), and `transition_apply` (`apply`, `simulate_trace`) with canonical SHA-256 hashes and dual-path issues
   - **Authority & rule-weakening gate cases**:
     - `AUTH_RULE_LOCKED` on `policy_register_*` under default `'locked'`
     - `AUTH_RULE_PINNED` on overwriting an existing ID under `'append_only'`
     - `AUTH_HASH_MISMATCH` on `expected_sha256` mismatch
     - `AUTH_RULE_WEAKENED` on constraint deletion, severity downgrade (`error` → `warn`), frame loosening, and member removal under `'mutable'` (`forbid_rule_weakening: true`)
     - Permitted additive strengthening (`rule_weakened: false`) + `AUTH_DATA_DENIED` under `'inspect_only'` + `AUTH_EXTENSION_DENIED` + `AUTH_SECRET_PATH_DENIED`
   - **Hash-chained audit verification**: deterministic `AuditRecord` sequence across allowed + denied calls and `verifyAuditChain() === true` (plus tamper detection unit tests in each suite)
2. Scripted `decl mcp` JSON-RPC 2.0 stdio sessions (`tests/mcp/sessions/*.json`) replayed identically against `node decl-ts/dist/cli.js mcp ...`, `target/release/decl mcp ...`, and `decl-py` `decl.cli` `mcp ...`, diffed byte-for-byte in `differential.py`.

### 5.2 Implementation sequence (Work Package I)

Executed in three gated steps matching Stages 1, 2, and 3:

1. **Step 4A — TypeScript reference (`decl-ts/src/mcp.ts`, `cli.ts`) + `tests/mcp/` corpus** *(Completed)*
   - Implemented `AgentWorkspace`, `AuthorityPolicy`, `computeRuleDelta`, `AuditRecord`/`verifyAuditChain`,
     all 12 tools + §8.1 dotted aliases, `toToolDefinitions`, and `McpServerCore` in
     `decl-ts/src/mcp.ts` (re-exported from [core.ts](../../decl-ts/src/core.ts) and
     [index.ts](../../decl-ts/src/index.ts), zero `parse`/wasm/fs imports), plus `decl mcp` stdio
     host in [cli.ts](../../decl-ts/src/cli.ts).
   - Authored `tests/mcp/` corpus + `decl-ts/tests/mcp_test.ts` (including parser-isolation check,
     in-memory multi-step generate–validate–explain–impact–repair–transition-check scenario, tamper
     detection, and `decl mcp` stdio spawn).
   - Verified: `make format && make lint && npm test -w decl-lang`.
2. **Step 4B — Faithful Rust (`decl-rs`) & Python (`decl-py`) ports + `differential.py` parity gate** *(Completed — commit `abd0c35`)*
   - Implemented `decl-rs/src/mcp.rs` + `decl mcp` in `decl-rs/src/cli.rs` + `decl-rs/tests/mcp_test.rs`
     + `decl-rs/examples/mcp_corpus.rs` (including `--features serde` typed tool adapters and
     parser-free checks).
   - Implemented `decl-py/src/decl/mcp.py` + `decl mcp` in `decl-py/src/decl/cli.py` +
     `decl-py/tests/mcp_test.py` + `decl-py/scripts/mcp_corpus.py`.
   - Extended [tests/parity/differential.py](../../tests/parity/differential.py) with `== mcp:` and
     scripted `== mcp-stdio:` replay and verified `make format && make lint && make site && make verify`
     exited `0` with `0 different` across all three implementations.
3. **Step 4C — Packaging smoke tests, workflow examples, tooling docs & Strategy closure** *(Completed)*
   - Extended `decl-ts/scripts/smoke-dist.mjs` and `decl-py/scripts/smoke.py` to verify `decl mcp`
     CLI stdio sessions and parser-free `decl-lang/core` / `decl.mcp` agent tool workflows.
   - Authored end-to-end agent repair & MCP integration docs ([06_mcp.md](../tooling/06_mcp.md)),
     updated `docs/tooling/01_cli.md`, `docs/README.md`, `site/scripts/sync-docs.mjs`, root &
     package READMEs, and Work Packages A–I completion status in
     [05_semantic_core_strategy.md](05_semantic_core_strategy.md).
   - Verified full release gates (`cargo test --locked --all-features`,
     `RUSTDOCFLAGS="-D warnings" cargo doc`, packaging smoke checks, `make format && make lint &&
     make site && make verify`).

### 5.3 Strategy §8 / §11 Work Package I exit criteria matrix

| [Strategy §8 / §11 Gate I](05_semantic_core_strategy.md#11-work-packages-and-decision-gates) criterion | Satisfied by this design |
|---|---|
| 1. Exposes `model.describe`, `validate`, `evaluate`, `explain`, `impact`, and `transition.check` through MCP and agent interfaces | All 12 canonical tools (`^[a-zA-Z0-9_-]{1,64}$`) plus §8.1 dotted aliases implemented inside parser-free `McpServerCore` / `AgentWorkspace`, `decl mcp` stdio transport, and `mcp` / `openai` / `anthropic` SDK tool schemas (§1.3, §3.1, §4). |
| 2. Separate permissions for rules, data, extensions, and secrets; prevents silent rule weakening with audit trail | Four orthogonal `AuthorityPolicy` axes (`rule_policy`, `data_policy`, `extension_policy`, `secret_policy`), SHA-256 contract pinning, structural `computeRuleDelta` (`forbid_rule_weakening: true`), and tamper-evident SHA-256 hash-chained `AuditRecord` log (§2). |
| 3. Reproducibility and diagnostic quality for generate–validate–repair loops | Canonical JSON & lossless `*_json` handling across >53-bit ints, sorted `AgentDiagnostic`s, `model_explain` filtering out `derived`/`hidden` slots from `editable_inputs`, `model_impact` `$referrers` blast radius, zero wall-clock nondeterminism, and byte-identical 3-language parity gated by `tests/mcp/` + `make verify` (§3.2, §3.3, §5.1). |

### 5.4 Stage 4 completion and Work Package I verification summary

Stage 4 closes Work Package I across TypeScript, Rust, and Python while preserving every normative invariant:

- **Zero new runtime dependencies & parser-free execution**: `decl-ts`, `decl-rs`, and `decl-py` keep their dependency manifests minimal (`{}` / `tree-sitter>=0.25` / existing lockfile), and `AgentWorkspace` + `McpServerCore` import zero parser or filesystem primitives across all three runtimes.
- **Permission separation & anti-rule-weakening**: Orthogonal `rule_policy`, `data_policy`, `extension_policy`, and `secret_policy` controls, SHA-256 contract pinning, `computeRuleDelta` structural + subsumption checks, and SHA-256 hash-chained `AuditRecord` logs prevent silent rule weakening or host secret leakage across tool calls.
- **Packaging, docs, and 3-language parity**: [06_mcp.md](../tooling/06_mcp.md), package READMEs, `smoke-dist.mjs`, `smoke.py`, and `tests/parity/differential.py` (`== mcp:` + `== mcp-stdio:`) verify byte-identical tools, diagnostics, diffs, and stdio JSON-RPC 2.0 sessions with `0 different` under `make verify`.
