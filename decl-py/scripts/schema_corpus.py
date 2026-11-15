"""The Stage 2 schema corpus (tests/schema/cases.json) through `decl.core`:
every case run from the repository root, printed as one JSON array matching
`tests/schema/expected.json` — driven by `decl-py/tests/schema_test.py` and
`tests/parity/differential.py`.

    decl-py/.venv/bin/python decl-py/scripts/schema_corpus.py
"""

from __future__ import annotations

import json
import math
import os
import sys
from collections.abc import Mapping
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "decl-py/src"))

from decl.core import (
    UNSET,
    Assert,
    CompiledSchema,
    Diagnostic,
    Expr,
    SchemaError,
    SchemaLossError,
    Type,
    TypeCompiler,
    When,
    compile_model,
    core_input_json,
    ctx,
    e,
    export_hybrid_bundle,
    from_json_schema,
    normalize_envelope,
    resolve_ref,
    serialize_ir,
    source_to_ir,
    std,
    to_json_schema,
    tpl,
)


def _normalize_value(v: Any) -> Any:
    """Normalize runtime values to match JS JSON serialization for parity."""
    if isinstance(v, bool):
        return v
    if isinstance(v, float):
        if math.isfinite(v) and v.is_integer() and abs(v) <= 9007199254740991:
            return int(v)
        return v
    if isinstance(v, int):
        return v
    if isinstance(v, list):
        return [_normalize_value(item) for item in v]
    if isinstance(v, Mapping):
        return {str(k): _normalize_value(val) for k, val in v.items() if val is not UNSET}
    return v


def _collect_expr_kinds(node: Any, out: set[str]) -> None:
    if isinstance(node, list):
        for item in node:
            _collect_expr_kinds(item, out)
        return
    if isinstance(node, Mapping):
        kind = node.get("e")
        if isinstance(kind, str):
            out.add(kind)
        for val in node.values():
            _collect_expr_kinds(val, out)


def _run_ir_convergence_service_graph(c: Mapping[str, Any]) -> dict[str, Any]:
    decl_path = str(c["source"])
    decl_src = Path(decl_path).read_text(encoding="utf-8")
    decl_ir = source_to_ir(decl_src, decl_path)
    assert decl_ir["ok"] is True
    decl_model_res = compile_model(decl_ir["envelope"])
    assert decl_model_res["ok"] is True
    decl_model = decl_model_res["model"]
    assert decl_model is not None

    port = Type.Integer(minimum=1, maximum=65535, name="Port")
    link_ref = Type.RefType("Link")
    high_replicas = Diagnostic(
        "high_replicas",
        [("replicas", Type.Integer())],
        severity="warn",
        message=lambda replicas: tpl("replica count ", replicas, " exceeds 16"),
    )
    self_link = Diagnostic(
        "self_link",
        [("host", Type.String())],
        severity="error",
        message=lambda host: tpl("self link on ", host),
    )
    service = Type.Object(
        {
            "host": Type.String(),
            "port": port,
            "replicas": Type.Default(Type.Integer(minimum=1), 1),
        },
        lambda s: {
            "derived": {
                "endpoint": (Type.String(), tpl(s.host, ":", s.port)),
                "inbound_count": (
                    Type.Integer(),
                    std.array.count(ctx.referrers(link_ref, "target")),
                ),
                "weight": (Type.Number(), std.float.of(s.replicas)),
            },
            "asserts": [
                Assert("scaled", s.replicas.le(16), diag=high_replicas(s.replicas)),
            ],
        },
        name="Service",
    )
    link = Type.Object(
        {
            "source": Type.Ref(service),
            "target": Type.Ref(service),
        },
        lambda s: {
            "asserts": [
                Assert(
                    "different_services",
                    s.source.ne(s.target),
                    diag=self_link(s.source.prop("host")),
                ),
            ],
        },
        name="Link",
    )
    topology = Type.Object(
        {
            "services": Type.Array(service),
            "links": Type.Array(link),
            "big_id": Type.Default(Type.BigInt(), 9007199254740993),
            "ratio": Type.Default(Type.Number(), 6.0),
        },
        name="Topology",
    )

    schema = TypeCompiler.compile(topology, diagnostics=[high_replicas, self_link])

    valid_json = (
        '{"services":[{"host":"edge.internal","port":8443,"replicas":4},'
        '{"host":"cache.internal","port":6379,"replicas":2}],'
        '"links":[{"source":"$.services[0]","target":"$.services[1]"}]}'
    )
    self_link_json = (
        '{"services":[{"host":"api.internal","port":8080,"replicas":2}],'
        '"links":[{"source":"$.services[0]","target":"$.services[0]"}]}'
    )
    warn_json = '{"services":[{"host":"api.internal","port":8080,"replicas":24}],"links":[]}'

    decl_valid = decl_model.validate({"topology": core_input_json(valid_json)})
    sch_valid = schema.safe_parse_json(valid_json)
    decl_self = decl_model.validate({"topology": core_input_json(self_link_json)})
    sch_self = schema.safe_parse_json(self_link_json)
    decl_warn = decl_model.validate({"topology": core_input_json(warn_json)})
    sch_warn = schema.safe_parse_json(warn_json)

    decl_self_sig = "|".join(f"{d.get('code')}:{d['message']}" for d in decl_self["diagnostics"])
    sch_self_sig = "|".join(f"{i.get('code')}:{i['message']}" for i in sch_self["issues"])
    decl_warn_sig = "|".join(
        f"{d.get('code')}:{d['severity']}:{d['message']}" for d in decl_warn["diagnostics"]
    )
    sch_warn_sig = "|".join(
        f"{i.get('code')}:{i['severity']}:{i['message']}" for i in sch_warn["issues"]
    )

    return {
        "name": c["name"],
        "ir_valid_diags": len(TypeCompiler.validate_ir(schema.to_ir())),
        "compile_diags": len(schema.model.check()),
        "valid_matches_decl": (
            decl_valid["ok"] == sch_valid["ok"]
            and len(sch_valid["issues"]) == len(decl_valid["diagnostics"])
        ),
        "self_link_matches_decl": (
            decl_self["ok"] == sch_self["ok"] and decl_self_sig == sch_self_sig
        ),
        "warn_matches_decl": (decl_warn["ok"] == sch_warn["ok"] and decl_warn_sig == sch_warn_sig),
        "self_link_issues": sch_self["issues"],
        "warn_issues": sch_warn["issues"],
    }


