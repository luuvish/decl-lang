from __future__ import annotations

import ast
import importlib.util
import json
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any

from decl.core import (
    AgentWorkspace,
    Assert,
    Expr,
    F,
    Type,
    TypeCompiler,
    connect_mcp_server,
    py_arg_to_core_value,
    tpl,
    verify_audit_chain,
)

ROOT = Path(__file__).resolve().parents[2]


def _load_corpus_runner() -> Any:
    path = ROOT / "decl-py/scripts/mcp_corpus.py"
    spec = importlib.util.spec_from_file_location("mcp_corpus_runner", path)
    assert spec and spec.loader
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def test_stage4_mcp_corpus_parity_against_expected_json() -> None:
    runner = _load_corpus_runner()
    answers = runner.run_all()
    expected = json.loads((ROOT / "tests/mcp/expected.json").read_text(encoding="utf-8"))
    assert answers == expected
    assert json.dumps(answers, ensure_ascii=False) == json.dumps(expected, ensure_ascii=False)


def test_mcp_py_maintains_zero_parser_zero_c_ext_and_zero_fs_isolation() -> None:
    mcp_path = ROOT / "decl-py/src/decl/mcp.py"
    src = mcp_path.read_text(encoding="utf-8")
    tree = ast.parse(src)
    forbidden_modules = {
        "decl.parse",
        "parse",
        "decl._tree_sitter",
        "_tree_sitter",
        "os",
        "pathlib",
    }
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            for alias in node.names:
                assert alias.name not in forbidden_modules, f"forbidden import {alias.name}"
        elif isinstance(node, ast.ImportFrom):
            mod = node.module or ""
            assert mod not in forbidden_modules, f"forbidden from-import {mod}"
            if node.level > 0:
                for alias in node.names:
                    assert alias.name not in {"parse", "_tree_sitter"}, (
                        f"forbidden relative import {alias.name}"
                    )
        elif (
            isinstance(node, ast.Call)
            and isinstance(node.func, ast.Name)
            and node.func.id == "open"
        ):
            raise AssertionError("forbidden open() call in mcp.py")

    script = "\n".join(
        [
            "import json",
            "from decl.core import AgentWorkspace, McpServerCore, Type, TypeCompiler",
            "S = Type.Object({'n': Type.Integer(minimum=1)}, name='Box')",
            "compiled = TypeCompiler.compile(S)",
            "ws = AgentWorkspace(policy={'rule_policy': 'locked'})",
            "ws.register_schema('box', compiled)",
            "srv = McpServerCore(ws)",
            "out = json.loads(srv.handle_line(json.dumps({",
            "  'jsonrpc': '2.0', 'id': 1, 'method': 'tools/call',",
            "  'params': {",
            "    'name': 'model_validate',",
            "    'arguments': {'model_id': 'box', 'value': {'n': 0}},",
            "  },",
            "})))",
            "print(json.dumps({",
            "  'ok': out['result']['structuredContent']['ok'],",
            "  'validChain': ws.verify_audit_chain(),",
            "}))",
        ]
    )
    proc = subprocess.run(
        [sys.executable, "-c", script],
        cwd=str(ROOT),
        capture_output=True,
        text=True,
        check=True,
    )
    assert json.loads(proc.stdout.strip()) == {"ok": False, "validChain": True}


