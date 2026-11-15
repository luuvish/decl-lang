"""Tests for Stage 2 `decl.schema`, `decl.json_schema`, and shared corpus parity."""

from __future__ import annotations

import ast
import dataclasses
import importlib.util
import json
import math
import os
import subprocess
import sys
from pathlib import Path
from typing import Annotated, TypedDict

try:
    from typing import NotRequired  # Python 3.11+
except ImportError:  # pragma: no cover
    from typing_extensions import NotRequired

import pytest

from decl.core import (
    UNSET,
    Assert,
    Diagnostic,
    Expr,
    F,
    QuantityValue,
    RefPath,
    SchemaError,
    Type,
    TypeCompiler,
    When,
    ctx,
    resolve_ref,
    schema_from_type,
    std,
    to_json_schema,
    tpl,
)

ROOT = Path(__file__).resolve().parents[2]
_spec = importlib.util.spec_from_file_location(
    "schema_corpus", ROOT / "decl-py/scripts/schema_corpus.py"
)
assert _spec and _spec.loader
schema_corpus = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(schema_corpus)

EXPECTED = json.loads((ROOT / "tests/schema/expected.json").read_text(encoding="utf-8"))
ANSWERS = schema_corpus.run_all()


@pytest.mark.parametrize("i", range(len(EXPECTED)), ids=[e["name"] for e in EXPECTED])
def test_corpus_case(i: int) -> None:
    assert i < len(ANSWERS), "fewer answers than expected"
    assert json.dumps(ANSWERS[i]) == json.dumps(EXPECTED[i])


def test_every_case_answered() -> None:
    assert len(ANSWERS) == len(EXPECTED)


def test_no_parser_or_tree_sitter_ast_imports() -> None:
    """Core Stage 2 modules must never reference parser or tree-sitter in AST."""
    pkg_dir = ROOT / "decl-py/src/decl"
    forbidden = {"parse", "decl.parse", "_tree_sitter", "decl._tree_sitter", "tree_sitter"}
    for fname in ("core.py", "core_model.py", "schema.py", "json_schema.py"):
        tree = ast.parse((pkg_dir / fname).read_text(encoding="utf-8"), filename=fname)
        for node in ast.walk(tree):
            if isinstance(node, ast.Import):
                for alias in node.names:
                    assert alias.name not in forbidden, f"{fname} imports {alias.name}"
            elif isinstance(node, ast.ImportFrom):
                mod = node.module or ""
                assert mod not in forbidden, f"{fname} imports from {mod}"


def test_fresh_subprocess_parser_isolation() -> None:
    """Importing decl, decl.core, decl.schema, and decl.json_schema never loads parser."""
    env = dict(os.environ)
    src_dir = str(ROOT / "decl-py/src")
    prev = env.get("PYTHONPATH", "")
    env["PYTHONPATH"] = f"{src_dir}{os.pathsep}{prev}" if prev else src_dir
    prog = (
        "import json, sys, decl, decl.core, decl.schema, decl.json_schema\n"
        "loaded = sorted(m for m in sys.modules if 'tree_sitter' in m or m == 'decl.parse')\n"
        "S = decl.schema.Type.Object({'x': decl.schema.Type.Integer()}, name='Probe')\n"
        "c = decl.schema.TypeCompiler.compile(S)\n"
        "res = c.safe_parse({'x': 7})\n"
        "after = sorted(m for m in sys.modules if 'tree_sitter' in m or m == 'decl.parse')\n"
        "out = {'before': loaded, 'after': after, 'ok': res['ok'], 'val': res['value']}\n"
        "print(json.dumps(out))\n"
    )
    proc = subprocess.run(
        [sys.executable, "-c", prog],
        env=env,
        capture_output=True,
        text=True,
        check=True,
    )
    info = json.loads(proc.stdout.strip())
    assert info["before"] == []
    assert info["after"] == []
    assert info["ok"] is True
    assert info["val"] == {"x": 7}


@dataclasses.dataclass
class EndpointCfg:
    """Service endpoint definition."""

    host: str
    """Hostname for upstream connection."""

    port: Annotated[int, Type.Integer(minimum=1, maximum=65535)]
    """TCP listen port."""

    tls: bool = False