def _run_ir_convergence_all_20_expr_kinds(c: Mapping[str, Any]) -> dict[str, Any]:
    item = Type.Object({"name": Type.String(), "score": Type.Integer()}, name="Item")
    holder = Type.Object({"target": Type.Ref(item)}, name="Holder")
    holder_type = Type.RefType("Holder")

    def build_rules(s: Any) -> dict[str, Any]:
        tier2_spread_obj = Expr.from_ir(
            e.obj([e.obj_spread(e.name("item")), e.kv("extra", e.bool(True))])
        )
        tier2_spread_arr = Expr.from_ir(e.arr([e.arr_item(e.name("list"), spread=True), e.int(99)]))
        tier2_pattern = Expr.from_ir(
            e.bin("matches", e.member(e.name("item"), "name"), e.pattern("^[a-z]+$"))
        )
        tier2_quantity = Expr.from_ir(e.quantity(500, "ms"))
        return {
            "derived": {
                "d_lit": Expr.str("ok"),
                "d_qty": tier2_quantity,
                "d_tpl": tpl("name=", s.item.prop("name")),
                "d_ctx_path_len": std.string.length(ctx.path),
                "d_referrers_cnt": std.array.count(ctx.referrers(holder_type, "target")),
                "d_obj_spread": tier2_spread_obj,
                "d_arr_spread": tier2_spread_arr,
                "d_comp": s.list.select(
                    lambda x: x.mul(2),
                    where=lambda x: x.gt(0),
                    as_="it",
                ),
                "d_mapcomp": s.list.to_map(
                    lambda x: tpl("k_", x),
                    lambda x: x.add(1),
                    as_="m",
                ),
                "d_bin_un": s.item.prop("score").neg().add(10),
                "d_if": s.item.prop("score").gt(0).if_then_else("pos", "nonpos"),
                "d_lambda_call": std.array.all(s.list, lambda x: x.ge(0)),
                "d_member_safe": s.optItem.opt_prop("name").coalesce("absent"),
                "d_index": s.list.at(0),
                "d_with": s.item.with_({"score": s.item.prop("score").add(1)}),
                "d_pattern_match": tier2_pattern,
                "d_match": Expr.match(
                    s.tagVal,
                    [
                        Expr.arm(Type.String(), lambda sv: sv),
                        Expr.otherwise(lambda n: tpl("num=", n)),
                    ],
                ),
            },
            "asserts": [Assert("score_nonneg", s.item.prop("score").ge(0))],
        }

    all_exprs = Type.Object(
        {
            "item": item,
            "optItem": Type.Optional(item),
            "tagVal": Type.Union([Type.String(), Type.Integer()]),
            "list": Type.Array(Type.Integer()),
            "holder": holder_type,
        },
        build_rules,
        name="AllExprs",
    )

    schema = TypeCompiler.compile(all_exprs, types={"Holder": holder})
    kinds_set: set[str] = set()
    _collect_expr_kinds(schema.to_ir(), kinds_set)
    present_kinds = sorted(kinds_set)

    parsed = schema.safe_parse(
        {
            "item": {"name": "alpha", "score": 5},
            "tagVal": 7,
            "list": [1, 2],
            "holder": {"target": "$.item"},
        }
    )
    assert parsed["ok"] is True, json.dumps(_normalize_value(parsed))
    val = parsed["value"]

    return {
        "name": c["name"],
        "compile_diags": len(schema.model.check()),
        "kinds_count": len(present_kinds),
        "present_kinds": present_kinds,
        "eval_ok": parsed["ok"],
        "d_lit": val["d_lit"],
        "d_qty": val["d_qty"],
        "d_tpl": val["d_tpl"],
        "d_ctx_path_len": val["d_ctx_path_len"],
        "d_referrers_cnt": val["d_referrers_cnt"],
        "d_arr_spread": val["d_arr_spread"],
        "d_comp": val["d_comp"],
        "d_mapcomp": val["d_mapcomp"],
        "d_bin_un": val["d_bin_un"],
        "d_if": val["d_if"],
        "d_lambda_call": val["d_lambda_call"],
        "d_index": val["d_index"],
        "d_with": val["d_with"],
        "d_pattern_match": val["d_pattern_match"],
        "d_match": val["d_match"],
    }


