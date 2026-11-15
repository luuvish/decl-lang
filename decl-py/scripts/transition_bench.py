"""Stage 3 state transition benchmark driver (same workloads as TypeScript and Rust drivers)."""

from __future__ import annotations

import importlib
import json
import os
import statistics
import sys
import time
from collections.abc import Callable
from pathlib import Path
from typing import Any

repo = Path(os.environ.get("DECL_BENCH_REPO", ".")).resolve()
sys.path.insert(0, str(repo / "decl-py/src"))

core = importlib.import_module("decl.core")
Assert = core.Assert
SchemaExpr = core.SchemaExpr
Transition = core.Transition
Type = core.Type
ctx = core.ctx
std = core.std
tpl = core.tpl

assert "decl.parse" not in sys.modules
assert "decl._tree_sitter" not in sys.modules
assert "tree_sitter" not in sys.modules


def build_bench_transition_contract() -> Any:
    """Build the BenchTopologyTransitions contract via the zero-parser DSL."""
    port = Type.Integer(minimum=1, maximum=65535, name="Port")
    link_ref = Type.RefType("Link")

    service = Type.Object(
        {
            "id": Type.String(),
            "host": Type.String(),
            "port": port,
            "replicas": Type.Default(Type.Integer(minimum=1), 1),
            "revision": Type.Default(Type.Integer(minimum=1), 1),
        },
        lambda s: {
            "derived": {
                "endpoint": (Type.String(), tpl(s.host, ":", s.port)),
                "inbound_count": (
                    Type.Integer(),
                    std.array.count(ctx.referrers(link_ref, "target")),
                ),
            }
        },
        name="Service",
    )
    link = Type.Object(
        {
            "id": Type.String(),
            "source": Type.Ref(service),
            "target": Type.Ref(service),
        },
        name="Link",
    )
    topology = Type.Object(
        {
            "services": Type.Array(service),
            "links": Type.Array(link),
        },
        name="Topology",
    )
    scale_service_event = Type.Object(
        {
            "type": Type.Literal("scale_service"),
            "service_id": Type.String(),
            "replicas": Type.Integer(),
        },
        name="ScaleServiceEvent",
    )
    rebalance_event = Type.Object(
        {
            "type": Type.Literal("rebalance"),
            "targets": Type.Array(Type.String()),
        },
        name="RebalanceEvent",
    )
    topology_event = Type.Union(
        [scale_service_event, rebalance_event],
        name="TopologyEvent",
    )

    return Transition.define(
        name="BenchTopologyTransitions",
        state=topology,
        event=topology_event,
        types={
            "Port": port,
            "Service": service,
            "Link": link,
            "Topology": topology,
            "ScaleServiceEvent": scale_service_event,
            "RebalanceEvent": rebalance_event,
            "TopologyEvent": topology_event,
        },
        identities=[
            Transition.identity(service, ["id"], scope="universe"),
            Transition.identity(link, ["id"], scope="universe"),
        ],
        entity_invariants=[
            Transition.immutable(service, ["id"], name="stable_service_id"),
            Transition.immutable(link, ["source", "target"], name="stable_link_endpoints"),
            Transition.monotonic(
                service, "revision", "non_decreasing", name="revision_non_decreasing"
            ),
            Transition.on_matched(
                service,
                lambda c: [
                    Assert(
                        "replica_jump_limit",
                        c.after_entity.replicas.le(c.before_entity.replicas.add(8)),
                    )
                ],
                name="bounded_replica_delta",
            ),
        ],
        state_invariants=[
            lambda c: Assert("non_empty_services", std.array.count(c.after.services).ge(1))
        ],
        transitions={
            "scale_service": Transition.fn(
                tag_field="type",
                tag_value="scale_service",
                event=scale_service_event,
                preconditions=lambda c: [
                    Assert("service_exists", c.event.service_id.in_(c.before_entities.Service)),
                    Assert("positive_replicas", c.event.replicas.ge(1)),
                ],
                compute=lambda c: c.before.with_(
                    {
                        "services": c.before.services.select(
                            lambda s: SchemaExpr.if_(
                                s.prop("id").eq(c.event.service_id),
                                s.with_(
                                    {
                                        "replicas": c.event.replicas,
                                        "revision": s.prop("revision").add(1),
                                    }
                                ),
                                s,
                            ),
                            as_="s",
                        )
                    }
                ),
            ),
            "rebalance": Transition.relation(
                tag_field="type",
                tag_value="rebalance",
                event=rebalance_event,
                preconditions=lambda c: [
                    Assert("two_targets", std.array.count(c.event.targets).eq(2))
                ],
                frame={
                    "default": "preserve_unmentioned",
                    "mutable_entities": [
                        {
                            "type": service,
                            "keys_expr": lambda c: c.event.targets,
                            "fields": ["replicas", "revision"],
                        }
                    ],
                    "forbid_add": [service, link],
                    "forbid_remove": [service, link],
                },
                postconditions=lambda c: [
                    Assert(
                        "conserve_total_replicas",
                        std.array.sum(
                            c.after.services.select(lambda s: s.prop("replicas"), as_="s")
                        ).eq(
                            std.array.sum(
                                c.before.services.select(lambda s: s.prop("replicas"), as_="s")
                            )
                        ),
                    )
                ],
            ),
        },
    )


