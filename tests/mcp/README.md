# AI Agent Workspace, Authority Gate, Audit Chain, and MCP Cases (Stage 4)

The three packages expose the Stage 4 parser-free agent integration layer
(`AgentWorkspace`, `AuthorityPolicy`, `computeRuleDelta`, `verifyAuditChain`,
`McpServerCore`, `toToolDefinitions`, and `decl mcp` stdio host) under one
deterministic behavioral contract across TypeScript, Rust, and Python
(`docs/design/09_stage4_mcp_agent_tools.md`).

`cases.json` defines every in-process tool call, schema projection, rule-delta
check, authority denial, and JSON-RPC 2.0 protocol scenario purely in JSON
alongside reusable IR fixtures (`fabric.ir.json`, `fabric_ops.transition.json`);
`expected.json` holds the reviewed reference answers, and `sessions/` holds
scripted end-to-end `decl mcp` stdio sessions.

Every driver runs from the repository root with repository-relative paths and
emits one JSON array of answers preserving exact object key order and canonical
64-bit integer / float serialization:

1. **`tool_catalog_and_describe`**:
   - Verifies deterministic `toToolDefinitions('mcp' | 'openai' | 'anthropic')`
     schemas (respecting `advertise_locked_policy_tools: true` vs `false`),
     dotted Strategy §8.1 alias normalization (`decl.validate`,
     `decl.transition.check`, etc.), `registry_list`, `model_describe` (with
     `include_json_schema: true`), and `transition_describe`.
2. **`validate_evaluate_precision_and_secrets`**:
   - Validates and evaluates valid, warning (`high_utilization` with
     `fail_on_warn: false` vs `true`), and error (`overbooked`) `Fabric` states.
   - Verifies lossless >53-bit `BigInt` (`9007199254740993`) preservation via
     `input_json` (`int_precision_loss: true`, exact integer preserved in
     `outputs_json` and canonical JSON responses) and `secret_policy.redact_paths`
     scrubbing (`[REDACTED]` + `redacted_paths`).
3. **`explain_impact_and_repair_loop`**:
   - Exercises `model_explain` on an overbooked `Switch` (`E6001` /
     `overbooked`), exposing concrete `reads`, `$referrers` `ref_edges`, and
     `editable_inputs` (`capacity_gbps`, `uplink`, `bandwidth_gbps`) while
     relegating `derived total_allocated` and `hidden internal_tag` to
     `non_editable_slots`.
   - Exercises `model_impact` in both `static` mode (`symbol_ids`) and
     `runtime` mode (`changed_paths` + `inputs` showing `$referrers`
     `inbound_references`, `affected_slots`, `affected_constraints`, and
     `required_checks`), followed by minimal repair and `transition_check`
     commit verification.
4. **`transitions_and_frames`**:
   - Exercises `transition_check` (`check`, `invariants`, `trace`, `merge`) and
     `transition_apply` (`apply`, `simulate_trace`) on `fabric_ops`, including
     unauthorized entity deletion caught in `phase: "frame"`.
5. **`authority_gate_and_rule_delta`**:
   - Verifies all seven `AUTH_*` denial codes (`AUTH_RULE_LOCKED`,
     `AUTH_RULE_PINNED`, `AUTH_RULE_WEAKENED`, `AUTH_HASH_MISMATCH`,
     `AUTH_DATA_DENIED`, `AUTH_EXTENSION_DENIED`, `AUTH_SECRET_PATH_DENIED`).
   - Verifies additive constraint strengthening (`rule_weakened: false` under
     `mutable` + `forbid_rule_weakening: true`) and direct `computeRuleDelta`
     coverage (removed assertions, `error` -> `warn` severity downgrade, widened
     scalar bounds, opened closed records, loosened transition frame policies,
     removed entity identities, and added non-portable extensions).
6. **`audit_chain_and_mcp_protocol`**:
   - Exercises `audit_log` pagination (`from_seq`, `limit`, `chain_valid: true`)
     and `McpServerCore` JSON-RPC 2.0 protocol lines (`initialize` with
     `2025-03-26` and `2024-11-05`, `notifications/initialized`, `ping`,
     `tools/list`, `tools/call` preserving `9007199254740993`, `resources/list`,
     `resources/read`, parse errors, and unknown methods); `serverInfo.version`
     is normalized to `<version>` in `expected.json`.
7. **`sessions/`**:
   - Scripted stdio `decl mcp` end-to-end conversations (`repair_loop.json`,
     `authority_gate.json`) verified byte-for-byte against `expected_exit` and
     `expected_stdout_lines` (`<version>` is substituted with the active package
     version during replay, matching `tests/lsp/`).

The drivers, one per language, each compared with `expected.json` by its suite:

| Language | Driver | Suite |
|---|---|---|
| TypeScript | `decl-ts/scripts/mcp-corpus.ts` | `decl-ts/tests/mcp_test.ts` |
| Rust | `decl-rs/examples/mcp_corpus.rs` | `decl-rs/tests/mcp_test.rs` |
| Python | `decl-py/scripts/mcp_corpus.py` | `decl-py/tests/mcp_test.py` |