def _run_auto_vs_core_parity(c: Mapping[str, Any]) -> dict[str, Any]:
    host_config = Type.Object(
        {
            "name": Type.String(pattern="^[a-z][a-z0-9-]{1,15}$"),
            "port": Type.Integer(minimum=1, maximum=65535),
            "tags": Type.Array(Type.String(), min_items=1, max_items=3),
            "labels": Type.Map(Type.String(), Type.String()),
            "mode": Type.Enum(["dev", "prod"]),
            "note": Type.Nullable(Type.String()),
            "alias": Type.Optional(Type.String()),
        },
        name="HostConfig",
    )
    compiled = TypeCompiler.compile(host_config)
    cases: list[tuple[str, str, Any]] = [
        (
            "valid",
            "obj",
            {
                "name": "api-01",
                "port": 8443,
                "tags": ["edge"],
                "labels": {"env": "prod"},
                "mode": "prod",
                "note": None,
            },
        ),
        (
            "missing_required",
            "obj",
            {
                "port": 8443,
                "tags": ["edge"],
                "labels": {},
                "mode": "dev",
                "note": "ok",
            },
        ),
        (
            "extra_field",
            "obj",
            {
                "name": "api-01",
                "port": 8443,
                "tags": ["edge"],
                "labels": {},
                "mode": "dev",
                "note": None,
                "unknown": 1,
            },
        ),
        (
            "pattern_and_range",
            "obj",
            {
                "name": "INVALID",
                "port": 70000,
                "tags": [],
                "labels": {},
                "mode": "staging",
                "note": 123,
            },
        ),
        ("malformed_json", "json", "{bad"),
        (
            "unsafe_int_json",
            "json",
            '{"name":"api-01","port":9007199254740993,"tags":["a"],"labels":{},"mode":"dev","note":null}',
        ),
    ]

    results: list[dict[str, Any]] = []
    for label, kind, payload in cases:
        if kind == "json":
            auto_res = compiled.safe_parse_json(payload, engine_mode="auto")
            core_res = compiled.safe_parse_json(payload, engine_mode="core")
        else:
            auto_res = compiled.safe_parse(payload, engine_mode="auto")
            core_res = compiled.safe_parse(payload, engine_mode="core")
        same = json.dumps(_normalize_value(auto_res)) == json.dumps(_normalize_value(core_res))
        results.append(
            {
                "label": label,
                "matches_core": same,
                "ok": auto_res["ok"],
                "issues": auto_res["issues"],
            }
        )

    return {
        "name": c["name"],
        "is_pure_structural": compiled.is_pure_structural,
        "all_match_core": all(r["matches_core"] for r in results),
        "results": results,
    }


