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
    Expr,
    F,
    QuantityValue,
    RefPath,
    SchemaError,
    Type,
    TypeCompiler,
    resolve_ref,
    schema_from_type,
    to_json_schema,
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