@dataclasses.dataclass
class ClusterCfg:
    """Top-level cluster configuration."""

    primary: EndpointCfg
    replicas: list[EndpointCfg]
    label: str | None = None


class HookSpec(TypedDict):
    url: str
    timeout_ms: NotRequired[int]


def test_schema_from_type_dataclass_and_docstrings() -> None:
    s = schema_from_type(ClusterCfg)
    c = TypeCompiler.compile(s)

    js = to_json_schema(c)["schema"]
    ep_props = js["$defs"]["EndpointCfg"]["properties"]
    assert ep_props["host"]["description"] == "Hostname for upstream connection."
    assert ep_props["port"]["description"] == "TCP listen port."
    assert ep_props["port"]["minimum"] == 1
    assert ep_props["port"]["maximum"] == 65535

    obj = c.parse_as(
        ClusterCfg,
        {
            "primary": {"host": "a.local", "port": 443, "tls": True},
            "replicas": [{"host": "b.local", "port": 8080}],
        },
    )
    assert isinstance(obj, ClusterCfg)
    assert isinstance(obj.primary, EndpointCfg)
    assert obj.primary.port == 443
    assert obj.primary.tls is True
    assert len(obj.replicas) == 1
    assert isinstance(obj.replicas[0], EndpointCfg)
    assert obj.label is None

    obj2 = c.parse_json_as(
        ClusterCfg,
        '{"primary":{"host":"j.local","port":8443},"replicas":[],"label":"blue"}',
    )
    assert isinstance(obj2, ClusterCfg)
    assert obj2.primary.tls is False
    assert obj2.label == "blue"


def test_schema_from_type_typeddict_not_required_and_unset() -> None:
    s = schema_from_type(HookSpec)
    c = TypeCompiler.compile(s)

    minimal = c.parse({"url": "https://example.invalid/hook"})
    assert minimal == {"url": "https://example.invalid/hook"}
    assert "timeout_ms" not in minimal

    res = c.safe_parse({"url": "https://example.invalid/hook", "timeout_ms": UNSET})
    assert res["ok"] is True
    assert "timeout_ms" not in res["value"]

    nullable_schema = TypeCompiler.compile(
        Type.Object(
            {
                "opt": Type.Optional(Type.String()),
                "nul": Type.Nullable(Type.String()),
            },
            name="ThreeState",
        )
    )
    out = nullable_schema.parse({"nul": None})
    assert "opt" not in out
    assert out["nul"] is None

    out_with_unset = nullable_schema.parse({"opt": UNSET, "nul": None})
    assert "opt" not in out_with_unset
    assert out_with_unset["nul"] is None


def test_boundary_numeric_and_precision_strictness() -> None:
    num_schema = TypeCompiler.compile(
        Type.Object(
            {
                "i": Type.Integer(),
                "f": Type.Number(),
                "b": Type.BigInt(),
            },
            name="Nums",
        )
    )

    assert num_schema.check({"i": True, "f": 1.0, "b": 1}) is False
    assert num_schema.check({"i": 1, "f": False, "b": 1}) is False
    assert num_schema.check({"i": 1.0, "f": 1.0, "b": 1}) is False
    assert num_schema.check_json('{"i":1.0,"f":1.0,"b":1}') is False

    # In-memory int is rejected for float field `f`; JSON integer lexeme `6` widens to `6.0`.
    assert num_schema.check({"i": 1, "f": 6, "b": 1}) is False
    from_json = num_schema.parse_json('{"i":1,"f":6,"b":9007199254740993}')
    assert isinstance(from_json["f"], float)
    assert from_json["f"] == 6.0
    assert from_json["b"] == 9007199254740993

    # Non-finite floats are rejected.
    assert num_schema.check({"i": 1, "f": math.nan, "b": 1}) is False
    assert num_schema.check({"i": 1, "f": math.inf, "b": 1}) is False

    # max_int_bits=53 guards Integer() with E5008 while leaving BigInt() unrestricted.
    limited = TypeCompiler.compile(
        Type.Object({"i": Type.Integer(), "b": Type.BigInt()}, name="SafeInt"),
        max_int_bits=53,
    )
    ok_res = limited.safe_parse({"i": 42, "b": 9007199254740993})
    assert ok_res["ok"] is True
    bad_res = limited.safe_parse({"i": 9007199254740993, "b": 9007199254740993})
    assert bad_res["ok"] is False
    assert [iss["code"] for iss in bad_res["issues"]] == ["E5008"]


