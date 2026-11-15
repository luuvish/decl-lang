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
    *cmd: str, cwd: str | Path | None = None, env: dict | None = None
) -> subprocess.CompletedProcess:
    return subprocess.run(list(cmd), cwd=cwd, env=env, capture_output=True, text=True, check=False)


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

    # the version every manifest carries (make version), not a literal to forget at a release
    manifest = (HERE / "pyproject.toml").read_text()
    version = re.search(r'^version = "([^"]+)"', manifest, re.M).group(1)  # type: ignore[union-attr]
    r = sh(str(py), "-c", "import decl; print(decl.__version__)")
    check("package version exposed", r.stdout.strip() == version, r.stdout)
    r = sh(str(decl_bin), "--version")
    check("installed decl reports it", r.stdout.strip() == f"decl {version}", r.stdout)

print(f"\nTOTAL {passed} ok, {failed} failed")
sys.exit(1 if failed else 0)