def _run_boundary_precision(c: Mapping[str, Any]) -> dict[str, Any]:
    boundary = Type.Object(
        {
            "host": Type.String(description="Service hostname"),
            "opt": Type.Optional(Type.String()),
            "nullable": Type.Nullable(Type.String()),
            "dfltLit": Type.Default(Type.String(), "auto"),
            "dfltExpr": Type.Default(Type.String(), Expr.name("host")),
            "big": Type.BigInt(description="64-bit trace ID"),
            "intField": Type.Integer(),
            "ratio": Type.Number(),
            "timeout": Type.Quantity("Time", deprecated=True),
        },
        name="Boundary",
        description="Boundary precision schema",
    )
    compiled = TypeCompiler.compile(boundary)
    ok_json = (
        '{"host":"db.internal","nullable":null,"big":9007199254740993,'
        '"intField":42,"ratio":6,"timeout":{"value":1500,"unit":"ms"}}'
    )
    ok_parsed = compiled.parse_json(ok_json)
    has_opt_key = "opt" in ok_parsed

    float_lexeme_for_int_json = (
        '{"host":"db.internal","nullable":null,"big":9007199254740993,'
        '"intField":6.0,"ratio":1.5,"timeout":{"value":1,"unit":"s"}}'
    )
    float_for_int_res = compiled.safe_parse_json(float_lexeme_for_int_json)

    bad_unit_res = compiled.safe_parse(
        {
            "host": "db.internal",
            "nullable": "set",
            "big": 1,
            "intField": 1,
            "ratio": 1.5,
            "timeout": {"value": 5, "unit": "m"},
        }
    )

    js_export = to_json_schema(compiled)
    ir_str = serialize_ir(normalize_envelope(compiled.to_ir()))
    boundary_def = js_export["schema"]["$defs"]["Boundary"]

    return {
        "name": c["name"],
        "ok": True,
        "has_opt_key": has_opt_key,
        "nullable": ok_parsed["nullable"],
        "dflt_lit": ok_parsed["dfltLit"],
        "dflt_expr": ok_parsed["dfltExpr"],
        "big_str": str(ok_parsed["big"]),
        "ratio_from_int_lexeme": ok_parsed["ratio"],
        "timeout_normalized": ok_parsed["timeout"],
        "float_for_int_ok": float_for_int_res["ok"],
        "float_for_int_codes": [i["code"] for i in float_for_int_res["issues"]],
        "bad_unit_ok": bad_unit_res["ok"],
        "bad_unit_codes": [i["code"] for i in bad_unit_res["issues"]],
        "has_doc_annotation": '"Service hostname"' in ir_str,
        "has_deprecated_annotation": '"deprecated"' in ir_str,
        "json_schema_doc": boundary_def["description"],
        "json_schema_deprecated": boundary_def["properties"]["timeout"]["deprecated"],
    }


def _build_service_graph_schema() -> CompiledSchema[dict[str, Any]]:
    link_ref = Type.RefType("Link")
    unused_warn = Diagnostic(
        "unused_service",
        [("host", Type.String())],
        severity="warn",
        message=lambda host: tpl("service ", host, " has zero inbound links"),
    )
    service = Type.Object(
        {
            "host": Type.String(),
            "port": Type.Integer(minimum=1, maximum=65535),
            "tls": Type.Default(Type.Boolean(), False),
        },
        lambda s: {
            "derived": {
                "url": (
                    Type.String(),
                    s.tls.if_then_else(
                        tpl("https://", s.host, ":", s.port), tpl("http://", s.host, ":", s.port)
                    ),
                ),
            },
            "hidden": {
                "_slug": tpl(s.host, ":", s.port),
            },
            "asserts": [
                Assert(
                    "referenced",
                    std.array.count(ctx.referrers(link_ref, "target")).ge(1),
                    diag=unused_warn(s.host),
                ),
            ],
            "when": [
                When(
                    s.tls.eq(True),
                    [
                        Assert(
                            "tls_port",
                            s.port.ne(80),
                            message="TLS service must not listen on plaintext port 80",
                        ),
                    ],
                ),
            ],
        },
        name="Service",
    )
    link = Type.Object(
        {
            "source": Type.Ref(service),
            "target": Type.Ref(service),
        },
        lambda s: {
            "asserts": [
                Assert("no_self_loop", s.source.ne(s.target), message="self-loop disallowed"),
            ],
        },
        name="Link",
    )
    topology = Type.Object(
        {
            "services": Type.Map(Type.String(), service),
            "links": Type.Array(link),
        },
        name="Topology",
    )
    return TypeCompiler.compile(topology, diagnostics=[unused_warn])


