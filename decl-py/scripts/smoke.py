"""Smoke-test the Python package the way a user gets it: build the wheel,
install it into a fresh venv, and drive the installed `decl` console
script and the `decl` API — fully native, no Node.js involved."""

from __future__ import annotations

import json
import os
import re
import subprocess
import sys
import tempfile
import venv
from pathlib import Path

HERE = Path(__file__).resolve().parent.parent
passed = failed = 0


def check(name: str, cond: bool, detail: str = "") -> None:
    global passed, failed
    if cond:
        passed += 1
        print(f"  ok   {name}")
    else:
        failed += 1
        print(f"  FAIL {name} {detail}")


def sh(
    *cmd: str, cwd: str | Path | None = None, env: dict | None = None, stdin: str | None = None
) -> subprocess.CompletedProcess:
    return subprocess.run(
        list(cmd), cwd=cwd, env=env, input=stdin, capture_output=True, text=True, check=False
    )


wheels = sorted((HERE / "dist").glob("decl_lang-*.whl"))
check("wheel built", bool(wheels), "run `python -m build` first")
wheel = wheels[-1]
print(f"  wheel {wheel.name} ({wheel.stat().st_size // 1024} KB)")

with tempfile.TemporaryDirectory(prefix="decl-py-smoke-") as tmp:
    venv.create(tmp, with_pip=True)
    py = Path(tmp) / ("Scripts" if os.name == "nt" else "bin") / "python"
    r = sh(str(py), "-m", "pip", "install", "--quiet", "--disable-pip-version-check", str(wheel))
    check("wheel installs into a fresh venv", r.returncode == 0, r.stderr[-300:])
    bindir = py.parent
    decl_bin = bindir / "decl"
    check("decl console script installed", decl_bin.exists())

    src = Path(tmp) / "t.decl"
    src.write_text("type T = { a: int, b = a * 2 }\nexport output t: T = { a: 21 }\n")
    r = sh(str(decl_bin), "evaluate", str(src), "--output", "t")
    check(
        "installed decl evaluates",
        r.returncode == 0 and r.stdout.strip() == '{"a":21,"b":42}',
        r.stderr[-300:],
    )

    prog = f"""
import json, decl
v = decl.evaluate({str(src)!r}, outputs=['t'])['t']
d = decl.check({str(src)!r})
bad = {str(Path(tmp) / "bad.decl")!r}
open(bad, 'w').write('type Bad = 10..3\\n')
e = decl.check(bad)
f = decl.format_source('const x=1+2\\n')
print(json.dumps({{'v': v, 'clean': d, 'codes': [x['code'] for x in e], 'f': f}}))
"""
    r = sh(str(py), "-c", prog)
    out = json.loads(r.stdout.strip() or "{}") if r.returncode == 0 else {}
    check("decl.evaluate returns the value", out.get("v") == {"a": 21, "b": 42}, r.stderr[-300:])
    check("decl.check returns [] when clean", out.get("clean") == [])
    check(
        "decl.check returns coded diagnostics", out.get("codes") == ["E4011"], str(out.get("codes"))
    )
    check("decl.format_source canonicalizes", out.get("f") == "const x = 1 + 2\n")

    stage2_prog = """
import json, sys, decl
import decl.core, decl.schema, decl.json_schema
isolated = (
    "decl.parse" not in sys.modules
    and "decl._tree_sitter" not in sys.modules
    and "tree_sitter" not in sys.modules
)
Pair = decl.schema.Type.Object(
    {"x": decl.schema.Type.Integer()},
    derived={"doubled": (decl.schema.Type.Integer(), decl.schema.F.x * 2)},
    asserts=[decl.schema.Assert("positive", decl.schema.F.x > 0, "positive value required")],
    name="Pair",
)
c = decl.schema.TypeCompiler.compile(Pair)
ok = c.safe_parse({"x": 21})
bad = c.safe_parse({"x": 0})
deps = c.deps_of("Pair.doubled")
js = decl.json_schema.to_json_schema(c)
rt = decl.json_schema.from_json_schema(js["schema"])
ir_diags = decl.schema.TypeCompiler.validate_ir(rt["model"].envelope)
print(json.dumps({
    "isolated": isolated,
    "ok": ok["ok"],
    "value": ok.get("value"),
    "bad": bad["ok"],
    "deps": deps,
    "schema_uri": js["schema"].get("$schema"),
    "has_model": "model" in rt and rt["model"] is not None,
    "ir_diags": len(ir_diags),
}))
"""
    r = sh(str(py), "-c", stage2_prog)
    s2 = json.loads(r.stdout.strip() or "{}") if r.returncode == 0 else {}
    check("stage2 imports without parser/_tree_sitter", s2.get("isolated") is True, r.stderr[-300:])
    check(
        "decl.schema compiles and evaluates",
        s2.get("ok") is True
        and s2.get("value") == {"x": 21, "doubled": 42}
        and s2.get("bad") is False,
        str(s2),
    )
    check("decl.schema exposes dependencies", s2.get("deps") == ["Pair.x"], str(s2.get("deps")))
    check(
        "decl.json_schema roundtrips",
        s2.get("has_model") is True and s2.get("ir_diags") == 0 and bool(s2.get("schema_uri")),
        str(s2),
    )

    stage3_prog = """
import json, sys, decl
from decl.schema import Assert, Expr, Type
from decl.transition import Transition, state_hash, to_guard, to_reducer
isolated = (
    "decl.parse" not in sys.modules
    and "decl._tree_sitter" not in sys.modules
    and "tree_sitter" not in sys.modules
)
item = Type.Object({"id": Type.String(), "count": Type.Integer(minimum=0)}, name="Item")
counter = Type.Object({"items": Type.Array(item)}, name="Counter")
bump = Type.Object({"type": Type.Literal("bump"), "id": Type.String(), "delta": Type.Integer()}, name="Bump")
contract = Transition.define(
    name="SmokeCounter",
    state=counter,
    event=bump,
    types={"Item": item, "Counter": counter, "Bump": bump},
    identities=[Transition.identity(item, ["id"])],
    entity_invariants=[Transition.monotonic(item, "count", "non_decreasing")],
    transitions={
        "bump": Transition.fn(
            tag_field="type",
            tag_value="bump",
            event=bump,
            preconditions=lambda c: [Assert("pos_delta", c.event.delta.ge(1))],
            compute=lambda c: c.before.with_(
                {
                    "items": c.before.items.select(
                        lambda it: Expr.if_(
                            it.prop("id").eq(c.event.id),
                            it.with_({"count": it.prop("count").add(c.event.delta)}),
                            it,
                        ),
                        as_="it",
                    )
                }
            ),
        )
    },
)
s0 = {"items": [{"id": "a", "count": 1}]}
guard = to_guard(contract)
reduce = to_reducer(contract)
app = contract.apply(s0, {"type": "bump", "id": "a", "delta": 2})
s1 = reduce(s0, {"type": "bump", "id": "a", "delta": 2})
h0 = state_hash(s0, contract)
h1 = state_hash(s1, contract)
print(json.dumps({
    "isolated": isolated,
    "applied": app["ok"] and app["after_state"]["items"][0]["count"] == 3,
    "guard_ok": guard(s0, {"type": "bump", "id": "a", "delta": 2}),
    "guard_bad": guard(s0, {"type": "bump", "id": "a", "delta": 0}),
    "count": s1["items"][0]["count"],
    "hash_differs": len(h0) == 64 and h0 != h1,
}))
"""
    r = sh(str(py), "-c", stage3_prog)
    s3 = json.loads(r.stdout.strip() or "{}") if r.returncode == 0 else {}
    check("stage3 imports without parser/_tree_sitter", s3.get("isolated") is True, r.stderr[-300:])
    check(
        "decl.transition compiles, applies, and adapts",
        s3.get("applied") is True
        and s3.get("guard_ok") is True
        and s3.get("guard_bad") is False
        and s3.get("count") == 3
        and s3.get("hash_differs") is True,
        str(s3) + r.stderr[-300:],
    )

    stage4_prog = """
import json, re, sys
from decl.core import AgentWorkspace, Assert, Expr, F, McpServerCore, Transition, Type, TypeCompiler, tpl
import decl.mcp
isolated = (
    "decl.parse" not in sys.modules
    and "decl._tree_sitter" not in sys.modules
    and "tree_sitter" not in sys.modules
)
port = Type.Object(
    {"name": Type.String(), "vlan": Type.Integer(minimum=1, maximum=4094)},
    derived={"effective_vlan": (Type.Integer(), F.vlan)},
    asserts=[
        Assert(
            "no_reserved_vlan",
            Expr.name("effective_vlan").ne(1002),
            severity="error",
            message=tpl("vlan ", F.vlan, " is reserved"),
        )
    ],
    name="PortConfig",
)
item = Type.Object({"id": Type.String(), "count": Type.Integer(minimum=0)}, name="Item")
counter = Type.Object({"items": Type.Array(item)}, name="Counter")
bump = Type.Object({"type": Type.Literal("bump"), "id": Type.String(), "delta": Type.Integer()}, name="Bump")
contract = Transition.define(
    name="SmokeMcpCounter",
    state=counter,
    event=bump,
    types={"Item": item, "Counter": counter, "Bump": bump},
    identities=[Transition.identity(item, ["id"])],
    transitions={
        "bump": Transition.fn(
            tag_field="type",
            tag_value="bump",
            event=bump,
            preconditions=lambda c: [Assert("pos_delta", c.event.delta.ge(1))],
            compute=lambda c: c.before.with_(
                {
                    "items": c.before.items.select(
                        lambda it: Expr.if_(
                            it.prop("id").eq(c.event.id),
                            it.with_({"count": it.prop("count").add(c.event.delta)}),
                            it,
                        ),
                        as_="it",
                    )
                }
            ),
        )
    },
)
ws = AgentWorkspace(policy={"rule_policy": "locked"})
ws.register_schema("port", TypeCompiler.compile(port))
ws.register_transition("counter", contract)
openai_tools = ws.to_tool_definitions("openai")
tool_names_ok = (
    all(re.match(r"^[a-zA-Z0-9_-]{1,64}$", t["function"]["name"]) for t in openai_tools)
    and not any(t["function"]["name"].startswith("policy_register_") for t in openai_tools)
)
srv = McpServerCore(ws)
exp = json.loads(srv.handle_line(json.dumps({
    "jsonrpc": "2.0",
    "id": 1,
    "method": "tools/call",
    "params": {"name": "model_explain", "arguments": {"model_id": "port", "value": {"name": "eth0", "vlan": 1002}}},
})))["result"]["structuredContent"]
denied = json.loads(srv.handle_line(json.dumps({
    "jsonrpc": "2.0",
    "id": 2,
    "method": "tools/call",
    "params": {"name": "policy_register_model", "arguments": {"model_id": "port", "model_ir_json": "{}"}},
})))["result"]
tr = json.loads(srv.handle_line(json.dumps({
    "jsonrpc": "2.0",
    "id": 3,
    "method": "tools/call",
    "params": {
        "name": "transition_check",
        "arguments": {
            "transition_id": "counter",
            "operation": "check",
            "transition": "bump",
            "before": {"items": [{"id": "a", "count": 1}]},
            "event": {"type": "bump", "id": "a", "delta": 2},
            "after": {"items": [{"id": "a", "count": 3}]},
        },
    },
})))["result"]["structuredContent"]
print(json.dumps({
    "isolated": isolated,
    "tool_names_ok": tool_names_ok,
    "explain_ok": exp["ok"] is False,
    "editable_vlan": any(x["member"] == "vlan" for x in exp["editable_inputs"]),
    "non_editable_derived": any(x["member"] == "effective_vlan" and x["member_kind"] == "derived" for x in exp["non_editable_slots"]),
    "locked_denied": denied["isError"] is True and denied["structuredContent"]["error"]["code"] == "AUTH_RULE_LOCKED",
    "transition_ok": tr["ok"] is True,
    "chain_valid": ws.verify_audit_chain(),
}))
"""
    r = sh(str(py), "-c", stage4_prog)
    s4 = json.loads(r.stdout.strip() or "{}") if r.returncode == 0 else {}
    check(
        "stage4 decl.mcp imports without parser/_tree_sitter",
        s4.get("isolated") is True,
        r.stderr[-300:],
    )
    check(
        "decl.mcp AgentWorkspace & McpServerCore workflow passes",
        s4.get("tool_names_ok") is True
        and s4.get("explain_ok") is True
        and s4.get("editable_vlan") is True
        and s4.get("non_editable_derived") is True
        and s4.get("locked_denied") is True
        and s4.get("transition_ok") is True
        and s4.get("chain_valid") is True,
        str(s4) + r.stderr[-300:],
    )

    # the version every manifest carries (make version), not a literal to forget at a release
    manifest = (HERE / "pyproject.toml").read_text()
    version = re.search(r'^version = "([^"]+)"', manifest, re.M).group(1)  # type: ignore[union-attr]
    r = sh(str(py), "-c", "import decl; print(decl.__version__)")
    check("package version exposed", r.stdout.strip() == version, r.stdout)
    r = sh(str(decl_bin), "--version")
    check("installed decl reports it", r.stdout.strip() == f"decl {version}", r.stdout)
    r = sh(str(decl_bin), "mcp", "--version")
    check(
        "installed decl mcp reports version",
        r.stdout.strip() == f"decl-mcp {version}",
        r.stdout + r.stderr,
    )

    mcp_session = (
        "\n".join(
            [
                json.dumps(
                    {
                        "jsonrpc": "2.0",
                        "id": 1,
                        "method": "initialize",
                        "params": {"protocolVersion": "2025-03-26"},
                    }
                ),
                json.dumps(
                    {
                        "jsonrpc": "2.0",
                        "id": 2,
                        "method": "tools/call",
                        "params": {"name": "model_evaluate", "arguments": {"model_id": "t"}},
                    }
                ),
                json.dumps(
                    {
                        "jsonrpc": "2.0",
                        "id": 3,
                        "method": "tools/call",
                        "params": {
                            "name": "policy_register_model",
                            "arguments": {"model_id": "t", "model_ir_json": "{}"},
                        },
                    }
                ),
                json.dumps(
                    {
                        "jsonrpc": "2.0",
                        "id": 4,
                        "method": "tools/call",
                        "params": {"name": "audit_log", "arguments": {}},
                    }
                ),
            ]
        )
        + "\n"
    )
    r = sh(
        str(decl_bin), "mcp", "--model", f"t={src}", "--rule-policy", "locked", stdin=mcp_session
    )
    mcp_ok = r.returncode == 0
    if mcp_ok:
        try:
            res_lines = [json.loads(line) for line in r.stdout.strip().splitlines()]
            mcp_ok = (
                len(res_lines) == 4
                and res_lines[0]["result"]["protocolVersion"] == "2025-03-26"
                and res_lines[1]["result"]["structuredContent"]["ok"] is True
                and res_lines[1]["result"]["structuredContent"]["outputs"]["t"]["b"] == 42
                and res_lines[2]["result"]["isError"] is True
                and res_lines[2]["result"]["structuredContent"]["error"]["code"]
                == "AUTH_RULE_LOCKED"
                and res_lines[3]["result"]["structuredContent"]["chain_valid"] is True
                and res_lines[3]["result"]["structuredContent"]["denied_count"] == 1
            )
        except Exception:
            mcp_ok = False
    check(
        "installed decl mcp stdio session enforces locked policy and audit chain",
        mcp_ok,
        r.stderr + r.stdout,
    )

print(f"\nTOTAL {passed} ok, {failed} failed")
sys.exit(1 if failed else 0)
