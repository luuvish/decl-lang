# AI agents and MCP — `decl mcp` and `AgentWorkspace`

`decl mcp` and `AgentWorkspace` expose Decl's pure semantic core, Schema/JSON Schema layer, and state-transition engine to AI agents over the Model Context Protocol (MCP) and host LLM tool-calling interfaces (`OpenAI`, `Anthropic`, `MCP`). Semantics stay inside the deterministic Decl core (`decl-ir/v1` and `decl-transition/v1`), while tool schemas act as thin, structured I/O adapters guarded by an orthogonal `AuthorityPolicy`, structural anti-rule-weakening checks, and a tamper-evident SHA-256 hash-chained audit trail. All three implementations — TypeScript (`decl-lang/core`), Rust (`decl_lang::mcp`), and Python (`decl.mcp`) — share identical wire outputs, error codes, and digests (`tests/parity/differential.py`).

This document is informative; the underlying semantics are fixed by the [specification](../specification/01_introduction.md), the [design charter](../design/02_design_decisions.md), and the [Stage 4 architecture design](../design/09_stage4_mcp_agent_tools.md).

```
decl mcp --version
decl mcp --help
decl mcp [--model [id=]path]... [--transition [id=]path]... [--pin [id=]sha256]...
         [--rule-policy locked|append-only|mutable] [--allow-rule-weakening]
         [--inspect-only] [--allow-extension name]... [--advertise-locked-policy-tools]
```

## 1. Architecture and runtime isolation

Stage 4 keeps host file I/O and tree-sitter parsing cleanly separated from tool execution:

- **Parser-free in-process core.** `AgentWorkspace`, `McpServerCore`, `computeRuleDelta`, `verifyAuditChain`, and `connectMcpServer` import zero parser bindings (`parse`, `web-tree-sitter`, `decl._tree_sitter`) and zero host filesystem modules (`node:fs`, `std::fs`, `os`, `pathlib`). The TypeScript reference runs identically in Node.js, browsers, and edge workers via `decl-lang/core`; Rust (`decl_lang::core`) and Python (`decl.core`) enforce the same compile-time and AST isolation checks in their suites.
- **Preloading CLI host.** `decl mcp` handles CLI flag parsing, filesystem reads, optional `.decl` compilation via `universeToIr` / `universe_to_ir`, SHA-256 contract pinning, and newline-delimited JSON-RPC 2.0 framing over standard input and standard output.

## 2. Command line (`decl mcp`)

`decl mcp` starts a synchronous or streaming newline-delimited JSON-RPC 2.0 server over stdio:

- `--version` prints `decl-mcp <version>` to standard output and exits `0`.
- `--help` / `-h` prints usage to standard output and exits `0`.
- `--model [id=]path` (repeatable) preloads a `.decl` universe, `.ir.json` (`decl-ir/v1`), `.schema.json` (Draft 2020-12 JSON Schema), or `.json` file under identifier `id` (defaulting to the basename without extension). Duplicate identifiers are rejected with exit `2`.
- `--transition [id=]path` (repeatable) preloads a `.transition.json` (`decl-transition/v1`) contract.
- `--pin [id=]sha256` (repeatable) verifies that the compiled canonical IR digest matches the pinned 64-character SHA-256 hex string before exposing tools. A bare `--pin <sha256>` without `id=` requires exactly one preloaded artifact. Mismatches fail startup cleanly on standard error with `AUTH_HASH_MISMATCH` and exit `1`.
- `--rule-policy locked|append-only|mutable` controls runtime rule registration (default: `locked`).
- `--allow-rule-weakening` disables the default anti-rule-weakening gate on replacements under `mutable` policy.
- `--inspect-only` restricts execution tools that carry runtime documents or inputs (`data_policy = 'inspect_only'`).
- `--allow-extension name` (repeatable) opts into explicit non-portable extensions; by default, only `extensions: []` portable contracts are accepted.
- `--advertise-locked-policy-tools` keeps `policy_register_model` and `policy_register_transition` in `tools/list` even under `rule_policy = 'locked'` (the CLI sets this flag on by default so policy denials appear in tool traces; `AgentWorkspace` defaults `advertise_locked_policy_tools` to `false` in programmatic embeddings).

**Exit codes:** `0` on `--version`, `--help`, or clean EOF; `1` on missing file, invalid IR/syntax, compile error, `AUTH_EXTENSION_DENIED`, or `AUTH_HASH_MISMATCH` during startup preload; `2` on invalid CLI flags or duplicate IDs.

### JSON-RPC 2.0 methods and resources

- Supported protocol versions: `2025-03-26` (default) and `2024-11-05`.
- Supported methods: `initialize`, `ping`, `tools/list`, `tools/call`, `resources/list`, and `resources/read` (notifications omit `id` and produce no response). Unknown methods return JSON-RPC `-32601`; malformed JSON returns `-32700`; invalid requests return `-32600`; invalid params or unknown URIs return `-32602`.
- `resources/list` and `resources/read` expose read-only snapshots (never host files):
  - `decl://models/<id>/summary` — canonical model summary, digest, and pin/portability metadata
  - `decl://models/<id>/ir` — canonical `decl-ir/v1` wire JSON
  - `decl://models/<id>/schema` — exported Draft 2020-12 JSON Schema (`application/schema+json`)
  - `decl://transitions/<id>/summary` — transition names, frame policies, and entity/state invariants
  - `decl://transitions/<id>/ir` — canonical `decl-transition/v1` wire JSON
  - `decl://audit/log` — hash-chained `AuditRecord[]` sequence with `chain_valid` verification flag

