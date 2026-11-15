# Transition IR & State Transition Cases (`decl-transition/v1`, `CompiledTransition`)

The three packages expose the Stage 3 portable state transition contract layer
(`decl-transition/v1`), persistent entity identity & identity-aware `ref<T>`
diff, 6-phase transition pipeline, declarative `frame` verification,
Stuttering/Reflexivity incremental checks, bounded trace checking, and 3-way
concurrent merge verification under one behavioral contract across TypeScript,
Rust, and Python (`docs/design/08_stage3_state_transitions.md`).

`cases.json` defines every test purely in JSON alongside reusable
`decl-transition/v1` envelope fixtures (`topology.transition.json`,
`router_ports.transition.json`, `invariants_strict.transition.json`);
`expected.json` holds the reviewed reference answers.

Every driver runs from the repository root with repository-relative paths and
emits one JSON array of answers preserving exact object key order:

1. **`ir_roundtrip`**:
   - Serializes and re-parses `topology.transition.json`, checks normalized
     idempotence, verifies `inspect()` metadata and static dependency graphs,
     verifies canonical `stateHash` invariance under key order and `-0.0`/`0.0`,
     and checks lossless `64`-bit integer (`9007199254740993`) preservation.
   - Verifies fail-closed rejection (`E1001`–`E1003` / compile diagnostics) for
     malformed JSON, unknown `transition_ir_version`, non-empty `extensions`,
     function missing `compute`, relation defining `compute`, invalid identity
     key types, and overlapping union dispatch arms.
2. **`entity_identity_and_move`**:
   - Reorders `services` `[gateway, auth] -> [auth, gateway]` with `Link.source`
     updated from `$.services[0]` to `$.services[1]` and confirms
     `moved: true, modified: false` for `Service("gateway")` and
     `moved: false, modified: false` for `Link("lnk-1")` (false diff
     eliminated).
   - Inserts `metrics` at `$.services[0]` while leaving `Link("lnk-1").source`
     at `$.services[0]` and confirms silent-retargeting detection (`modified:
     true, modified_fields: ["source"]`) plus `immutable` violation with dual
     `before_path` and `after_path`.
   - Verifies stuttering diff (`diff(s, s)` -> `stuttering: true`,
     `has_changes: false`) and hierarchical parent-scoped `Router` / `PortItem`
     identities (allowing `"eth0"` on distinct routers while rejecting duplicate
     `"eth0"` inside the same router with `E6001`).
3. **`precondition_and_deterministic_apply`**:
   - Runs `apply(S_t, E_t)` for valid `scale_service`, verifying canonical next
     state, lossless `9007199254740993` & float `6.0` preservation, derived
     `endpoint`, and `$referrers`-derived `inbound_count`.
   - Verifies precondition failure short-circuits cleanly at
     `phase: "precondition"` before `compute` or Phase 5–6 invariants run, and
     that non-fatal `W6001` `high_replicas` warnings propagate with `ok: true`.
4. **`relational_contract_and_frame`**:
   - Validates relational transition `rebalance_replicas` via
     `check(S_t, E_t, S_{t+1})`: valid non-deterministic candidate passes,
     unpermitted field/entity edit fails in `phase: "frame"` with `E6001`,
     unpermitted add/remove fails in `phase: "frame"`, conservation failure
     fails in `phase: "postcondition"`, and a functional `check` candidate
     diverging from deterministic `compute` fails when
     `enforceDeterministicMatch: true`.
5. **`relationship_invariant_across_states`**:
   - Exercises `monotonic` (`strictly_increasing` vs `non_decreasing` under the
     Stuttering/Reflexivity Law: `strictly_increasing` fails on unchanged
     matched entities while `non_decreasing` and `immutable` skip safely),
     `on_added`, `on_removed`, `on_matched`, and `$referrers`-aware
     cross-snapshot `state_invariants`, verifying byte-identical output between
     `incremental: true` and `incremental: false`.
6. **`bounded_trace_and_concurrent_merge`**:
   - Runs a 3-step `simulateTrace` and `checkTrace` sequence (`add_service` ->
     `add_link` -> `scale_service`), `maxSteps` guard rejection, and mismatched
     `states`/`steps` length rejection.
   - Verifies `checkConcurrentMerge(base, left, right)`: disjoint edits
     auto-merge deterministically, same-field write-write (`modify_modify`)
     conflicts fail, cross-entity removal vs dangling `ref<Service>`
     (`left` removes `auth`, `right` adds `Link -> auth`) fails with `E6002` /
     merge conflict diagnostics, and `optimistic_serialize` hash mismatch fails.

The drivers, one per language, each compared with `expected.json` by its suite:

| Language | Driver | Suite |
|---|---|---|
| TypeScript | `decl-ts/scripts/transition-corpus.ts` | `decl-ts/tests/transition_test.ts` |
| Rust | `decl-rs/examples/transition_corpus.rs` | `decl-rs/tests/transition_test.rs` |
| Python | `decl-py/scripts/transition_corpus.py` | `decl-py/tests/transition_test.py` |