def _run_service_graph_validation(c: Mapping[str, Any]) -> dict[str, Any]:
    compiled = _build_service_graph_schema()

    cycle_valid = compiled.safe_parse(
        {
            "services": {
                "api": {"host": "api.local", "port": 8443, "tls": True},
                "db": {"host": "db.local", "port": 5432},
            },
            "links": [
                {"source": '$.services["api"]', "target": '$.services["db"]'},
                {"source": '$.services["db"]', "target": '$.services["api"]'},
            ],
        }
    )
    unref_warn = compiled.safe_parse(
        {
            "services": {
                "api": {"host": "api.local", "port": 8080},
                "db": {"host": "db.local", "port": 5432},
            },
            "links": [{"source": '$.services["api"]', "target": '$.services["db"]'}],
        }
    )
    dangling_ref = compiled.safe_parse(
        {
            "services": {"api": {"host": "api.local", "port": 8080}},
            "links": [{"source": '$.services["api"]', "target": '$.services["missing"]'}],
        }
    )
    wrong_type_ref = compiled.safe_parse(
        {
            "services": {"api": {"host": "api.local", "port": 8080}},
            "links": [{"source": '$.services["api"]', "target": "$.links[0]"}],
        }
    )
    self_and_tls_err = compiled.safe_parse(
        {
            "services": {"api": {"host": "api.local", "port": 80, "tls": True}},
            "links": [{"source": '$.services["api"]', "target": '$.services["api"]'}],
        }
    )
    derived_mismatch = compiled.safe_parse(
        {
            "services": {"api": {"host": "api.local", "port": 8080, "url": "http://wrong:8080"}},
            "links": [{"source": '$.services["api"]', "target": '$.services["api"]'}],
        }
    )
    hidden_supplied = compiled.safe_parse(
        {
            "services": {"api": {"host": "api.local", "port": 8080, "_slug": "leak"}},
            "links": [],
        }
    )
    strict_std = compiled.with_standard_options(fail_on_warn=True)
    std_warn_blocked = strict_std["~standard"]["validate"](
        {
            "services": {
                "api": {"host": "api.local", "port": 8080},
                "db": {"host": "db.local", "port": 5432},
            },
            "links": [{"source": '$.services["api"]', "target": '$.services["db"]'}],
        }
    )

    resolved_host: str | None = None
    if cycle_valid["ok"]:
        target_ref = resolve_ref(cycle_valid["value"], cycle_valid["value"]["links"][0]["target"])
        if isinstance(target_ref, Mapping):
            resolved_host = target_ref.get("host")

    return {
        "name": c["name"],
        "cycle_ok": cycle_valid["ok"],
        "cycle_warnings": len(cycle_valid["warnings"]),
        "resolved_target_host": resolved_host,
        "unref_ok": unref_warn["ok"],
        "unref_warnings": unref_warn["warnings"],
        "dangling_ok": dangling_ref["ok"],
        "dangling_issues": dangling_ref["issues"],
        "wrong_type_ok": wrong_type_ref["ok"],
        "wrong_type_issues": wrong_type_ref["issues"],
        "self_tls_ok": self_and_tls_err["ok"],
        "self_tls_issues": self_and_tls_err["issues"],
        "derived_mismatch_codes": [i["code"] for i in derived_mismatch["issues"]],
        "hidden_supplied_codes": [i["code"] for i in hidden_supplied["issues"]],
        "fail_on_warn_has_issues": bool(std_warn_blocked.get("issues")),
    }