## 3. Tool catalog and lossless data boundary

`AgentWorkspace` registers 12 canonical tools (matching `^[a-zA-Z0-9_-]{1,64}$`) and accepts Strategy §8.1 dotted aliases via `normalizeToolName` / `normalize_tool_name`:

| Canonical name | Dotted alias | Purpose | Category |
|---|---|---|---|
| `registry_list` | `registry.list` | List registered models, schemas, transitions, hashes, and pin flags | Read |
| `model_describe` | `model.describe` | Inspect model summary, static dependency overview, and optional JSON Schema + loss report | Read |
| `model_validate` | `model.validate` | Validate inputs or schema payloads with exact `ref<T>`, `$referrers`, and optional `fail_on_warn` | Data |
| `model_evaluate` | `model.evaluate` | Evaluate defaults, comprehensions, and derived members with lossless `outputs_json` and path redaction | Data |
| `model_explain` | `model.explain` | Trace failing assertions to `reads`, `ref_edges`, `editable_inputs`, and `non_editable_slots` (`derived`/`hidden`) | Data |
| `model_impact` | `model.impact` | Compute static symbol or runtime slot blast radius (`affected_constraints`, `inbound_references`, `required_checks`) | Read / Data |
| `transition_describe` | `transition.describe` | Inspect identities, transitions, frame policies, and invariants of a registered contract | Read |
| `transition_check` | `transition.check` | Verify single `check`, `invariants`, bounded `trace`, or 3-way `merge` | Data |
| `transition_apply` | `transition.apply` | Purely execute `apply` or `simulate_trace` returning canonical `after_state_json`, hashes, and `StateDiff` | Data |
| `policy_register_model` | `policy.register_model` | Register or update a `decl-ir/v1` model subject to policy, pin, and rule-delta gates | Policy |
| `policy_register_transition` | `policy.register_transition` | Register or update a `decl-transition/v1` contract subject to policy, pin, and rule-delta gates | Policy |
| `audit_log` | `audit.log` | Inspect the tamper-evident hash chain with `since_seq`, `limit`, and status counters | Read |

`ws.toToolDefinitions(format)` (or `to_tool_definitions` in Rust/Python) projects tool schemas into `'mcp'`, `'openai'`, or `'anthropic'` structures. Rust's `--features serde` crate build additionally provides `to_tool_definitions_serde`, `call_tool_serde`, and `register_schema_serde`.

**Lossless numeric and string boundary.** Every `callToolCore` invocation and JSON-RPC request preserves lossless `CoreValue` decoding (`input_json`, `value_json`, `before_json`, `event_json`, `after_json`, `states_json`, `base_json`, `left_json`, `right_json`) so arbitrary-precision integers beyond `±(2^53 - 1)` and float lexical forms (`6.0`) never lose fidelity. Outputs always include canonical `outputs_json` / `after_state_json` alongside an explicit `int_precision_loss` flag whenever a JS host `number` projection would truncate an integer.

## 4. Authority policy, anti-rule-weakening, and audit trail

`AuthorityPolicy` separates permissions across four orthogonal axes:

1. **Rule permissions (`rule_policy`):** `'locked'` rejects all `policy_register_*` calls (`AUTH_RULE_LOCKED`), `'append_only'` allows only new IDs and blocks overwrites (`AUTH_RULE_PINNED`), and `'mutable'` permits replacements unless `pinned: true` or `forbid_rule_weakening: true`.
2. **Anti-rule-weakening (`forbid_rule_weakening` + `computeRuleDelta`):** Before replacing an unpinned model or transition under `mutable` policy, `computeRuleDelta` / `compute_rule_delta` checks structural IR facts and type subsumption (`subsumes`). Any removed constraint, modified non-conjunctive constraint, diagnostic or invariant severity downgrade (`error -> warn -> info`), opened closed record, type or input widening, loosened `frame` policy (`default: preserve_unmentioned -> allow_all`, added mutable fields, removed `forbid_add`/`forbid_remove`), removed `event_type`/`event_model`/`identity`, or newly added extension sets `rule_weakened = true` and fails closed with `AUTH_RULE_WEAKENED` plus the structured `rule_delta` payload. Purely additive strengthening (such as appending an `&&` conjunct or adding a constraint) reports `rule_weakened = false` and succeeds when unpinned.
3. **Data permissions (`data_policy`):** `'inspect_only'` allows schema/dependency inspection (`registry_list`, `model_describe`, `transition_describe`, static `model_impact`, `audit_log`) while denying runtime document execution (`AUTH_DATA_DENIED`).
4. **Extension and secret guards (`extension_policy`, `secret_policy`):** Rejects non-portable extensions unless explicitly allow-listed (`AUTH_EXTENSION_DENIED`), forbids `$env:` / `env://` secret directives and dynamic/traversal host file path arguments (`AUTH_SECRET_PATH_DENIED`), and replaces configured `redact_paths` patterns (e.g. `report.servers[*].admin_token`) with `"[REDACTED]"` in both `outputs` and `outputs_json`.

