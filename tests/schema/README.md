# Schema & JSON Schema cases (`Type.*`, `TypeCompiler`, `json-schema`)

The three packages expose the Stage 2 schema, dependency-graph, and Draft
2020-12 JSON Schema layer in one behavioral contract across TypeScript, Rust,
and Python (`docs/design/07_stage2_schema_integration.md`). `cases.json` lists
the corpus cases across all six parity categories; `expected.json` holds the
reviewed reference answers.

Every driver runs from the repository root with repository-relative paths and
emits one JSON array of answers preserving exact object key order:

1. **`ir_convergence`**: `ir_convergence_service_graph` verifies programmatic
   schema compilation converges on identical `decl-ir/v1` semantics, evaluation,
   and validation diagnostics as `tests/ir/service_graph.decl`;
   `ir_convergence_all_20_expr_kinds` exercises all 20 `IrExpr` node kinds
   across Tiers 0–2 and verifies compilation and evaluation.
2. **`auto_vs_core_parity`**: `auto_vs_core_structural_parity` validates a pure
   structural schema (`isPureStructural: true`) across valid and invalid inputs
   (missing required, unknown extra property, pattern mismatch, int range,
   array bounds, `E6004` malformed JSON, bounded-int range overflow) and checks
   byte-identical results between `'auto'` and `'core'` engine modes.
3. **`boundary_precision`**: `boundary_three_state_and_precision` checks 3-state
   absence (`Optional` omitted vs `Nullable` `null` vs `Default` literal &
   `Expr`), lossless `BigInt` (`9007199254740993`), §10.2 lexical `int`/`float`
   interchange rules (`6.0` rejected for `int`, `6` admitted for `float`),
   `Quantity` unit normalization and `E4073` dimension errors, and
   `@doc`/`@deprecated` metadata.
4. **`service_graph_validation`**: `service_graph_validation` exercises the
   canonical Service Graph model with forward-declared `$referrers` warnings
   (`W6001`), `resolveRef`, dangling ref (`E6002`), wrong-target-type ref
   (`E4001`), `E4005` derived mismatch, `E4006` hidden supplied, `failOnWarn`,
   `Assert`, `When`, `derived`, and `hidden` members.
5. **`json_schema_interop`**: `json_schema_roundtrip_and_losses` tests Draft
   2020-12 export (`input` vs `output` boundary), sorted `SchemaLoss[]`,
   `bigintJson: 'string-pattern'`, `lossPolicy: 'strict'`, `lossPolicy: 'embed'`
   exact normalized `decl-ir/v1` round-trip, and `exportHybridBundle`;
   `json_schema_foreign_import` checks lossless structural import plus
   `non_portable_regex` (`E4119`) and `unsupported_combinator` handling.
6. **`dependency_graphs`**: `dependency_graphs_static_and_runtime` verifies
   static `dependencies()`, `depsOf()`, `dependentsOf()` (including
   forward-declared `Link.target` -> `Service` reverse edges), and runtime
   `traceDependenciesJson()` (`instances`, `refs`, `outboundRefs`,
   `inboundRefs`, `constraints` with `passed`/`failed`/`skipped`, `forward`,
   `reverse`, and transitive closures).
7. **`moltar_modes`**: `moltar_nested_validation_modes` exercises the five
   `moltar`-aligned nested union validation modes (`assert_loose`,
   `assert_strict`, `parse_open` preserving extra fields per §3.10,
   `parse_strict`, and `invalid_strict`) across TS, Rust, and Python.

The drivers, one per language, each compared with `expected.json` by
its suite:

| Language | Driver | Suite |
|---|---|---|
| TypeScript | `decl-ts/scripts/schema-corpus.ts` | `decl-ts/tests/schema_test.ts` |
| Rust | `decl-rs/examples/schema_corpus.rs` | `decl-rs/tests/schema_test.rs` |
| Python | `decl-py/scripts/schema_corpus.py` | `decl-py/tests/schema_test.py` |