def test_expr_ergonomics_quantity_ref_standard_and_cache() -> None:
    with pytest.raises(TypeError):
        bool(F.x == 1)

    Node = Type.Object(
        {
            "x": Type.Integer(),
            "delay": Type.Quantity("Time"),
        },
        derived={
            "let_doubled": (
                Type.Integer(),
                Expr.let_({"a": F.x + 1}, lambda env: env["a"] * 2),
            ),
            "fn_sum": (
                Type.Integer(),
                Expr.call(Expr.fn(lambda a, b: a + b), F.x, 10),
            ),
            "fixed_qty": (Type.Quantity("Time"), Expr.qty(250, "ms")),
        },
        asserts=[Assert("x_pos", F.x > 0, message="must be positive", severity="warn")],
        name="Node",
    )
    TargetHolder = Type.Object({"target": Type.Ref(Node)}, name="TargetHolder")
    Graph = Type.Object(
        {"nodes": Type.Array(Node), "links": Type.Array(TargetHolder)},
        name="Graph",
    )
    compiled = TypeCompiler.compile(Graph)

    cache_before = compiled.model.programs_cache
    doc = compiled.parse(
        {
            "nodes": [{"x": 4, "delay": {"value": 1500, "unit": "ms"}}],
            "links": [{"target": "$.nodes[0]"}],
        }
    )
    assert compiled.model.programs_cache is cache_before
    doc2 = compiled.parse({"nodes": [{"x": 0, "delay": {"value": 1, "unit": "s"}}], "links": []})
    assert compiled.model.programs_cache is cache_before

    node0 = doc["nodes"][0]
    assert node0["let_doubled"] == 10
    assert node0["fn_sum"] == 14
    q_delay = node0["delay"]
    assert isinstance(q_delay, QuantityValue)
    assert q_delay.value == 1.5
    assert q_delay.unit == "s"
    assert q_delay["value"] == 1.5
    assert q_delay["unit"] == "s"
    assert isinstance(node0["fixed_qty"], QuantityValue)
    assert node0["fixed_qty"].unit == "s"
    assert node0["fixed_qty"].value == 0.25

    ref_val = doc["links"][0]["target"]
    assert isinstance(ref_val, RefPath)
    assert resolve_ref(doc, ref_val) is node0
    assert doc2["nodes"][0]["x"] == 0

    seen_warnings: list[list[dict[str, object]]] = []
    std_default = compiled.with_standard_options(
        on_warnings=lambda ws: seen_warnings.append(list(ws))
    )["~standard"]
    assert std_default["vendor"] == "decl-lang"
    assert std_default["version"] == 1
    out_ok = std_default["validate"](
        {"nodes": [{"x": 0, "delay": {"value": 1, "unit": "s"}}], "links": []}
    )
    assert "value" in out_ok
    assert len(seen_warnings) == 1
    assert seen_warnings[0][0]["severity"] == "warn"

    std_strict = compiled.with_standard_options(fail_on_warn=True)["~standard"]
    out_err = std_strict["validate"](
        {"nodes": [{"x": 0, "delay": {"value": 1, "unit": "s"}}], "links": []}
    )
    assert "issues" in out_err
    assert len(out_err["issues"]) == 1

    with pytest.raises(SchemaError):
        compiled.parse({"nodes": [], "links": [{"target": "$.nodes[99]"}]})


def test_check_and_assert_valid_with_precision_and_fail_on_warn() -> None:
    rec = TypeCompiler.compile(
        Type.Object(
            {
                "ok_int": Type.Integer(),
                "opt": Type.Optional(Type.String()),
                "big": Type.Optional(Type.BigInt()),
            },
            name="PrecisionCheck",
        )
    )
    assert rec.check({"ok_int": 42, "opt": UNSET}) is True
    assert rec.check({"ok_int": 1 << 54}, max_int_bits=53) is False
    assert rec.check({"ok_int": 1, "big": 1 << 70}, max_int_bits=53) is True
    rec.assertValid({"ok_int": 1, "big": 1 << 70}, max_int_bits=53)
    with pytest.raises(SchemaError) as exc_info:
        rec.assert_valid({"ok_int": 1 << 54}, max_int_bits=53)
    assert exc_info.value.issues[0]["code"] == "E5008"