def _run_json_schema_roundtrip_and_losses(c: Mapping[str, Any]) -> dict[str, Any]:
    link_ref = Type.RefType("Link")
    target = Type.Object(
        {
            "name": Type.String(description="Target name"),
            "port": Type.Integer(minimum=1, maximum=65535),
            "count": Type.Integer(),
            "tags": Type.Uint(),
            "latency": Type.Quantity("Time"),
            "dfltDyn": Type.Default(Type.String(), tpl("node-", Expr.name("name"))),
        },
        lambda s: {
            "derived": {
                "label": (Type.String(), tpl(s.name, ":", s.port)),
            },
            "hidden": {
                "_secret": Expr.str("hidden"),
            },
            "asserts": [Assert("nonempty_name", std.string.length(s.name).ge(1))],
            "when": [When(s.port.eq(443), [Assert("prod_name", s.name.ne("dev"))])],
        },
        name="Target",
    )
    link = Type.Object({"refTo": Type.Ref(target)}, name="Link")
    root = Type.Object(
        {
            "items": Type.Array(target),
            "links": Type.Array(link),
            "refsBack": Type.Default(
                Type.Integer(),
                std.array.count(ctx.referrers(link_ref, "refTo")),
            ),
        },
        name="Root",
    )

    compiled = TypeCompiler.compile(root)
    input_js = to_json_schema(compiled, boundary="input", loss_policy="report")
    output_js = to_json_schema(compiled, boundary="output", loss_policy="report")
    str_int_js = to_json_schema(
        compiled,
        boundary="input",
        loss_policy="report",
        bigint_json="string-pattern",
    )

    strict_threw = False
    try:
        to_json_schema(compiled, loss_policy="strict")
    except SchemaLossError:
        strict_threw = True

    embedded = to_json_schema(compiled, loss_policy="embed")
    back = from_json_schema(embedded["schema"])
    orig_norm = serialize_ir(normalize_envelope(compiled.to_ir()))
    back_norm = serialize_ir(normalize_envelope(back["model"].envelope))

    sample_json = (
        '{"items":[{"name":"dev","port":443,"count":10,"tags":2,'
        '"latency":{"value":25,"unit":"ms"}}],"links":[{"refTo":"$.items[0]"}]}'
    )
    orig_val = compiled.safe_parse_json(sample_json)
    back_val = back["model"].validate({"__value": core_input_json(sample_json)})

    bundle = export_hybrid_bundle(compiled)

    target_defs = input_js["schema"]["$defs"]["Target"]
    target_defs_out = output_js["schema"]["$defs"]["Target"]
    loss_kinds = list(dict.fromkeys(loss["kind"] for loss in input_js["losses"]))
    str_loss_kinds = list(dict.fromkeys(loss["kind"] for loss in str_int_js["losses"]))

    orig_sig = "|".join(f"{i['code']}:{i['message']}" for i in orig_val["issues"])
    back_sig = "|".join(f"{d['code']}:{d['message']}" for d in back_val["diagnostics"])

    return {
        "name": c["name"],
        "schema_uri": input_js["schema"]["$schema"],
        "fidelity": input_js["fidelity"],
        "input_derived_read_only": target_defs["properties"]["label"]["readOnly"],
        "input_required": target_defs["required"],
        "output_required": target_defs_out["required"],
        "hidden_omitted": "_secret" not in target_defs["properties"],
        "loss_kinds": loss_kinds,
        "string_pattern_eliminates_int64": (
            "int64_precision" in loss_kinds and "int64_precision" not in str_loss_kinds
        ),
        "strict_threw": strict_threw,
        "embed_roundtrip_fidelity": back["fidelity"],
        "embed_roundtrip_losses": len(back["losses"]),
        "embed_ir_identical": orig_norm == back_norm,
        "embed_eval_matches": orig_val["ok"] == back_val["ok"] and orig_sig == back_sig,
        "hybrid_bundle_matches": (
            serialize_ir(bundle["ir"]) == serialize_ir(compiled.to_ir())
            and bundle["jsonSchema"].get("x-decl-version") == "1.0"
        ),
    }


def _run_json_schema_foreign_import(c: Mapping[str, Any]) -> dict[str, Any]:
    pure_foreign: dict[str, Any] = {
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "properties": {
            "name": {"type": "string", "pattern": "^[a-z]+$", "minLength": 2},
            "port": {"type": "integer", "minimum": 1, "maximum": 65535},
            "role": {"enum": ["admin", "user"]},
            "tls": {"type": "boolean", "default": True},
        },
        "required": ["name", "port"],
        "additionalProperties": False,
    }
    pure_res = from_json_schema(pure_foreign)
    pure_ok = pure_res["model"].validate({"__value": core_input_json('{"name":"api","port":443}')})
    pure_bad = pure_res["model"].validate(
        {"__value": core_input_json('{"name":"a","port":90000,"role":"guest"}')}
    )

    lossy_foreign: dict[str, Any] = {
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "properties": {
            "badRegex": {"type": "string", "pattern": "^(?=foo)\\1+$"},
            "choice": {"oneOf": [{"type": "string"}, {"type": "integer"}]},
            "guarded": {"if": {"type": "string"}, "then": {"minLength": 2}},
            "disallowed": {"not": {"type": "null"}},
        },
        "required": ["badRegex"],
    }
    lossy_res = from_json_schema(lossy_foreign, loss_policy="report")
    strict_threw = False
    strict_kinds: list[str] = []
    try:
        from_json_schema(lossy_foreign, loss_policy="strict")
    except SchemaLossError as err:
        strict_threw = True
        strict_kinds = [loss["kind"] for loss in err.losses]

    return {
        "name": c["name"],
        "pure_fidelity": pure_res["fidelity"],
        "pure_losses": len(pure_res["losses"]),
        "pure_ok": pure_ok["ok"],
        "pure_bad_ok": pure_bad["ok"],
        "pure_bad_count": len(pure_bad["diagnostics"]),
        "lossy_fidelity": lossy_res["fidelity"],
        "lossy_losses": lossy_res["losses"],
        "strict_threw": strict_threw,
        "strict_kinds": strict_kinds,
    }