Every preload (`init_register`) and every tool call (`tool_call` — whether `allowed`, `denied`, or `error`) appends a deterministic `AuditRecord` chained via `prev_entry_hash` (`0{64}` at `seq = 0`) and `entry_hash = sha256(canonical_json(preimage))`. `verifyAuditChain` / `verify_audit_chain` recomputes every preimage hash from `seq = 0` to detect field tampering, sequence renumbering, or record deletion.

## 5. Generate–validate–repair workflows in host languages

In an agent repair loop, inspect violations with `model_explain`, restrict edits to `editable_inputs` (never `non_editable_slots` such as `derived` or `hidden` members), evaluate downstream impact via `model_impact`, and gate final candidate state transitions with `transition_check`:

### TypeScript (`decl-lang/core`)

```ts
import {
  AgentWorkspace,
  Assert,
  Expr,
  McpServerCore,
  Type,
  TypeCompiler,
  tpl,
} from 'decl-lang/core';

const Port = Type.Object(
  { name: Type.String(), vlan: Type.Integer({ minimum: 1, maximum: 4094 }) },
  ($) => ({
    derived: { effective_vlan: [Type.Integer(), $.vlan] },
    asserts: [
      Assert('no_reserved_vlan', Expr.name('effective_vlan').ne(1002), {
        severity: 'error',
        message: tpl`vlan ${$.vlan} is reserved`,
      }),
    ],
  }),
  { name: 'PortConfig' },
);

const ws = new AgentWorkspace({ policy: { rule_policy: 'locked' } });
ws.registerSchema('port', TypeCompiler.compile(Port));

const explained = ws.callTool('model_explain', {
  model_id: 'port',
  value: { name: 'eth0', vlan: 1002 },
});
// explained.structured.editable_inputs targets `$.vlan`; `$.effective_vlan` stays in non_editable_slots
const srv = new McpServerCore(ws);
```

### Python (`decl.core`)

```python
from decl.core import AgentWorkspace, Assert, Expr, F, Type, TypeCompiler, tpl

port = Type.Object(
    {"name": Type.String(), "vlan": Type.Integer(minimum=1, maximum=4094)},
    derived={"effective_vlan": (Type.Integer(), F.vlan)},
    asserts=[
        Assert(
            "no_reserved_vlan",
            Expr.name("effective_vlan").ne(1002),
            severity="error",
            message=tpl("vlan ", F.vlan, " is reserved"),
        )
    ],
    name="PortConfig",
)

ws = AgentWorkspace(policy={"rule_policy": "locked"})
ws.register_schema("port", TypeCompiler.compile(port))
explained = ws.call_tool("model_explain", {"model_id": "port", "value": {"name": "eth0", "vlan": 1002}})
assert ws.verify_audit_chain()
```

### Rust (`decl_lang::core`)

```rust
use decl_lang::core::{
    AgentWorkspace, AuthorityPolicy, McpServerCore, RegisterArtifactOptions, RulePolicy,
};

let mut ws = AgentWorkspace::new(Some(AuthorityPolicy {
    rule_policy: Some(RulePolicy::Locked),
    ..Default::default()
}));
ws.register_model("fabric", include_str!("../../tests/mcp/fabric.ir.json"), Some(&RegisterArtifactOptions::default()))?;
let mut server = McpServerCore::new(ws);
let _response = server.handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#);
```

## 6. Status

Delivered (Stage 4 / Work Package I, 2026-11-16): implemented identically across `decl-ts`, `decl-rs`, and `decl-py` with zero new mandatory runtime dependencies, parser/filesystem isolation for `AgentWorkspace` and `McpServerCore`, CLI stdio server (`decl mcp`), packaging smoke coverage, and full integration in the repository parity harness.

## 7. Verification

- [tests/mcp/](../../tests/mcp/README.md) holds 20 shared API/protocol/authority/rule-delta/audit cases (`cases.json` / `expected.json`) and 2 scripted `decl mcp` stdio sessions (`sessions/repair_loop.json`, `sessions/authority_gate.json`).
- `tests/parity/differential.py` (`make verify`) replays every corpus case (`== mcp:`) and every CLI flag and scripted session (`== mcp-stdio:`) across TypeScript, Rust, and Python, enforcing byte-for-byte parity on stdout, stderr, exit codes, canonical JSON outputs, and SHA-256 digests (`0 different`).
- Each implementation's suite (`decl-ts/tests/mcp_test.ts`, `decl-rs/tests/mcp_test.rs`, `decl-py/tests/mcp_test.py`) verifies parser/filesystem isolation, `verifyAuditChain` tamper and truncation detection, and in-process schema + transition workflows; `decl-ts/scripts/smoke-dist.mjs` and `decl-py/scripts/smoke.py` verify the shipped npm tarball and Python wheel.
