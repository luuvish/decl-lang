# IR cases (`decl-ir/v1`)

The three packages expose the Stage 1 semantic core (`decl-ir/v1` IR,
programmatic `ModelBuilder` / `defineModel`, lossless `CoreValue` /
`CoreInput`, `compileModel`, and `CompiledModel`) in one contract across
TypeScript, Rust, and Python. `service_graph.decl` is the canonical
`.decl` fixture; `cases.json` lists the corpus cases; `expected.json`
holds the reviewed reference answers.

Every driver runs from the repository root with repository-relative
paths and emits one JSON array of answers preserving exact object key
order:

- `ir_roundtrip`: `{ name, ok, portable, roundtrip_idempotent, builder_ir_matches }` — lowers `.decl` via `sourceToIr`, round-trips through `serializeIr`/`parseIr`, strips origins, and checks byte-identical canonical IR against programmatic `buildServiceGraphIr()`.
- `eval_default`: `{ name, ok, portable, builder_matches, demo_json }` — compiles `.decl`-sourced IR and builder IR via `compileModel`, checks identical canonical `outputsJson["demo"]`.
- `validate_bound`: `{ name, ok, portable, builder_diags_match, diagnostics }` — binds JSON `CoreInput` to `topology` on both `.decl` and builder models, checks identical sorted semantic diagnostic tuples, and returns `CoreDiagnostic[]` in §12.2 field order (`file, code, id, severity, message, path, location`, absent fields omitted).
- `lossless_value_input`: `{ name, ok, portable, matches_outputs_json, demo_json }` — binds lossless `CoreInput::Value` (`big_id = 9007199254740993`, `weight = 6.0`, `ratio = 6.0`) and verifies `coreValueToJson(outputsValue["demo"]) === outputsJson["demo"]`.
- `programmatic_no_e4052`: `{ name, ok, portable, compile_diagnostics, default_allowed_json, override_allowed_json }` — constructs `(flag ?? true) && gate` directly in `IrExpr` without surface syntax checks (`E4052`) and evaluates both fallback and bound inputs.
- `universe_ir`: `{ name, ok, portable, entry, module_ids, roundtrip_idempotent, prod_json }` — lowers multi-module `examples/svcgraph/main.decl` via `universeToIr`, strips origins, round-trips JSON, compiles from IR without disk I/O, and evaluates `prod`.
- `inspect`: `{ name, ok, summary }` — compiles `service_graph.decl` IR and returns `CompiledModel.inspect()` `ModelSummary`.
- `parse_ir_raw`: `{ name, ok, diagnostics }` — calls `parseIr` on malformed or unsupported IR wire text and checks fail-closed diagnostics (`E1001`, `E1002`).
- `compile_raw`: `{ name, ok, portable, permitted_ok, permitted_portable, diagnostics }` — verifies unpermitted `extensions` fail closed (`E1003`) while `allowExtensions` succeeds with `portable: false`.

The drivers, one per language, each compared with `expected.json` by
its suite and run by the parity harness:

| Language | Driver | Suite |
|---|---|---|
| TypeScript | `decl-ts/scripts/ir-corpus.ts` | `decl-ts/tests/ir_test.ts` |
| Rust | `decl-rs/examples/ir_corpus.rs` (`cargo run --release --example ir_corpus`) | `decl-rs/tests/ir_test.rs` |
| Python | `decl-py/scripts/ir_corpus.py` | `decl-py/tests/ir_test.py` |