def _run_dependency_graphs(c: Mapping[str, Any]) -> dict[str, Any]:
    compiled = _build_service_graph_schema()
    static_graph = compiled.dependencies()
    link_target_dependents = compiled.dependents_of("Link.target", transitive=True)
    referenced_deps = compiled.deps_of("Service#referenced", transitive=True)
    service_url_deps = compiled.deps_of("Service.url")

    tls_on_trace = compiled.trace_dependencies_json(
        '{"services":{"api":{"host":"api.local","port":80,"tls":true},'
        '"db":{"host":"db.local","port":5432,"tls":false}},'
        '"links":[{"source":"$.services[\\"api\\"]","target":"$.services[\\"db\\"]"}]}'
    )
    tls_off_trace = compiled.trace_dependencies_json(
        '{"services":{"api":{"host":"api.local","port":80,"tls":false},'
        '"db":{"host":"db.local","port":5432,"tls":false}},'
        '"links":[{"source":"$.services[\\"api\\"]","target":"$.services[\\"db\\"]"}]}'
    )

    skipped = next(
        (
            ct
            for ct in tls_off_trace["constraints"]
            if ct["instance"] == '$.services["api"]' and ct["name"] == "tls_port"
        ),
        None,
    )

    return {
        "name": c["name"],
        "static_has_referrers_edge": "Service#referenced" in link_target_dependents,
        "link_target_dependents_transitive": link_target_dependents,
        "service_referenced_deps_transitive": referenced_deps,
        "service_url_deps": service_url_deps,
        "static_node_count": len(static_graph["nodes"]),
        "tls_on_ok": tls_on_trace["ok"],
        "tls_on_constraints": tls_on_trace["constraints"],
        "tls_on_inbound_db": tls_on_trace["inboundRefs"]['$.services["db"]'],
        "tls_on_reverse_db_port": tls_on_trace["reverse"]['$.services["db"].port'],
        "tls_on_reverse_api_port": tls_on_trace["reverse"]['$.services["api"].port'],
        "tls_off_ok": tls_off_trace["ok"],
        "tls_off_skipped_constraint": skipped,
    }


def _build_moltar_fixture(open_rec: bool) -> CompiledSchema[Any]:
    return TypeCompiler.compile(
        Type.Object(
            {
                "number": Type.Number(),
                "negNumber": Type.Number(),
                "maxNumber": Type.Number(),
                "string": Type.String(),
                "longString": Type.String(),
                "boolean": Type.Boolean(),
                "deeplyNested": Type.Object(
                    {
                        "foo": Type.String(),
                        "num": Type.Number(),
                        "bool": Type.Boolean(),
                    },
                    name="DeeplyNested",
                    additional_properties=open_rec,
                ),
            },
            name="Fixture",
            additional_properties=open_rec,
        )
    )


def _capture_assert_issues(fn: Any) -> list[dict[str, Any]]:
    try:
        fn()
        return []
    except SchemaError as err:
        return err.issues