def test_union_object_arm_and_min_items_auto_vs_core() -> None:
    endpoint = Type.Union(
        [
            Type.Object(
                {"kind": Type.Literal("http"), "port": Type.Integer(minimum=1, maximum=65535)},
                name="HttpEndpointPy",
                additional_properties=False,
            ),
            Type.Object(
                {"kind": Type.Literal("grpc"), "socket": Type.String(pattern="^[a-z0-9_./-]+$")},
                name="GrpcEndpointPy",
                additional_properties=False,
            ),
        ]
    )
    wrapper = TypeCompiler.compile(
        Type.Object(
            {
                "tags": Type.Array(Type.String(), min_items=1),
                "endpoint": endpoint,
            },
            name="UnionMinItemsWrapper",
            additional_properties=False,
        )
    )
    sample = {"tags": ["prod", "edge"], "endpoint": {"kind": "http", "port": 8080}}
    auto_res = wrapper.safe_parse(sample, engine_mode="auto")
    core_res = wrapper.safe_parse(sample, engine_mode="core")
    assert auto_res["ok"] is True
    assert core_res["ok"] is True
    assert auto_res["value"] == sample
    assert core_res["value"] == sample


def _issue_sigs(issues: list[dict[str, object]]) -> list[tuple[object, object, object]]:
    return [(i.get("code"), i.get("severity"), i.get("path")) for i in issues]


