"""The IR corpus (tests/ir/cases.json) through the Python Stage 1 semantic core
API (`decl.core`): every case run from the repository root, the answers printed
as one JSON array in exact key order — what tests/parity/differential.py diffs
and what decl-py/tests/ir_test.py compares with tests/ir/expected.json.

    decl-py/.venv/bin/python decl-py/scripts/ir_corpus.py
"""

from __future__ import annotations

import json
import os
import sys
from pathlib import Path
from typing import Any, cast

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "decl-py/src"))

from decl.core import (
    ModelBuilder,
    compile_model,
    core_input_json,
    core_input_value,
    core_value_to_json,
    cv,
    d,
    define_model,
    e,
    m,
    parse_ir,
    serialize_ir,
    source_to_ir,
    strip_ir_origins,
    t,
    universe_to_ir,
)


def _sem_tuples(diags: list[dict[str, Any]]) -> list[tuple[Any, ...]]:
    return [
        (diag.get("code"), diag.get("id"), diag["severity"], diag["message"], diag["path"])
        for diag in diags
    ]


def build_service_graph_ir() -> dict[str, Any]:
    """Construct the Service Graph IrEnvelope programmatically without parsing."""

    def build(mb: ModelBuilder) -> None:
        mb.type("Port", t.range(t.b_int(1), t.b_int(65535)), exported=True)
        mb.diagnostic(
            "self_link",
            [d.typed_param("host", t.string())],
            "error",
            ["self link on ", e.name("host")],
            exported=True,
        )
        mb.type(
            "Service",
            t.record(
                [
                    m.required("host", t.string()),
                    m.defaulted("port", t.named("Port"), e.int(8080)),
                    m.defaulted("replicas", t.range(t.b_int(1), t.b_int(64)), e.int(2)),
                    m.defaulted("weight", t.float(), e.float(1.0)),
                    m.derived("endpoint", e.template([e.name("host"), ":", e.name("port")])),
                    m.derived(
                        "inbound_count",
                        e.call(
                            e.member(e.member(e.name("std"), "array"), "count"),
                            [e.referrers("Link", "target")],
                        ),
                    ),
                    m.assert_(
                        "scaled",
                        e.bin("<=", e.name("replicas"), e.int(16)),
                        m.inline("warn", ["replica count ", e.name("replicas"), " exceeds 16"]),
                    ),
                ]
            ),
            exported=True,
        )
        mb.type(
            "Link",
            t.record(
                [
                    m.required("source", t.ref(t.named("Service"))),
                    m.required("target", t.ref(t.named("Service"))),
                    m.assert_(
                        "different_services",
                        e.bin("!=", e.name("source"), e.name("target")),
                        m.ref_tail("self_link", [e.member(e.name("source"), "host")]),
                    ),
                ]
            ),
            exported=True,
        )
        mb.type(
            "Topology",
            t.record(
                [
                    m.required("services", t.array(t.named("Service"))),
                    m.required("links", t.array(t.named("Link"))),
                    m.defaulted("big_id", t.int(), e.int(9007199254740993)),
                    m.defaulted("ratio", t.float(), e.float(6.0)),
                ]
            ),
            exported=True,
        )
        mb.input(
            "topology",
            t.named("Topology"),
            fallback=e.obj(
                [
                    e.kv(
                        "services",
                        e.arr(
                            [
                                e.obj(
                                    [
                                        e.kv("host", e.str("api.internal")),
                                        e.kv("port", e.int(8080)),
                                        e.kv("replicas", e.int(2)),
                                    ]
                                ),
                                e.obj(
                                    [
                                        e.kv("host", e.str("db.internal")),
                                        e.kv("port", e.int(5432)),
                                        e.kv("replicas", e.int(1)),
                                    ]
                                ),
                            ]
                        ),
                    ),
                    e.kv(
                        "links",
                        e.arr(
                            [
                                e.obj(
                                    [
                                        e.kv("source", e.index(e.name("services"), e.int(0))),
                                        e.kv("target", e.index(e.name("services"), e.int(1))),
                                    ]
                                )
                            ]
                        ),
                    ),
                ]
            ),
            exported=True,
        )
        mb.type(
            "Summary",
            t.record(
                [
                    m.required("endpoints", t.array(t.string())),
                    m.required("inbound", t.array(t.int())),
                    m.required("weights", t.array(t.float())),
                    m.required("big_id", t.int()),
                    m.required("ratio", t.float()),
                ]
            ),
            exported=True,
        )
        mb.output(
            "demo",
            t.named("Summary"),
            e.obj(
                [
                    e.kv(
                        "endpoints",
                        e.comp(
                            e.member(e.name("s"), "endpoint"),
                            [e.clause("s", e.member(e.name("topology"), "services"))],
                        ),
                    ),
                    e.kv(
                        "inbound",
                        e.comp(
                            e.member(e.name("s"), "inbound_count"),
                            [e.clause("s", e.member(e.name("topology"), "services"))],
                        ),
                    ),
                    e.kv(
                        "weights",
                        e.comp(
                            e.member(e.name("s"), "weight"),
                            [e.clause("s", e.member(e.name("topology"), "services"))],
                        ),
                    ),
                    e.kv("big_id", e.member(e.name("topology"), "big_id")),
                    e.kv("ratio", e.member(e.name("topology"), "ratio")),
                ]
            ),
            exported=True,
        )

    return define_model("tests/ir/service_graph.decl", build)