def _run_moltar_modes(c: Mapping[str, Any]) -> dict[str, Any]:
    loose = _build_moltar_fixture(True)
    strict = _build_moltar_fixture(False)

    valid_exact = {
        "number": 1.25,
        "negNumber": -3.5,
        "maxNumber": 99.75,
        "string": "alpha",
        "longString": "omega-long",
        "boolean": True,
        "deeplyNested": {"foo": "bar", "num": 0.5, "bool": False},
    }
    valid_extra = {
        "number": 1.25,
        "negNumber": -3.5,
        "maxNumber": 99.75,
        "string": "alpha",
        "longString": "omega-long",
        "boolean": True,
        "deeplyNested": {"foo": "bar", "num": 0.5, "bool": False, "extraNested": 42},
        "extraRoot": "keep",
    }
    invalid_wrong_type = {
        "number": 1.25,
        "negNumber": -3.5,
        "maxNumber": 99.75,
        "string": "alpha",
        "longString": "omega-long",
        "boolean": True,
        "deeplyNested": {"foo": "bar", "num": "not-a-number", "bool": False},
    }
    invalid_missing_nested = {
        "number": 1.25,
        "negNumber": -3.5,
        "maxNumber": 99.75,
        "string": "alpha",
        "longString": "omega-long",
        "boolean": True,
        "deeplyNested": {"foo": "bar", "num": 0.5},
    }

    loose_extra_res = loose.safe_parse(valid_extra)
    try:
        loose.assert_valid(valid_extra)
        loose_assert_extra_ok = True
    except SchemaError:
        loose_assert_extra_ok = False
    try:
        strict.assert_valid(valid_exact)
        strict_assert_exact_ok = True
    except SchemaError:
        strict_assert_exact_ok = False

    sg = _build_service_graph_schema()
    sg_valid = {
        "services": {
            "api": {"host": "api.local", "port": 8443, "tls": True},
            "db": {"host": "db.local", "port": 5432},
        },
        "links": [
            {"source": '$.services["api"]', "target": '$.services["db"]'},
            {"source": '$.services["db"]', "target": '$.services["api"]'},
        ],
    }
    sg_warn = {
        "services": {
            "api": {"host": "api.local", "port": 8080},
            "db": {"host": "db.local", "port": 5432},
        },
        "links": [{"source": '$.services["api"]', "target": '$.services["db"]'}],
    }
    sg_err = {
        "services": {"api": {"host": "api.local", "port": 8080}},
        "links": [{"source": '$.services["api"]', "target": '$.services["missing"]'}],
    }
    sg_fail_warn = sg.with_standard_options(fail_on_warn=True)

    return {
        "name": c["name"],
        "loose_is_pure": loose.is_pure_structural,
        "strict_is_pure": strict.is_pure_structural,
        "loose_check_exact": loose.check(valid_exact),
        "loose_check_extra": loose.check(valid_extra),
        "loose_parse_extra_ok": loose_extra_res["ok"],
        "loose_extra_root": (
            loose_extra_res["value"]["extraRoot"] if loose_extra_res["ok"] else None
        ),
        "loose_extra_nested": (
            loose_extra_res["value"]["deeplyNested"]["extraNested"]
            if loose_extra_res["ok"]
            else None
        ),
        "loose_assert_extra_ok": loose_assert_extra_ok,
        "strict_check_exact": strict.check(valid_exact),
        "strict_check_extra": strict.check(valid_extra),
        "strict_check_wrong_type": strict.check(invalid_wrong_type),
        "strict_check_missing": strict.check(invalid_missing_nested),
        "strict_assert_exact_ok": strict_assert_exact_ok,
        "strict_assert_extra_issues": _capture_assert_issues(
            lambda: strict.assert_valid(valid_extra)
        ),
        "strict_assert_wrong_type_issues": _capture_assert_issues(
            lambda: strict.assert_valid(invalid_wrong_type)
        ),
        "strict_assert_missing_issues": _capture_assert_issues(
            lambda: strict.assert_valid(invalid_missing_nested)
        ),
        "strict_core_check_exact": strict.check(valid_exact, engine_mode="core"),
        "strict_core_check_wrong_type": strict.check(invalid_wrong_type, engine_mode="core"),
        "sg_check_valid": sg.check(sg_valid),
        "sg_check_warn_default": sg.check(sg_warn),
        "sg_check_warn_fail": sg_fail_warn.check(sg_warn),
        "sg_assert_warn_fail_issues": _capture_assert_issues(
            lambda: sg_fail_warn.assert_valid(sg_warn)
        ),
        "sg_check_error": sg.check(sg_err),
    }


def _run_case_raw(c: Mapping[str, Any]) -> dict[str, Any]:
    op = c["op"]
    if op == "ir_convergence_service_graph":
        return _run_ir_convergence_service_graph(c)
    if op == "ir_convergence_all_20_expr_kinds":
        return _run_ir_convergence_all_20_expr_kinds(c)
    if op == "auto_vs_core_structural_parity":
        return _run_auto_vs_core_parity(c)
    if op == "boundary_precision":
        return _run_boundary_precision(c)
    if op == "service_graph_validation":
        return _run_service_graph_validation(c)
    if op == "json_schema_interop":
        return _run_json_schema_roundtrip_and_losses(c)
    if op == "json_schema_foreign_import":
        return _run_json_schema_foreign_import(c)
    if op == "dependency_graphs":
        return _run_dependency_graphs(c)
    if op == "moltar_modes":
        return _run_moltar_modes(c)
    raise ValueError(f"unknown schema corpus op: {op} ({c['name']})")


def run_case(c: Mapping[str, Any]) -> dict[str, Any]:
    """Run one case from `tests/schema/cases.json` and normalize its JSON answer."""
    return dict(_normalize_value(_run_case_raw(c)))


def run_all() -> list[dict[str, Any]]:
    """Run all Stage 2 schema corpus cases from the repository root."""
    prev_cwd = Path.cwd()
    os.chdir(ROOT)
    try:
        cases = json.loads(Path("tests/schema/cases.json").read_text(encoding="utf-8"))
        return [run_case(c) for c in cases]
    finally:
        os.chdir(prev_cwd)


if __name__ == "__main__":
    print(json.dumps(run_all(), indent=2))