def test_relational_fast_plan_and_jit_edge_cases() -> None:
    unused_diag = Diagnostic(
        "unused_service",
        [("name", Type.String())],
        severity="warn",
        message=lambda name: tpl("unused service ", name),
    )
    service = Type.Object(
        {
            "host": Type.String(pattern="^[a-z0-9.-]+$"),
            "port": Type.Integer(minimum=1, maximum=65535),
            "tls": Type.Default(Type.Boolean(), False),
        },
        derived={"url": (Type.String(), tpl("http://", F.host, ":", F.port))},
        asserts=[
            Assert(
                "has_inbound",
                std.array.count(ctx.referrers("Link", "to")) > 0,
                diag=unused_diag(ctx.key),
            ),
        ],
        when=[
            When(
                F.tls,
                asserts=[
                    Assert("tls_port", F.port != 80, message="tls service must not use port 80")
                ],
            ),
        ],
        name="Service",
    )
    link = Type.Object(
        {
            "source": Type.Ref(service),
            "to": Type.Ref(service),
            "weight": Type.Default(Type.Integer(minimum=1, maximum=100), 1),
        },
        asserts=[Assert("no_self_loop", F.source != F.to, message="self-loop disallowed")],
        name="Link",
    )
    topology = Type.Object(
        {
            "services": Type.Map(Type.String(), service),
            "links": Type.Array(link),
        },
        name="Topology",
    )
    compiled = TypeCompiler.compile(topology, diagnostics=[unused_diag])
    assert compiled.is_pure_structural is False

    valid_doc = {
        "services": {
            "a": {"host": "api.local", "port": 8080},
            "b": {"host": "db.local", "port": 5432, "tls": True},
        },
        "links": [
            {"source": RefPath('$.services["a"]'), "to": RefPath('$.services["b"]')},
            {"source": '$.services["b"]', "to": '$.services["a"]'},
        ],
    }
    auto_res = compiled.safe_parse(valid_doc, engine_mode="auto")
    core_res = compiled.safe_parse(valid_doc, engine_mode="core")
    json_auto = compiled.safe_parse_json(
        json.dumps(valid_doc),
        engine_mode="auto",
    )
    assert auto_res["ok"] is True and core_res["ok"] is True and json_auto["ok"] is True
    assert auto_res["issues"] == [] and auto_res["warnings"] == []
    assert auto_res["value"] == core_res["value"]
    assert json_auto["value"] == core_res["value"]
    assert isinstance(auto_res["value"]["links"][0]["source"], RefPath)
    assert auto_res["value"]["services"]["a"]["url"] == "http://api.local:8080"
    assert auto_res["value"]["services"]["a"]["tls"] is False
    assert auto_res["value"]["links"][0]["weight"] == 1
    assert compiled.check(valid_doc, engine_mode="auto") is True
    assert compiled.check(valid_doc, engine_mode="core") is True
    compiled.assert_valid(valid_doc, engine_mode="auto")
    compiled.assert_valid(valid_doc, engine_mode="core")

    # W6001 warning + fail_on_warn
    warn_doc = {
        "services": {
            "a": {"host": "api.local", "port": 8080},
            "b": {"host": "db.local", "port": 5432},
        },
        "links": [{"source": '$.services["a"]', "to": '$.services["b"]'}],
    }
    warn_auto = compiled.safe_parse(warn_doc, engine_mode="auto")
    warn_core = compiled.safe_parse(warn_doc, engine_mode="core")
    assert warn_auto["ok"] is True and warn_core["ok"] is True
    assert len(warn_auto["warnings"]) == 1
    assert warn_auto["warnings"][0]["code"] == "W6001"
    assert warn_auto["warnings"][0]["id"] == "Service.has_inbound"
    assert _issue_sigs(warn_auto["warnings"]) == _issue_sigs(warn_core["warnings"])
    strict_warn = compiled.with_standard_options(fail_on_warn=True)
    assert strict_warn.check(warn_doc, engine_mode="auto") is False
    assert strict_warn.check(warn_doc, engine_mode="core") is False
    with pytest.raises(SchemaError):
        strict_warn.assert_valid(warn_doc, engine_mode="auto")

    # E6002, E4001, E6001, E4005 parity
    invalid_cases = [
        (
            "E6002",
            {
                "services": {
                    "a": {"host": "api.local", "port": 8080},
                    "b": {"host": "db.local", "port": 5432},
                },
                "links": [
                    {"source": '$.services["ghost"]', "to": '$.services["b"]'},
                    {"source": '$["services"]["a"]', "to": '$.services["a"]'},
                ],
            },
        ),
        (
            "E4001",
            {
                "services": {
                    "a": {"host": "api.local", "port": 8080},
                    "b": {"host": "db.local", "port": 5432},
                },
                "links": [
                    {"source": '$.services["a"]', "to": "$.links[0]"},
                    {"source": '$.services["b"]', "to": '$.services["a"]'},
                ],
            },
        ),
        (
            "E6001",
            {
                "services": {"a": {"host": "api.local", "port": 80, "tls": True}},
                "links": [{"source": '$.services["a"]', "to": '$.services["a"]'}],
            },
        ),
        (
            "E4005",
            {
                "services": {
                    "a": {"host": "api.local", "port": 8080, "url": "http://supplied:1"},
                },
                "links": [],
            },
        ),
    ]
    for expected_code, doc in invalid_cases:
        ra = compiled.safe_parse(doc, engine_mode="auto")
        rc = compiled.safe_parse(doc, engine_mode="core")
        assert ra["ok"] is False and rc["ok"] is False
        assert any(e.get("code") == expected_code for e in ra["issues"])
        assert _issue_sigs(ra["issues"]) == _issue_sigs(rc["issues"])

    # Duplicate JSON key fallback (_REL_DUP_KEY -> core JObj) + malformed JSON E6004
    dup_unknown = (
        '{"services":{"a":{"host":"api.local","port":8080,"extra":1,"extra":2}},"links":[]}'
    )
    da = compiled.safe_parse_json(dup_unknown, engine_mode="auto")
    dc = compiled.safe_parse_json(dup_unknown, engine_mode="core")
    assert da["ok"] is False and dc["ok"] is False
    assert [e.get("code") for e in da["issues"]] == [e.get("code") for e in dc["issues"]]
    assert any(e.get("code") == "E4003" for e in da["issues"])
    assert _issue_sigs(da["issues"]) == _issue_sigs(dc["issues"])

    bad_json = '{"services":'
    ba = compiled.safe_parse_json(bad_json, engine_mode="auto")
    bc = compiled.safe_parse_json(bad_json, engine_mode="core")
    assert ba["ok"] is False and bc["ok"] is False
    assert any(e.get("code") == "E6004" for e in ba["issues"])
    assert _issue_sigs(ba["issues"]) == _issue_sigs(bc["issues"])

    # Structural JIT: -0.0 -> +0.0, open record extras + UNSET ignored, closed nested E4003
    nz_schema = TypeCompiler.compile(
        Type.Object(
            {
                "num": Type.Number(),
                "lit": Type.Literal(0.0),
                "rng": Type.Number(minimum=-1.0, maximum=1.0),
            }
        )
    )
    nz_in = {"num": -0.0, "lit": -0.0, "rng": -0.0}
    nza = nz_schema.safe_parse(nz_in, engine_mode="auto")
    nzc = nz_schema.safe_parse(nz_in, engine_mode="core")
    assert nza["ok"] is True and nzc["ok"] is True
    assert nza["value"] == nzc["value"]
    for key in ("num", "lit", "rng"):
        assert math.copysign(1.0, float(nza["value"][key])) == 1.0

    open_schema = TypeCompiler.compile(
        Type.Object(
            {"req": Type.String(), "opt": Type.Optional(Type.Integer())},
            additional_properties=True,
        )
    )
    open_in = {"req": "ok", "opt": UNSET, "extra": 42, "skipped": UNSET}
    oa = open_schema.safe_parse(open_in, engine_mode="auto")
    oc = open_schema.safe_parse(open_in, engine_mode="core")
    assert oa["ok"] is True and oc["ok"] is True
    assert "opt" not in oa["value"] and "skipped" not in oa["value"]
    assert oa["value"] == oc["value"] == {"req": "ok", "extra": 42}

    closed_nested = TypeCompiler.compile(
        Type.Object(
            {
                "a": Type.Integer(),
                "nested": Type.Object({"ok": Type.String()}),
            }
        )
    )
    closed_in = {"a": 1, "nested": {"ok": "yes", "extraInner": 1}, "extraTop": 2}
    ca = closed_nested.safe_parse(closed_in, engine_mode="auto")
    cc = closed_nested.safe_parse(closed_in, engine_mode="core")
    assert ca["ok"] is False and cc["ok"] is False
    assert sum(1 for e in ca["issues"] if e.get("code") == "E4003") == 2
    assert _issue_sigs(ca["issues"]) == _issue_sigs(cc["issues"])

    # Python single-discriminant 1 vs True vs 1.0 guard
    bool_int_union = TypeCompiler.compile(
        Type.Union(
            [
                Type.Object({"tag": Type.Literal(1), "v": Type.String()}),
                Type.Object({"tag": Type.Literal(True), "v": Type.Integer()}),
            ]
        )
    )
    for sample in ({"tag": 1, "v": "ok"}, {"tag": True, "v": 7}):
        ua = bool_int_union.safe_parse(sample, engine_mode="auto")
        uc = bool_int_union.safe_parse(sample, engine_mode="core")
        assert ua["ok"] is True and uc["ok"] is True
        assert ua["value"] == uc["value"]
    for bad_sample in ({"tag": True, "v": "wrong"}, {"tag": 1, "v": 7}, {"tag": 1.0, "v": "wrong"}):
        ua = bool_int_union.safe_parse(bad_sample, engine_mode="auto")
        uc = bool_int_union.safe_parse(bad_sample, engine_mode="core")
        assert ua["ok"] is False and uc["ok"] is False
        assert _issue_sigs(ua["issues"]) == _issue_sigs(uc["issues"])

    int_disc_union = TypeCompiler.compile(
        Type.Union(
            [
                Type.Object({"tag": Type.Literal(1), "v": Type.String()}),
                Type.Object({"tag": Type.Literal(2), "v": Type.Integer()}),
            ]
        )
    )
    assert int_disc_union.check({"tag": 1, "v": "ok"}, engine_mode="auto") is True
    for bad_disc in ({"tag": True, "v": "ok"}, {"tag": 1.0, "v": "ok"}):
        ia = int_disc_union.safe_parse(bad_disc, engine_mode="auto")
        ic = int_disc_union.safe_parse(bad_disc, engine_mode="core")
        assert ia["ok"] is False and ic["ok"] is False
        assert _issue_sigs(ia["issues"]) == _issue_sigs(ic["issues"])
        assert int_disc_union.check(bad_disc, engine_mode="auto") is False