def test_in_process_compiled_schema_json_schema_repair_loop_and_connect() -> None:
    port_schema = Type.Object(
        {
            "name": Type.String(),
            "vlan": Type.Integer(minimum=1, maximum=4094),
        },
        derived={
            "effective_vlan": (Type.Integer(), F.vlan),
            "label": (Type.String(), tpl(F.name, ":", F.vlan)),
        },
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
    compiled_schema = TypeCompiler.compile(port_schema)
    tr_text = (ROOT / "tests/mcp/fabric_ops.transition.json").read_text(encoding="utf-8")

    ws = AgentWorkspace(policy={"rule_policy": "locked"})
    r1 = ws.register_schema("port_schema", compiled_schema)
    r2 = ws.register_schema(
        "raw_json_schema",
        {
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {"count": {"type": "integer", "minimum": 1}},
            "required": ["count"],
            "additionalProperties": False,
        },
    )
    assert r1["portable"] is True
    assert r2["portable"] is True

    bad = ws.call_tool(
        "model_explain",
        {"model_id": "port_schema", "value": {"name": "eth0", "vlan": 1002}},
    )
    assert bad["is_error"] is False
    assert bad["structured"]["ok"] is False
    assert any(e["member"] == "vlan" for e in bad["structured"]["editable_inputs"])
    assert any(
        e["member"] == "effective_vlan" and e["member_kind"] == "derived"
        for e in bad["structured"]["non_editable_slots"]
    )

    raw_bad = ws.call_tool("model.validate", {"model_id": "raw_json_schema", "value": {"count": 0}})
    assert raw_bad["structured"]["ok"] is False
    raw_ok = ws.call_tool("model.validate", {"model_id": "raw_json_schema", "value": {"count": 5}})
    assert raw_ok["structured"]["ok"] is True

    ws.register_transition("fabric_ops", tr_text, pinned=True)
    sent: list[str] = []
    on_line = connect_mcp_server(ws, {"send": sent.append})
    on_line(json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}))
    assert len(sent) == 0
    on_line(
        json.dumps(
            {
                "jsonrpc": "2.0",
                "id": 9,
                "method": "resources/read",
                "params": {"uri": "decl://transitions/fabric_ops/summary"},
            }
        )
    )
    assert len(sent) == 1
    res9 = json.loads(sent[0])
    assert "reassign_uplink" in res9["result"]["contents"][0]["text"]


def test_audit_record_hash_chain_detects_tampering_and_truncation() -> None:
    ws = AgentWorkspace(policy={"rule_policy": "locked"})
    ir_text = (ROOT / "tests/mcp/fabric.ir.json").read_text(encoding="utf-8")
    ws.register_model("fabric", ir_text, source="fabric.ir.json")
    ws.call_tool("registry_list")
    ws.call_tool("model_describe", {"model_id": "fabric"})
    ws.call_tool("policy_register_model", {"model_id": "fabric_new", "model_ir_json": ir_text})

    clean = ws.audit_records()
    assert len(clean) == 4
    assert verify_audit_chain(clean) is True
    assert verify_audit_chain([]) is True

    tamper_hash = [dict(r) for r in clean]
    tamper_hash[1]["entry_hash"] = "0" * 64
    assert verify_audit_chain(tamper_hash) is False

    tamper_prev = [dict(r) for r in clean]
    tamper_prev[2]["prev_entry_hash"] = "f" * 64
    assert verify_audit_chain(tamper_prev) is False

    tamper_seq = [dict(r) for r in clean]
    tamper_seq[1]["seq"] = 99
    assert verify_audit_chain(tamper_seq) is False

    tamper_status = [dict(r) for r in clean]
    tamper_status[3]["status"] = "allowed"
    assert verify_audit_chain(tamper_status) is False

    tamper_args = [dict(r) for r in clean]
    tamper_args[0]["args_sha256"] = "a" * 64
    assert verify_audit_chain(tamper_args) is False

    assert verify_audit_chain([clean[0], clean[2], clean[3]]) is False


def test_py_arg_to_core_value_and_lossless_bigint_float_handling() -> None:
    big = 1 << 60
    cv_big = py_arg_to_core_value({"big": big, "f": 6.0, "flag": True})
    assert cv_big == {
        "k": "object",
        "entries": [
            ("big", {"k": "int", "v": big}),
            ("f", {"k": "float", "v": 6.0}),
            ("flag", {"k": "bool", "v": True}),
        ],
    }

    big_schema = Type.Object({"big": Type.BigInt(), "ratio": Type.Number()}, name="LosslessBox")
    ws = AgentWorkspace(policy={"rule_policy": "locked"})
    ws.register_schema("lossless", TypeCompiler.compile(big_schema))
    res = ws.call_tool(
        "model_evaluate", {"model_id": "lossless", "value": {"big": big, "ratio": 6.5}}
    )
    assert res["is_error"] is False
    assert res["structured"]["ok"] is True
    assert res["structured"]["int_precision_loss"] is True
    assert res["structured"]["outputs_json"]["$"] == f'{{"big":{big},"ratio":6.5}}'