def make_base_state(size: int) -> dict[str, Any]:
    services = [
        {
            "id": f"svc-{i}",
            "host": f"10.0.{i // 250}.{(i % 250) + 1}",
            "port": 8000 + (i % 1000),
            "replicas": 500 + (i % 3),
            "revision": 1,
        }
        for i in range(size)
    ]
    links = [
        {
            "id": f"lnk-{i}",
            "source": f"$.services[{i}]",
            "target": f"$.services[{(i + 1) % size}]",
        }
        for i in range(size)
    ]
    return {"services": services, "links": links}


def clone_state(state: dict[str, Any]) -> dict[str, Any]:
    return {
        "services": [dict(s) for s in state["services"]],
        "links": [dict(lnk) for lnk in state["links"]],
    }


def make_reordered_state(base: dict[str, Any], idx_a: int, idx_b: int) -> dict[str, Any]:
    nxt = clone_state(base)
    nxt["services"][idx_a], nxt["services"][idx_b] = (
        nxt["services"][idx_b],
        nxt["services"][idx_a],
    )
    path_a = f"$.services[{idx_a}]"
    path_b = f"$.services[{idx_b}]"

    def swap_ref(p: str) -> str:
        if p == path_a:
            return path_b
        if p == path_b:
            return path_a
        return p

    nxt["links"] = [
        {
            "id": lnk["id"],
            "source": swap_ref(lnk["source"]),
            "target": swap_ref(lnk["target"]),
        }
        for lnk in nxt["links"]
    ]
    return nxt


def measure(
    suite: str,
    mode: str,
    size: int,
    ops: int,
    warmups: int,
    samples: int,
    fn: Callable[[int], None],
) -> dict[str, Any]:
    times: list[float] = []
    for i in range(warmups + samples):
        start = time.perf_counter()
        fn(i)
        elapsed = (time.perf_counter() - start) * 1000.0
        if i >= warmups:
            times.append(elapsed)
    median_ms = statistics.median(times)
    return {
        "suite": suite,
        "mode": mode,
        "size": size,
        "ops": ops,
        "samples_ms": times,
        "median_ms": median_ms,
        "per_op_us": (median_ms * 1000.0) / ops,
        "ops_per_sec": (ops * 1000.0) / median_ms,
    }