def _run_case_raw(case: dict[str, Any]) -> dict[str, Any]:
    name = case["name"]
    op = case["op"]
    if op == "ir_roundtrip":
        src_path = case["source"]
        src_res = source_to_ir(Path(src_path).read_text(encoding="utf-8"), src_path)
        env = src_res["envelope"]
        if not src_res["ok"] or env is None:
            return {
                "name": name,
                "ok": False,
                "portable": False,
                "roundtrip_idempotent": False,
                "builder_ir_matches": False,
            }
        wire = serialize_ir(env)
        reparsed = parse_ir(wire, src_path)
        roundtrip_idempotent = (
            reparsed["ok"]
            and reparsed["envelope"] is not None
            and serialize_ir(reparsed["envelope"]) == wire
        )
        stripped_wire = serialize_ir(strip_ir_origins(env))
        builder_wire = serialize_ir(build_service_graph_ir())
        builder_ir_matches = stripped_wire == builder_wire
        return {
            "name": name,
            "ok": src_res["ok"] and roundtrip_idempotent and builder_ir_matches,
            "portable": len(env["extensions"]) == 0,
            "roundtrip_idempotent": roundtrip_idempotent,
            "builder_ir_matches": builder_ir_matches,
        }
    if op == "eval_default":
        src_path = case["source"]
        src_res = source_to_ir(Path(src_path).read_text(encoding="utf-8"), src_path)
        src_comp = compile_model(src_res["envelope"])
        bld_comp = compile_model(build_service_graph_ir())
        if not src_comp["ok"] or not bld_comp["ok"]:
            return {
                "name": name,
                "ok": False,
                "portable": False,
                "builder_matches": False,
                "demo_json": "",
            }
        src_ev = src_comp["model"].evaluate()
        bld_ev = bld_comp["model"].evaluate()
        s_demo = src_ev["outputs_json"].get("demo", "")
        b_demo = bld_ev["outputs_json"].get("demo", "")
        builder_matches = src_ev["ok"] and bld_ev["ok"] and s_demo == b_demo
        return {
            "name": name,
            "ok": src_ev["ok"] and builder_matches,
            "portable": src_ev["portable"],
            "builder_matches": builder_matches,
            "demo_json": s_demo,
        }
    if op == "validate_bound":
        src_path = case["source"]
        src_res = source_to_ir(Path(src_path).read_text(encoding="utf-8"), src_path)
        src_comp = compile_model(src_res["envelope"])
        bld_comp = compile_model(build_service_graph_ir())
        inputs = {"topology": core_input_json(case["input_json"])}
        src_val = src_comp["model"].validate(inputs)
        bld_val = bld_comp["model"].validate(inputs)
        builder_diags_match = src_val["ok"] == bld_val["ok"] and _sem_tuples(
            src_val["diagnostics"]
        ) == _sem_tuples(bld_val["diagnostics"])
        return {
            "name": name,
            "ok": src_val["ok"],
            "portable": src_val["portable"],
            "builder_diags_match": builder_diags_match,
            "diagnostics": src_val["diagnostics"],
        }
    if op == "lossless_value_input":
        src_path = case["source"]
        src_res = source_to_ir(Path(src_path).read_text(encoding="utf-8"), src_path)
        comp = compile_model(src_res["envelope"])
        val_input = core_input_value(
            cv.obj(
                [
                    (
                        "services",
                        cv.arr(
                            [
                                cv.obj(
                                    [
                                        ("host", cv.str("api.internal")),
                                        ("port", cv.int(8080)),
                                        ("replicas", cv.int(2)),
                                        ("weight", cv.float(6.0)),
                                    ]
                                )
                            ]
                        ),
                    ),
                    ("links", cv.arr([])),
                    ("big_id", cv.int(9007199254740993)),
                    ("ratio", cv.float(6.0)),
                ]
            )
        )
        ev = comp["model"].evaluate(inputs={"topology": val_input})
        demo_val = ev["outputs_value"].get("demo")
        val_json = core_value_to_json(demo_val) if demo_val is not None else ""
        demo_json = ev["outputs_json"].get("demo", "")
        matches_outputs_json = ev["ok"] and val_json == demo_json
        return {
            "name": name,
            "ok": ev["ok"] and matches_outputs_json,
            "portable": ev["portable"],
            "matches_outputs_json": matches_outputs_json,
            "demo_json": demo_json,
        }
    if op == "programmatic_no_e4052":

        def build_no_e4052(mb: ModelBuilder) -> None:
            mb.input("flag", t.nullable(t.bool()), fallback=e.null(), exported=True)
            mb.input("gate", t.bool(), fallback=e.bool(True), exported=True)
            mb.output(
                "allowed",
                t.bool(),
                e.bin("&&", e.bin("??", e.name("flag"), e.bool(True)), e.name("gate")),
                exported=True,
            )

        env = define_model("<mem>", build_no_e4052)
        comp = compile_model(env)
        model = comp["model"]
        def_ev = model.evaluate()
        ovr_ev = model.evaluate(inputs={"flag": core_input_json("false")})
        return {
            "name": name,
            "ok": def_ev["ok"] and ovr_ev["ok"],
            "portable": comp["portable"],
            "compile_diagnostics": comp["diagnostics"],
            "default_allowed_json": def_ev["outputs_json"].get("allowed", ""),
            "override_allowed_json": ovr_ev["outputs_json"].get("allowed", ""),
        }
    if op == "universe_ir":
        u_res = universe_to_ir(case["entry"])
        stripped = strip_ir_origins(u_res["envelope"])
        wire = serialize_ir(stripped)
        reparsed = parse_ir(wire, stripped["entry"])
        roundtrip_idempotent = (
            reparsed["ok"]
            and reparsed["envelope"] is not None
            and serialize_ir(reparsed["envelope"]) == wire
        )
        comp = compile_model(reparsed["envelope"])
        ev = comp["model"].evaluate(outputs=case.get("outputs"))
        return {
            "name": name,
            "ok": comp["ok"] and ev["ok"] and roundtrip_idempotent,
            "portable": ev["portable"],
            "entry": stripped["entry"],
            "module_ids": [mod["id"] for mod in stripped["modules"]],
            "roundtrip_idempotent": roundtrip_idempotent,
            "prod_json": ev["outputs_json"].get("prod", ""),
        }
    if op == "inspect":
        src_path = case["source"]
        src_res = source_to_ir(Path(src_path).read_text(encoding="utf-8"), src_path)
        comp = compile_model(src_res["envelope"])
        return {
            "name": name,
            "ok": comp["ok"],
            "summary": comp["model"].inspect(),
        }
    if op == "parse_ir_raw":
        res = parse_ir(case["raw"], case["file"])
        return {
            "name": name,
            "ok": res["ok"],
            "diagnostics": res["diagnostics"],
        }
    if op == "compile_raw":
        parsed = parse_ir(case["raw"], case["file"])
        denied = compile_model(parsed["envelope"])
        permitted = compile_model(parsed["envelope"], allow_extensions=["host.db"])
        return {
            "name": name,
            "ok": denied["ok"],
            "portable": denied["portable"],
            "permitted_ok": permitted["ok"],
            "permitted_portable": permitted["portable"],
            "diagnostics": denied["diagnostics"],
        }
    raise ValueError(f"unknown IR corpus op: {op} ({name})")


def run_case(case: dict[str, Any]) -> dict[str, Any]:
    answer = _run_case_raw(case)
    text = json.dumps(answer, ensure_ascii=False).replace(json.dumps(str(ROOT))[1:-1], "<root>")
    return cast(dict[str, Any], json.loads(text))


def run_all() -> list[dict[str, Any]]:
    os.chdir(ROOT)
    cases = json.loads((ROOT / "tests/ir/cases.json").read_text(encoding="utf-8"))
    return [run_case(c) for c in cases]


if __name__ == "__main__":
    print(json.dumps(run_all(), indent=2, ensure_ascii=False))