def test_decl_mcp_cli_flags_preload_pin_and_sessions() -> None:
    from decl.api import __version__

    ver = subprocess.run(
        [sys.executable, "-m", "decl", "mcp", "--version"],
        cwd=str(ROOT),
        capture_output=True,
        text=True,
        check=False,
    )
    assert ver.returncode == 0
    assert ver.stdout.strip() == f"decl-mcp {__version__}"

    hlp = subprocess.run(
        [sys.executable, "-m", "decl", "mcp", "--help"],
        cwd=str(ROOT),
        capture_output=True,
        text=True,
        check=False,
    )
    assert hlp.returncode == 0
    assert "decl mcp" in hlp.stdout

    bad_pin = subprocess.run(
        [
            sys.executable,
            "-m",
            "decl",
            "mcp",
            "--model",
            "fabric=tests/mcp/fabric.ir.json",
            "--pin",
            "fabric=" + "0" * 64,
        ],
        cwd=str(ROOT),
        capture_output=True,
        text=True,
        check=False,
    )
    assert bad_pin.returncode == 1
    assert "AUTH_HASH_MISMATCH" in bad_pin.stderr

    with tempfile.TemporaryDirectory(prefix="decl-py-mcp-cli-") as tmp_dir:
        scratch = Path(tmp_dir)
        decl_file = scratch / "port.decl"
        decl_file.write_text(
            "\n".join(
                [
                    "type Port = {",
                    "    id: string",
                    "    speed: int",
                    "    assert speed_range: speed >= 1 && speed <= 100",
                    "}",
                    "type Summary = { id: string, doubled: int }",
                    "input port: Port",
                    "export output summary: Summary = { id: port.id, doubled: port.speed * 2 }",
                    "",
                ]
            ),
            encoding="utf-8",
        )
        schema_file = scratch / "quota.schema.json"
        schema_file.write_text(
            json.dumps(
                {
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object",
                    "properties": {"limit": {"type": "integer", "minimum": 1}},
                    "required": ["limit"],
                    "additionalProperties": False,
                }
            ),
            encoding="utf-8",
        )
        stdin_text = (
            "\n".join(
                [
                    json.dumps(
                        {
                            "jsonrpc": "2.0",
                            "id": 1,
                            "method": "tools/call",
                            "params": {
                                "name": "model_evaluate",
                                "arguments": {
                                    "model_id": "port",
                                    "inputs": {"port": {"id": "p0", "speed": 25}},
                                },
                            },
                        }
                    ),
                    json.dumps(
                        {
                            "jsonrpc": "2.0",
                            "id": 2,
                            "method": "tools/call",
                            "params": {
                                "name": "model_validate",
                                "arguments": {"model_id": "quota", "value": {"limit": 0}},
                            },
                        }
                    ),
                ]
            )
            + "\n"
        )
        mixed = subprocess.run(
            [
                sys.executable,
                "-m",
                "decl",
                "mcp",
                "--model",
                str(decl_file),
                "--model",
                str(schema_file),
            ],
            cwd=str(ROOT),
            input=stdin_text,
            capture_output=True,
            text=True,
            check=False,
        )
        assert mixed.returncode == 0, mixed.stderr
        lines = [json.loads(line) for line in mixed.stdout.strip().splitlines()]
        assert len(lines) == 2
        assert lines[0]["result"]["structuredContent"]["ok"] is True
        assert lines[0]["result"]["structuredContent"]["outputs"]["summary"]["doubled"] == 50
        assert lines[1]["result"]["structuredContent"]["ok"] is False

    for session_file in (
        "tests/mcp/sessions/repair_loop.json",
        "tests/mcp/sessions/authority_gate.json",
    ):
        spec = json.loads((ROOT / session_file).read_text(encoding="utf-8"))
        res = subprocess.run(
            [sys.executable, "-m", "decl", *spec["args"]],
            cwd=str(ROOT),
            input="\n".join(spec["stdin_lines"]) + "\n",
            capture_output=True,
            text=True,
            check=False,
        )
        assert res.returncode == spec["expected_exit"], f"{spec['name']}: stderr={res.stderr}"
        actual_lines = [] if res.stdout == "" else res.stdout.rstrip("\n").split("\n")
        expected_lines = [
            ln.replace("<version>", __version__) for ln in spec["expected_stdout_lines"]
        ]
        assert actual_lines == expected_lines, f"{spec['name']} stdout mismatch"