def bench_size(
    size: int,
    steps: int,
    warmups: int,
    samples: int,
    *,
    include_compile_reuse: bool,
) -> list[dict[str, Any]]:
    total_iters = warmups + samples
    rows: list[dict[str, Any]] = []
    base = make_base_state(size)
    base_copy = clone_state(base)

    reordered_by_iter: list[list[dict[str, Any]]] = []
    scale_by_iter: list[list[dict[str, Any]]] = []
    rebalance_by_iter: list[list[tuple[dict[str, Any], dict[str, Any]]]] = []
    merge_by_iter: list[tuple[dict[str, Any], dict[str, Any]]] = []

    for it in range(total_iters):
        reord_row: list[dict[str, Any]] = []
        scale_row: list[dict[str, Any]] = []
        reb_row: list[tuple[dict[str, Any], dict[str, Any]]] = []
        offset = (it // 2) + 1
        for k in range(steps):
            a_reord = (it * steps + k) % size
            b_reord = (a_reord + offset + k) % size
            b_safe = (a_reord + 1) % size if b_reord == a_reord else b_reord
            reord_row.append(make_reordered_state(base, a_reord, b_safe))

            svc_idx = (k * 7) % size
            scale_row.append(
                {
                    "type": "scale_service",
                    "service_id": f"svc-{svc_idx}",
                    "replicas": 100 + it * steps + k,
                }
            )

            a = ((it // 8) * 11 + k * 5) % size
            b = (a + 1) % size
            delta = 1 + (it % 8)
            cand = clone_state(base)
            cand["services"][a]["replicas"] += delta
            cand["services"][a]["revision"] += 1
            cand["services"][b]["replicas"] -= delta
            cand["services"][b]["revision"] += 1
            reb_row.append(({"type": "rebalance", "targets": [f"svc-{a}", f"svc-{b}"]}, cand))

        reordered_by_iter.append(reord_row)
        scale_by_iter.append(scale_row)
        rebalance_by_iter.append(reb_row)

        m_delta = 1 + (it % 8)
        left_idx = it % 10
        right_idx = size - 1 - (it % 10)
        left = clone_state(base)
        left["services"][left_idx]["replicas"] += m_delta
        left["services"][left_idx]["revision"] += 1
        right = clone_state(base)
        right["services"][right_idx]["replicas"] += m_delta
        right["services"][right_idx]["revision"] += 1
        merge_by_iter.append((left, right))

    eq_contract = build_bench_transition_contract()
    eq_stutter_inc = eq_contract.check_invariants(base, base_copy, incremental=True)
    eq_stutter_full = eq_contract.check_invariants(base, base_copy, incremental=False)
    assert eq_stutter_inc["ok"] is True
    assert eq_stutter_inc["stuttering"] is True
    assert eq_stutter_inc["after_hash"] == eq_stutter_full["after_hash"]

    eq_reord_inc = eq_contract.check_invariants(base, reordered_by_iter[0][0], incremental=True)
    eq_reord_full = eq_contract.check_invariants(base, reordered_by_iter[0][0], incremental=False)
    assert eq_reord_inc["ok"] is True
    assert eq_reord_inc["stuttering"] is False
    assert len(eq_reord_inc["diff"]["by_type"]["Service"]["moved"]) == 2
    assert len(eq_reord_inc["diff"]["by_type"]["Service"]["modified"]) == 0
    assert len(eq_reord_inc["diff"]["by_type"]["Link"]["modified"]) == 0
    assert eq_reord_inc["after_hash"] == eq_reord_full["after_hash"]

    for k in range(steps):
        ap_inc = eq_contract.apply(base, scale_by_iter[0][k], incremental=True)
        ap_full = eq_contract.apply(base, scale_by_iter[0][k], incremental=False)
        assert ap_inc["ok"] is True and len(ap_inc["issues"]) == 0
        assert ap_inc["after_hash"] == ap_full["after_hash"]

    tr_inc = eq_contract.simulate_trace(base, scale_by_iter[0], incremental=True)
    tr_full = eq_contract.simulate_trace(base, scale_by_iter[0], incremental=False)
    assert tr_inc["ok"] is True and len(tr_inc["steps"]) == steps
    assert tr_inc["hashes"][-1] == tr_full["hashes"][-1]

    c_stutter_inc = build_bench_transition_contract()

    def run_stutter_inc(_it: int) -> None:
        for _ in range(steps):
            r = c_stutter_inc.check_invariants(base, base_copy, incremental=True)
            assert r["ok"] is True and r["stuttering"] is True

    rows.append(
        measure(
            "topology_incremental",
            "stutter_check_inc",
            size,
            steps,
            warmups,
            samples,
            run_stutter_inc,
        )
    )

    c_stutter_full = build_bench_transition_contract()

    def run_stutter_full(_it: int) -> None:
        for _ in range(steps):
            r = c_stutter_full.check_invariants(base, base_copy, incremental=False)
            assert r["ok"] is True and r["stuttering"] is True

    rows.append(
        measure(
            "topology_incremental",
            "stutter_check_full",
            size,
            steps,
            warmups,
            samples,
            run_stutter_full,
        )
    )

    c_reord_inc = build_bench_transition_contract()

    def run_reord_inc(it: int) -> None:
        for k in range(steps):
            r = c_reord_inc.check_invariants(base, reordered_by_iter[it][k], incremental=True)
            assert r["ok"] is True
            assert len(r["diff"]["by_type"]["Service"]["modified"]) == 0

    rows.append(
        measure(
            "topology_incremental",
            "reorder_invariant_inc",
            size,
            steps,
            warmups,
            samples,
            run_reord_inc,
        )
    )

    c_reord_full = build_bench_transition_contract()

    def run_reord_full(it: int) -> None:
        for k in range(steps):
            r = c_reord_full.check_invariants(base, reordered_by_iter[it][k], incremental=False)
            assert r["ok"] is True
            assert len(r["diff"]["by_type"]["Service"]["modified"]) == 0

    rows.append(
        measure(
            "topology_incremental",
            "reorder_invariant_full",
            size,
            steps,
            warmups,
            samples,
            run_reord_full,
        )
    )

    c_apply_inc = build_bench_transition_contract()

    def run_apply_inc(it: int) -> None:
        for k in range(steps):
            r = c_apply_inc.apply(base, scale_by_iter[it][k], incremental=True)
            assert r["ok"] is True and len(r["issues"]) == 0

    rows.append(
        measure(
            "topology_incremental",
            "single_apply_inc",
            size,
            steps,
            warmups,
            samples,
            run_apply_inc,
        )
    )

    c_apply_full = build_bench_transition_contract()

    def run_apply_full(it: int) -> None:
        for k in range(steps):
            r = c_apply_full.apply(base, scale_by_iter[it][k], incremental=False)
            assert r["ok"] is True and len(r["issues"]) == 0

    rows.append(
        measure(
            "topology_incremental",
            "single_apply_full",
            size,
            steps,
            warmups,
            samples,
            run_apply_full,
        )
    )

    c_trace_inc = build_bench_transition_contract()

    def run_trace_inc(it: int) -> None:
        r = c_trace_inc.simulate_trace(base, scale_by_iter[it], incremental=True)
        assert r["ok"] is True and len(r["steps"]) == steps

    rows.append(
        measure(
            "topology_incremental",
            "trace_simulate_inc",
            size,
            steps,
            warmups,
            samples,
            run_trace_inc,
        )
    )

    c_trace_full = build_bench_transition_contract()

    def run_trace_full(it: int) -> None:
        r = c_trace_full.simulate_trace(base, scale_by_iter[it], incremental=False)
        assert r["ok"] is True and len(r["steps"]) == steps

    rows.append(
        measure(
            "topology_incremental",
            "trace_simulate_full",
            size,
            steps,
            warmups,
            samples,
            run_trace_full,
        )
    )

    c_rel_check = build_bench_transition_contract()

    def run_rel_check(it: int) -> None:
        for k in range(steps):
            ev, cand = rebalance_by_iter[it][k]
            r = c_rel_check.check(base, ev, cand, incremental=True)
            assert r["ok"] is True and len(r["issues"]) == 0

    rows.append(
        measure(
            "topology_incremental",
            "relation_frame_check",
            size,
            steps,
            warmups,
            samples,
            run_rel_check,
        )
    )

    c_merge = build_bench_transition_contract()

    def run_merge(it: int) -> None:
        left, right = merge_by_iter[it]
        r = c_merge.check_concurrent_merge(
            base,
            left,
            right,
            policy="disjoint_entity_merge",
            incremental=True,
        )
        assert r["ok"] is True and len(r["conflicts"]) == 0

    rows.append(
        measure(
            "topology_incremental",
            "concurrent_merge_disjoint",
            size,
            1,
            warmups,
            samples,
            run_merge,
        )
    )

    if include_compile_reuse:
        c_cached = build_bench_transition_contract()

        def run_cached(it: int) -> None:
            for k in range(steps):
                r = c_cached.apply(base, scale_by_iter[it][k], incremental=True)
                assert r["ok"] is True and len(r["issues"]) == 0

        rows.append(
            measure(
                "compile_reuse",
                "cached_transition",
                size,
                steps,
                warmups,
                samples,
                run_cached,
            )
        )

        def run_uncached(it: int) -> None:
            for k in range(steps):
                fresh = build_bench_transition_contract()
                r = fresh.apply(base, scale_by_iter[it][k], incremental=True)
                assert r["ok"] is True and len(r["issues"]) == 0

        rows.append(
            measure(
                "compile_reuse",
                "uncached_transition",
                size,
                steps,
                warmups,
                samples,
                run_uncached,
            )
        )

    return rows


def main() -> None:
    cfg_arg = sys.argv[1] if len(sys.argv) > 1 else str(repo / "tests/benchmarks/transition.json")
    config = json.loads(Path(cfg_arg).read_text(encoding="utf-8"))
    steps: int = config["steps"]
    warmups: int = config["warmups"]
    samples: int = config["samples"]

    rows: list[dict[str, Any]] = []
    for idx, size in enumerate(config["sizes"]):
        rows.extend(
            bench_size(
                size,
                steps,
                warmups,
                samples,
                include_compile_reuse=(idx == 0),
            )
        )

    assert "decl.parse" not in sys.modules
    assert "decl._tree_sitter" not in sys.modules
    assert "tree_sitter" not in sys.modules
    print(json.dumps(rows))


if __name__ == "__main__":
    main()
