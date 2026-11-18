#!/usr/bin/env python3
"""Python Stage 4 MCP / AgentWorkspace corpus runner matching TS and Rust byte-for-byte."""

from __future__ import annotations

import json
import os
from pathlib import Path
from typing import Any

from decl.api import __version__
from decl.core import (
    AgentWorkspace,
    McpServerCore,
    compute_rule_delta,
    json_to_core_value,
    normalize_tool_name,
    parse_ir,
    parse_transition_ir,
    verify_audit_chain,
)

ROOT = Path(__file__).resolve().parents[2]


def _build_workspace_for_case(case: dict[str, Any]) -> AgentWorkspace:
    ws = AgentWorkspace(policy=case.get("policy"))
    preload_models = case.get("preload_models") or {}
    for mid in sorted(preload_models.keys()):
        rel = preload_models[mid]
        ws.register_model(mid, Path(rel).read_text(encoding="utf-8"), source=rel, pinned=True)
    preload_transitions = case.get("preload_transitions") or {}
    for tid in sorted(preload_transitions.keys()):
        rel = preload_transitions[tid]
        ws.register_transition(tid, Path(rel).read_text(encoding="utf-8"), source=rel, pinned=True)
    return ws


def _run_case(case: dict[str, Any]) -> dict[str, Any]:
    op = case["op"]
    name = case["name"]

    if op == "tool_definitions":
        ws = _build_workspace_for_case(case)
        defs_by_fmt: dict[str, Any] = {}
        for fmt in case.get("formats") or ["mcp"]:
            defs_by_fmt[fmt] = ws.to_tool_definitions(fmt)
        return {"name": name, "formats": defs_by_fmt}

    if op == "alias_normalization":
        mapped = [
            {"raw": raw, "canonical": normalize_tool_name(raw)}
            for raw in (case.get("raw_names") or ())
        ]
        return {"name": name, "mappings": mapped}

    if op == "tool_calls":
        ws = _build_workspace_for_case(case)
        results: list[dict[str, Any]] = []
        for spec in case.get("calls") or ():
            if spec.get("args_json") is not None:
                res = ws.call_tool_core(spec["tool"], json_to_core_value(spec["args_json"]))
            else:
                res = ws.call_tool(spec["tool"], spec.get("args") or {})
            entry: dict[str, Any] = {
                "tool": res["tool"],
                "is_error": res["is_error"],
                "content_json": res["content_json"],
            }
            if not spec.get("omit_host_int_fields"):
                entry["structured"] = res["structured"]
            else:
                s = res["structured"]
                entry["structured_lossless"] = {
                    "ok": s["ok"],
                    "model_id": s["model_id"],
                    "kind": s["kind"],
                    "contract_sha256": s["contract_sha256"],
                    "portable": s["portable"],
                    "int_precision_loss": s["int_precision_loss"],
                    "outputs_json": s["outputs_json"],
                    "diagnostics": s["diagnostics"],
                }
            results.append(entry)
        assert ws.verify_audit_chain(), f"{name}: audit chain verification failed"
        return {
            "name": name,
            "audit_chain_valid": verify_audit_chain(ws.audit_records()),
            "results": results,
        }

    if op == "register_error":
        ws = AgentWorkspace(policy=case.get("policy"))
        err_msg = ""
        try:
            kind = case.get("kind")
            if kind == "model":
                text = (
                    Path(case["artifact_file"]).read_text(encoding="utf-8")
                    if case.get("artifact_file")
                    else str(case.get("artifact_json") or "")
                )
                ws.register_model(
                    case.get("id") or "artifact",
                    text,
                    source=case.get("artifact_file") or "<inline>",
                    expected_sha256=case.get("expected_sha256"),
                )
            elif kind == "schema":
                ws.register_schema(
                    case.get("id") or "schema",
                    case.get("schema_obj") or {},
                    expected_sha256=case.get("expected_sha256"),
                )
            else:
                text = (
                    Path(case["artifact_file"]).read_text(encoding="utf-8")
                    if case.get("artifact_file")
                    else str(case.get("artifact_json") or "")
                )
                ws.register_transition(
                    case.get("id") or "transition",
                    text,
                    source=case.get("artifact_file") or "<inline>",
                    expected_sha256=case.get("expected_sha256"),
                )
        except Exception as exc:
            err_msg = str(exc)
        assert err_msg, f"{name}: expected registration error"
        return {"name": name, "rejected": True, "error": err_msg}

    if op == "rule_delta":
        kind = case.get("kind")
        prev_text = (
            Path(case["prev_file"]).read_text(encoding="utf-8")
            if case.get("prev_file")
            else str(case.get("prev_json") or "")
        )
        next_text = (
            Path(case["next_file"]).read_text(encoding="utf-8")
            if case.get("next_file")
            else str(case.get("next_json") or "")
        )
        if kind == "model":
            p_prev = parse_ir(prev_text, "<prev>")
            p_next = parse_ir(next_text, "<next>")
            assert p_prev["ok"] and p_prev["envelope"] is not None
            assert p_next["ok"] and p_next["envelope"] is not None
            delta = compute_rule_delta(p_prev["envelope"], p_next["envelope"])
            return {"name": name, "kind": "model", "delta": delta}
        p_prev = parse_transition_ir(prev_text, allow_extensions=["*"])
        p_next = parse_transition_ir(next_text, allow_extensions=["*"])
        assert p_prev["ok"] and p_prev["envelope"] is not None
        assert p_next["ok"] and p_next["envelope"] is not None
        delta = compute_rule_delta(p_prev["envelope"], p_next["envelope"])
        return {"name": name, "kind": "transition", "delta": delta}

    if op == "mcp_protocol":
        ws = _build_workspace_for_case(case)
        server = McpServerCore(ws)
        raw_server_info = f'"serverInfo":{{"name":"decl-mcp","version":"{__version__}"}}'
        response_lines = [
            None
            if (resp := server.handle_line(line)) is None
            else resp.replace(
                raw_server_info, '"serverInfo":{"name":"decl-mcp","version":"<version>"}'
            )
            for line in (case.get("request_lines") or ())
        ]
        return {
            "name": name,
            "audit_chain_valid": verify_audit_chain(ws.audit_records()),
            "response_lines": response_lines,
        }

    raise ValueError(f"unsupported mcp case op: {op!r}")


def run_all() -> list[dict[str, Any]]:
    old_cwd = Path.cwd()
    os.chdir(ROOT)
    try:
        cases = json.loads((ROOT / "tests/mcp/cases.json").read_text(encoding="utf-8"))
        return [_run_case(c) for c in cases]
    finally:
        os.chdir(old_cwd)


if __name__ == "__main__":
    print(json.dumps(run_all(), indent=2, ensure_ascii=False))
