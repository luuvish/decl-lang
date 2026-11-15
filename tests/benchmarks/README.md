# Session performance workload

For frozen fresh-process comparisons and an efficient promotion protocol, see
[Reproducible process comparisons](COMPARE.md). The Session drivers below time a
different boundary: one request inside an already initialized process.

Harness maintainers can run `python3 tests/benchmarks/compare_test.py -v` before
measurement; these isolated subprocess tests are separate from language parity.

`session.json` is an independently authored workload shared by three benchmark
drivers. Each Session binds its document and evaluates once before timing.
Two edits warm it; nine more yield a median at each size.

Every timed operation applies one field update, evaluates and validates the
Session, and serializes the scalar output. Parsing the edit expression and
Session bookkeeping are included. Process/parser startup and initial source
loading are excluded. Every sample's output and diagnostics are checked.

The `equal` case changes a positive supplied integer while its derived bucket
stays one. The other case alternates positive and negative inputs, changing the
bucket and final output. Both retain the rest of the document. Run from the
repository root, without other builds or benchmarks running:

```sh
node decl-ts/scripts/session-bench.ts
decl-py/.venv/bin/python decl-py/scripts/session_bench.py
cargo run --locked --release --example sbench
```

The drivers accept the JSON configuration path as their first argument. The
TypeScript and Python drivers accept `DECL_BENCH_REPO` to load another checkout;
the Rust driver must be compiled against that checkout. Use the same workload,
runtimes and sampling procedure for both revisions. Recompute counters from
older Session implementations may omit binding work, so compare elapsed time
and verified results instead of treating those counters as equivalent.

## Aggregate-observation diagnostic

`aggregate_control.json` and `aggregate_null.json` keep the same three-member
items, scalar sum, and unrelated record. Only the additional boolean output
changes: a constant `true`, or the unrelated record compared with null. Both
produce the same exported values for every benchmark edit. They isolate the
preparation caused by an aggregate observation outside the edited input.

The existing three drivers accept either file. Run each command separately,
then repeat with `aggregate_control.json`:

```sh
node decl-ts/scripts/session-bench.ts tests/benchmarks/aggregate_null.json
decl-py/.venv/bin/python decl-py/scripts/session_bench.py tests/benchmarks/aggregate_null.json
cargo run --locked --release --example sbench -- tests/benchmarks/aggregate_null.json
```

These cases use two warmups and five measured edits at each size. The drivers
check the scalar sum and runtime diagnostics; the separate diagnostic probe also
checks the boolean result and records prepared/executed query counts. See
[the performance record](../../docs/PERFORMANCE.md#3-aggregate-observations-have-two-independent-problems)
for the distinction between aggregate scope and repeated subtree traversal. Timings are diagnostic evidence,
not CI thresholds.

## Stage 2 schema validator workload

[validator.json](validator.json) defines two Stage 2 schema workloads across
batch sizes `N = 100` and `N = 1000` (with Service Graph capped at `min(N, 200)`
topologies per measured sample, two warmups and nine measured samples):

- `moltar_structural`: nested configuration with a discriminated union
  (`http`/`grpc`) exercising `assert_loose`, `assert_strict`, `parse_open_auto`,
  `parse_strict_auto`, `parse_strict_core`, and `invalid_strict_auto` (`auto`
  fast path vs `core` evaluator)
- `service_graph`: cyclic `Topology` (`services` map + `links` array) with
  `ref<T>`, forward-declared `$referrers` (`W6001` warning), `When`, and derived
  `url`, comparing `cached_compile` vs `uncached_compile` (`CompiledModel` reuse)

The per-language drivers verify accept/reject counts, warning counts, and derived
outputs on every measured iteration:

- TypeScript: `node decl-ts/scripts/validator-bench.ts`
- Python: `decl-py/.venv/bin/python decl-py/scripts/validator_bench.py`
- Rust (`CoreValue`): `cargo run --release --example vbench`
- Rust (`CoreValue` + `serde_json::Value`): `cargo run --release --features serde --example vbench`

## Stage 3 state transition workload

The config file [`transition.json`](transition.json) fixes the entity counts (`sizes: [50, 200]`),
operations per sample (`steps: 5`; `1` for `concurrent_merge_disjoint`), warmups (`2`), and timed
samples (`9`) for Stage 3 state transition verification across the compiled `transition-ir/v1`
runners:

- **Ledger incremental and relation cases** (`size` = `50` and `200`, `ops` = `5` except merge):
  - `stutter_check_inc` / `stutter_check_full` — metadata/stuttering touch over unchanged `Account` entities, comparing `incremental: true` entity invariant skip against full re-check
  - `single_apply_inc` / `single_apply_full` — single `transfer` transition executing precondition, `compute()`, frame policy, entity invariants, postconditions, and global invariants
  - `trace_simulate_inc` / `trace_simulate_full` — 5-step `simulateTrace` sequence verified step-by-step against canonical state hashes and `StateDiff`
  - `relation_frame_check` — relational transition (`kind: relation`, `adjust`) with strict `entities: [Account]`, `forbid_insert: [Account]`, `forbid_delete: [Account]` frame policy
  - `concurrent_merge_disjoint` (`ops = 1`) — identity-aware 3-way `checkConcurrentMerge` (`disjoint_entity_merge`) over disjoint entity updates
  - `serde_single_apply_inc` — Rust `serde_json::Value` (`IntoCoreValue`) boundary run (when built with `--features serde`)
- **Topology DAG reordering case** (`GraphState`, `size` = `50` and `200`, `ops` = `5`):
  - `reorder_invariant_inc` / `reorder_invariant_full` — moves one edge-adjacent `Node` without violating strictly increasing topological edge order, verifying incremental affected-entity invariant re-evaluation
- **Compile reuse** (`size = 50`, `ops = 5`):
  - `cached_transition` vs `uncached_transition` — amortizing `compileTransition` / `compile_transition` over repeated `apply` calls

Every timed iteration verifies `ok`, canonical `beforeHash`/`afterHash`, `stuttering`, `diff` counts,
merged hashes, and `incremental` vs full equivalence.

Commands:

- TypeScript: `node decl-ts/scripts/transition-bench.ts`
- Python: `decl-py/.venv/bin/python decl-py/scripts/transition_bench.py`
- Rust (`CoreValue`): `cargo run --release --example tbench`
- Rust (`CoreValue` + `serde_json::Value`): `cargo run --release --features serde --example tbench`
