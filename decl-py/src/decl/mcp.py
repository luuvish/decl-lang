"""Stage 4: AI Agent Workspace, Authority & Rule-Weakening Gate, Hash-Chained Audit Trail,
LLM Tool Projections, and Transport-Neutral JSON-RPC 2.0 ``McpServerCore``.

Implements the Python port of ``decl-ts/src/mcp.ts`` and ``decl-rs/src/mcp.rs``
with zero parser, C-extension, or filesystem dependencies.
"""

from __future__ import annotations

import copy
import hashlib
import json
import math
from collections.abc import Callable, Mapping, Sequence
from typing import Any, Literal
from urllib.parse import quote, unquote

from .api import __version__ as VERSION
from .core_model import (
    CompiledModel,
    compile_model,
    core_input_json,
    core_input_value,
    core_value_to_json,
    cv,
    json_to_core_value,
    normalize_trace_path,
)
from .ir import IR_VERSION, parse_ir, serialize_ir, validate_ir_envelope
from .json_schema import from_json_schema, to_json_schema
from .schema import CompiledSchema
from .semantics import Key, json_str, parse_path, path_str
from .subsume import subsumes
from .transition import (
    CompiledTransition,
    TransitionError,
    compile_transition,
    parse_transition_ir,
    serialize_transition_ir,
)

MCP_PROTOCOL_VERSION = "2025-03-26"
MCP_LEGACY_PROTOCOL_VERSION = "2024-11-05"

ZERO_HASH = "0" * 64
SAFE_INT_MIN = -9_007_199_254_740_991
SAFE_INT_MAX = 9_007_199_254_740_991

RulePolicy = Literal["locked", "append_only", "mutable"]
DataPolicy = Literal["validate_and_evaluate", "inspect_only"]
ToolSchemaFormat = Literal["mcp", "openai", "anthropic"]
CanonicalToolName = Literal[
    "registry_list",
    "model_describe",
    "model_validate",
    "model_evaluate",
    "model_explain",
    "model_impact",
    "transition_describe",
    "transition_check",
    "transition_apply",
    "policy_register_model",
    "policy_register_transition",
    "audit_log",
]

CANONICAL_TOOL_NAMES: tuple[CanonicalToolName, ...] = (
    "registry_list",
    "model_describe",
    "model_validate",
    "model_evaluate",
    "model_explain",
    "model_impact",
    "transition_describe",
    "transition_check",
    "transition_apply",
    "policy_register_model",
    "policy_register_transition",
    "audit_log",
)

DOTTED_ALIASES: dict[str, CanonicalToolName] = {
    "registry.list": "registry_list",
    "model.describe": "model_describe",
    "model.validate": "model_validate",
    "model.evaluate": "model_evaluate",
    "model.explain": "model_explain",
    "model.impact": "model_impact",
    "transition.describe": "transition_describe",
    "transition.check": "transition_check",
    "transition.apply": "transition_apply",
    "policy.register_model": "policy_register_model",
    "policy.register_transition": "policy_register_transition",
    "audit.log": "audit_log",
}

_PATH_BEARING_ARG_KEYS = frozenset(
    {"file", "path", "source_path", "model_path", "transition_path", "uri"}
)
_UNSET = object()


def _dedupe_sorted(items: Sequence[str]) -> list[str]:
    return sorted(set(items))


def _sha256_hex(parts: Sequence[str]) -> str:
    h = hashlib.sha256()
    for p in parts:
        h.update(p.encode("utf-8"))
    return h.hexdigest()


def _is_core_value_shape(v: Any) -> bool:
    if not isinstance(v, Mapping):
        return False
    k = v.get("k")
    if k == "null":
        return True
    if k == "bool":
        return isinstance(v.get("v"), bool)
    if k == "int":
        return isinstance(v.get("v"), int) and not isinstance(v.get("v"), bool)
    if k == "float":
        return isinstance(v.get("v"), (int, float)) and not isinstance(v.get("v"), bool)
    if k == "string":
        return isinstance(v.get("v"), str)
    if k == "array":
        items = v.get("items")
        return isinstance(items, Sequence) and not isinstance(items, (str, bytes))
    if k == "object":
        entries = v.get("entries")
        return isinstance(entries, Sequence) and not isinstance(entries, (str, bytes))
    return False


def py_arg_to_core_value(v: Any) -> dict[str, Any]:
    """Convert an untagged Python host value or lossless ``CoreValue`` into a ``CoreValue``."""
    if _is_core_value_shape(v):
        return dict(v)
    if v is None:
        return cv.null()
    if isinstance(v, bool):
        return cv.bool(v)
    if isinstance(v, int):
        return cv.int(v)
    if isinstance(v, float):
        if not math.isfinite(v):
            raise ValueError("non-finite JSON number")
        clean = 0.0 if v == 0.0 else v
        return cv.float(clean)
    if isinstance(v, str):
        return cv.str(v)
    if isinstance(v, Sequence) and not isinstance(v, (bytes, bytearray)):
        return cv.arr([py_arg_to_core_value(item) for item in v])
    if isinstance(v, Mapping):
        entries: list[tuple[str, dict[str, Any]]] = []
        for k, val in v.items():
            if val is not _UNSET:
                entries.append((str(k), py_arg_to_core_value(val)))
        return cv.obj(entries)
    raise TypeError(f"unsupported argument value type: {type(v).__name__}")


js_arg_to_core_value = py_arg_to_core_value
jsArgToCoreValue = py_arg_to_core_value


def _core_value_to_host_json(v: Mapping[str, Any]) -> tuple[Any, bool]:
    k = v["k"]
    if k == "null":
        return None, False
    if k == "bool":
        return bool(v["v"]), False
    if k == "int":
        iv = int(v["v"])
        loss = iv < SAFE_INT_MIN or iv > SAFE_INT_MAX
        return iv, loss
    if k == "float":
        fv = float(v["v"])
        return (0.0 if fv == 0.0 else fv), False
    if k == "string":
        return str(v["v"]), False
    if k == "array":
        loss = False
        items: list[Any] = []
        for item in v["items"]:
            sub, sub_loss = _core_value_to_host_json(item)
            if sub_loss:
                loss = True
            items.append(sub)
        return items, loss
    if k == "object":
        loss = False
        out: dict[str, Any] = {}
        for ek, ev in v["entries"]:
            sub, sub_loss = _core_value_to_host_json(ev)
            if sub_loss:
                loss = True
            out[str(ek)] = sub
        return out, loss
    raise ValueError(f"unknown CoreValue kind: {k!r}")


def _canonical_sort_core_value(v: Mapping[str, Any]) -> dict[str, Any]:
    k = v["k"]
    if k == "array":
        return cv.arr([_canonical_sort_core_value(it) for it in v["items"]])
    if k == "object":
        sorted_entries = sorted(v["entries"], key=lambda kv: str(kv[0]))
        return cv.obj([(str(ek), _canonical_sort_core_value(ev)) for ek, ev in sorted_entries])
    return dict(v)


def _core_obj_get(obj: Mapping[str, Any] | None, key: str) -> dict[str, Any] | None:
    if obj is None or obj.get("k") != "object":
        return None
    for ek, ev in obj["entries"]:
        if ek == key:
            return dict(ev)
    return None


def _core_obj_to_map(obj: Mapping[str, Any]) -> dict[str, dict[str, Any]]:
    out: dict[str, dict[str, Any]] = {}
    if obj.get("k") != "object":
        return out
    for ek, ev in obj["entries"]:
        out[str(ek)] = ev
    return out


# ---------------- canonical fragment encoders for rule delta analysis ----------------


def _json_lit(v: Any) -> str:
    if isinstance(v, str):
        return json_str(v)
    return json.dumps(v, separators=(",", ":"), ensure_ascii=False)


def _enc_scalar_frag(s: Mapping[str, Any]) -> str:
    k = s["k"]
    if k == "null":
        return '{"k":"null"}'
    if k == "bool":
        return f'{{"k":"bool","v":{"true" if s["v"] else "false"}}}'
    return f'{{"k":{json_str(k)},"v":{_json_lit(s["v"])}}}'


def _enc_bound_frag(b: Mapping[str, Any]) -> str:
    if b["k"] == "const":
        return f'{{"k":"const","name":{json_str(b["name"])}}}'
    return f'{{"k":{json_str(b["k"])},"v":{_json_lit(b["v"])}}}'


def _enc_template_frag(parts: Sequence[Mapping[str, Any]]) -> str:
    rendered = [
        f'{{"k":"text","v":{json_str(p["v"])}}}'
        if p["k"] == "text"
        else f'{{"k":"expr","expr":{_enc_expr_frag(p["expr"])}}}'
        for p in parts
    ]
    return "[" + ",".join(rendered) + "]"


def _enc_tail_frag(t: Mapping[str, Any]) -> str:
    if t["t"] == "inline":
        return (
            f'{{"t":"inline","severity":{json_str(t["severity"])},'
            f'"template":{_enc_template_frag(t["template"])}}}'
        )
    args = ",".join(_enc_expr_frag(a) for a in t["args"])
    return f'{{"t":"ref","name":{json_str(t["name"])},"args":[{args}]}}'


def _enc_expr_frag(x: Mapping[str, Any]) -> str:
    e = x["e"]
    if e == "lit":
        return f'{{"e":"lit","value":{_enc_scalar_frag(x["value"])}}}'
    if e == "quantity":
        return f'{{"e":"quantity","num":{json_str(x["num"])},"unit":{json_str(x["unit"])}}}'
    if e == "template":
        return f'{{"e":"template","parts":{_enc_template_frag(x["parts"])}}}'
    if e in ("name", "ctx"):
        return f'{{"e":{json_str(e)},"name":{json_str(x["name"])}}}'
    if e == "referrers":
        return f'{{"e":"referrers","type":{json_str(x["type"])},"member":{json_str(x["member"])}}}'
    if e == "obj":
        entries = [
            f'{{"kind":"spread","expr":{_enc_expr_frag(en["expr"])}}}'
            if en["kind"] == "spread"
            else f'{{"kind":"kv","key":{json_str(en["key"])},"val":{_enc_expr_frag(en["val"])}}}'
            for en in x["entries"]
        ]
        return '{"e":"obj","entries":[' + ",".join(entries) + "]}"
    if e == "arr":
        items = [
            f'{{"spread":{"true" if it["spread"] else "false"},'
            f'"expr":{_enc_expr_frag(it["expr"])}}}'
            for it in x["items"]
        ]
        return '{"e":"arr","items":[' + ",".join(items) + "]}"
    if e == "comp":
        clauses = ",".join(
            f'{{"v":{json_str(c["v"])},"iter":{_enc_expr_frag(c["iter"])},'
            f'"filters":[{",".join(_enc_expr_frag(f) for f in c["filters"])}]}}'
            for c in x["clauses"]
        )
        return f'{{"e":"comp","head":{_enc_expr_frag(x["head"])},"clauses":[{clauses}]}}'
    if e == "mapcomp":
        clauses = ",".join(
            f'{{"v":{json_str(c["v"])},"iter":{_enc_expr_frag(c["iter"])},'
            f'"filters":[{",".join(_enc_expr_frag(f) for f in c["filters"])}]}}'
            for c in x["clauses"]
        )
        return (
            f'{{"e":"mapcomp","key":{_enc_expr_frag(x["key"])},'
            f'"val":{_enc_expr_frag(x["val"])},"clauses":[{clauses}]}}'
        )
    if e == "bin":
        return (
            f'{{"e":"bin","op":{json_str(x["op"])},'
            f'"l":{_enc_expr_frag(x["l"])},"r":{_enc_expr_frag(x["r"])}}}'
        )
    if e == "un":
        return f'{{"e":"un","op":{json_str(x["op"])},"x":{_enc_expr_frag(x["x"])}}}'
    if e == "if":
        return (
            f'{{"e":"if","c":{_enc_expr_frag(x["c"])},'
            f'"t":{_enc_expr_frag(x["t"])},"f":{_enc_expr_frag(x["f"])}}}'
        )
    if e == "lambda":
        params = ",".join(json_str(p) for p in x["params"])
        return f'{{"e":"lambda","params":[{params}],"body":{_enc_expr_frag(x["body"])}}}'
    if e == "call":
        args = ",".join(_enc_expr_frag(a) for a in x["args"])
        return f'{{"e":"call","fn":{_enc_expr_frag(x["fn"])},"args":[{args}]}}'
    if e == "member":
        safe = ',"safe":true' if x.get("safe") else ""
        return f'{{"e":"member","x":{_enc_expr_frag(x["x"])},"name":{json_str(x["name"])}{safe}}}'
    if e == "index":
        return f'{{"e":"index","x":{_enc_expr_frag(x["x"])},"i":{_enc_expr_frag(x["i"])}}}'
    if e == "with":
        return (
            f'{{"e":"with","base":{_enc_expr_frag(x["base"])},'
            f'"patch":{_enc_expr_frag(x["patch"])}}}'
        )
    if e == "pattern":
        return f'{{"e":"pattern","re":{json_str(x["re"])}}}'
    if e == "match":
        arms = ",".join(
            f'{{"v":{json_str(a["v"])}'
            + (f',"type":{_enc_type_frag(a["type"])}' if a.get("type") else "")
            + f',"body":{_enc_expr_frag(a["body"])}}}'
            for a in x["arms"]
        )
        return f'{{"e":"match","subject":{_enc_expr_frag(x["subject"])},"arms":[{arms}]}}'
    raise ValueError(f"unsupported expr kind: {e!r}")


def _enc_member_frag(mem: Mapping[str, Any]) -> str:
    m = mem["m"]
    if m in ("required", "optional"):
        return (
            f'{{"m":{json_str(m)},"name":{json_str(mem["name"])},'
            f'"type":{_enc_type_frag(mem["type"])}}}'
        )
    if m == "defaulted":
        return (
            f'{{"m":"defaulted","name":{json_str(mem["name"])},'
            f'"type":{_enc_type_frag(mem["type"])},"expr":{_enc_expr_frag(mem["expr"])}}}'
        )
    if m in ("derived", "hidden"):
        ty = f',"type":{_enc_type_frag(mem["type"])}' if mem.get("type") is not None else ""
        return (
            f'{{"m":{json_str(m)},"name":{json_str(mem["name"])}{ty},'
            f'"expr":{_enc_expr_frag(mem["expr"])}}}'
        )
    if m == "context":
        return (
            f'{{"m":"context","variable":{json_str(mem["variable"])},'
            f'"type":{_enc_type_frag(mem["type"])}}}'
        )
    if m == "assert":
        tail = f',"tail":{_enc_tail_frag(mem["tail"])}' if mem.get("tail") is not None else ""
        return (
            f'{{"m":"assert","name":{json_str(mem["name"])},'
            f'"cond":{_enc_expr_frag(mem["cond"])}{tail}}}'
        )
    if m == "when":
        body = ",".join(_enc_member_frag(b) for b in mem["body"])
        return f'{{"m":"when","cond":{_enc_expr_frag(mem["cond"])},"body":[{body}]}}'
    raise ValueError(f"unsupported member kind: {m!r}")


def _enc_type_frag(t: Mapping[str, Any]) -> str:
    k = t["k"]
    if k == "prim":
        return f'{{"k":"prim","name":{json_str(t["name"])}}}'
    if k == "lit":
        return f'{{"k":"lit","value":{_enc_scalar_frag(t["value"])}}}'
    if k == "range":
        excl = "true" if t.get("excl") else "false"
        return (
            f'{{"k":"range","lo":{_enc_bound_frag(t["lo"])},'
            f'"hi":{_enc_bound_frag(t["hi"])},"excl":{excl}}}'
        )
    if k == "pattern":
        return f'{{"k":"pattern","re":{json_str(t["re"])}}}'
    if k == "record":
        mems = ",".join(_enc_member_frag(m) for m in t["members"])
        is_open = "true" if t.get("open") else "false"
        return f'{{"k":"record","members":[{mems}],"open":{is_open}}}'
    if k == "map":
        return f'{{"k":"map","key":{_enc_type_frag(t["key"])},"val":{_enc_type_frag(t["val"])}}}'
    if k == "array":
        lo = f',"lo":{_enc_bound_frag(t["lo"])}' if t.get("lo") else ""
        hi = f',"hi":{_enc_bound_frag(t["hi"])}' if t.get("hi") else ""
        excl = ',"excl":true' if t.get("excl") else ""
        return f'{{"k":"array","elem":{_enc_type_frag(t["elem"])}{lo}{hi}{excl}}}'
    if k in ("union", "isect"):
        arms = ",".join(_enc_type_frag(a) for a in t["arms"])
        return f'{{"k":{json_str(k)},"arms":[{arms}]}}'
    if k == "func":
        params = ",".join(_enc_type_frag(p) for p in t["params"])
        return f'{{"k":"func","params":[{params}],"ret":{_enc_type_frag(t["ret"])}}}'
    if k == "named":
        args = ",".join(_enc_type_frag(a) for a in t["args"])
        preds_list = t.get("preds") or []
        preds = (
            f',"preds":[{",".join(_enc_expr_frag(p) for p in preds_list)}]' if preds_list else ""
        )
        ext = f',"ext":{_enc_type_frag(t["ext"])}' if t.get("ext") else ""
        return f'{{"k":"named","name":{json_str(t["name"])},"args":[{args}]{preds}{ext}}}'
    raise ValueError(f"unsupported type kind: {k!r}")


def _sev_rank(s: str) -> int:
    if s == "error":
        return 3
    if s == "warn":
        return 2
    return 1


def _expr_contains_conjunct(haystack: Mapping[str, Any], needle_canon: str) -> bool:
    if _enc_expr_frag(haystack) == needle_canon:
        return True
    if haystack.get("e") == "bin" and haystack.get("op") == "&&":
        return _expr_contains_conjunct(haystack["l"], needle_canon) or _expr_contains_conjunct(
            haystack["r"], needle_canon
        )
    return False


def _resolve_tail_severity(tail: Mapping[str, Any] | None, diag_sev: Mapping[str, str]) -> str:
    if not tail:
        return "error"
    if tail["t"] == "inline":
        return str(tail["severity"])
    return str(diag_sev.get(tail["name"], "error"))


def _extract_facts_from_members(
    members: Sequence[Mapping[str, Any]],
    scope_path: str,
    diag_sev: Mapping[str, str],
    out: dict[str, Any],
) -> None:
    constraints: dict[str, dict[str, Any]] = out["constraints"]
    for mem in members:
        m = mem["m"]
        if m in ("required", "optional", "defaulted", "derived", "hidden"):
            if mem.get("type") is not None:
                _extract_facts_from_type(mem["type"], f"{scope_path}.{mem['name']}", diag_sev, out)
        elif m == "assert":
            cid = f"{scope_path}#assert:{mem['name']}"
            constraints[cid] = {
                "id": cid,
                "cond": mem["cond"],
                "cond_json": _enc_expr_frag(mem["cond"]),
                "severity": _resolve_tail_severity(mem.get("tail"), diag_sev),
            }
        elif m == "when":
            cond_canon = _enc_expr_frag(mem["cond"])
            when_id = f"{scope_path}#when:{cond_canon}"
            constraints[when_id] = {
                "id": when_id,
                "cond": mem["cond"],
                "cond_json": cond_canon,
                "severity": "error",
            }
            _extract_facts_from_members(
                mem["body"], f"{scope_path}@when({cond_canon})", diag_sev, out
            )


def _extract_facts_from_type(
    ty: Mapping[str, Any],
    scope_path: str,
    diag_sev: Mapping[str, str],
    out: dict[str, Any],
) -> None:
    k = ty["k"]
    if k == "record":
        if ty.get("open"):
            out["open_records"].add(scope_path)
        else:
            out["closed_records"].add(scope_path)
        _extract_facts_from_members(ty["members"], scope_path, diag_sev, out)
    elif k == "array":
        _extract_facts_from_type(ty["elem"], f"{scope_path}[]", diag_sev, out)
    elif k == "map":
        _extract_facts_from_type(ty["key"], f"{scope_path}<key>", diag_sev, out)
        _extract_facts_from_type(ty["val"], f"{scope_path}<val>", diag_sev, out)
    elif k in ("union", "isect"):
        for idx, arm in enumerate(ty["arms"]):
            _extract_facts_from_type(arm, f"{scope_path}[{k}:{idx}]", diag_sev, out)
    elif k == "func":
        for idx, p in enumerate(ty["params"]):
            _extract_facts_from_type(p, f"{scope_path}(arg{idx})", diag_sev, out)
        _extract_facts_from_type(ty["ret"], f"{scope_path}(ret)", diag_sev, out)
    elif k == "named":
        for idx, a in enumerate(ty["args"]):
            _extract_facts_from_type(a, f"{scope_path}<arg{idx}>", diag_sev, out)
        for p in ty.get("preds") or ():
            p_canon = _enc_expr_frag(p)
            p_id = f"{scope_path}#pred:{p_canon}"
            out["constraints"][p_id] = {
                "id": p_id,
                "cond": p,
                "cond_json": p_canon,
                "severity": "error",
            }
        if ty.get("ext") is not None:
            _extract_facts_from_type(ty["ext"], scope_path, diag_sev, out)


def _collect_model_facts(env: Mapping[str, Any]) -> dict[str, Any]:
    diag_sev: dict[str, str] = {}
    for mod in env["modules"]:
        for decl in mod["declarations"]:
            if decl["d"] == "diagnostic":
                diag_sev[decl["name"]] = decl["severity"]
    out: dict[str, Any] = {
        "diagnostics": diag_sev,
        "constraints": {},
        "closed_records": set(),
        "open_records": set(),
    }
    for mod in env["modules"]:
        mid = mod["id"]
        for decl in mod["declarations"]:
            dk = decl["d"]
            if dk == "type":
                _extract_facts_from_type(decl["type"], f"{mid}:type:{decl['name']}", diag_sev, out)
                if decl.get("tail") is not None:
                    cid = f"{mid}:type:{decl['name']}#tail"
                    out["constraints"][cid] = {
                        "id": cid,
                        "cond": {"e": "lit", "value": {"k": "bool", "v": True}},
                        "cond_json": '{"e":"lit","value":{"k":"bool","v":true}}',
                        "severity": _resolve_tail_severity(decl["tail"], diag_sev),
                    }
            elif dk == "input":
                _extract_facts_from_type(decl["type"], f"{mid}:input:{decl['name']}", diag_sev, out)
            elif dk == "output":
                _extract_facts_from_type(
                    decl["type"], f"{mid}:output:{decl['name']}", diag_sev, out
                )
    return out


def _compare_constraint_maps(
    prev_map: Mapping[str, dict[str, Any]],
    next_map: Mapping[str, dict[str, Any]],
    delta: dict[str, Any],
) -> None:
    keys = _dedupe_sorted([*prev_map.keys(), *next_map.keys()])
    for cid in keys:
        prev = prev_map.get(cid)
        nxt = next_map.get(cid)
        if prev is not None and nxt is None:
            delta["removed_constraints"].append(cid)
            continue
        if prev is None and nxt is not None:
            delta["added_constraints"].append(cid)
            continue
        if prev is not None and nxt is not None:
            if _sev_rank(nxt["severity"]) < _sev_rank(prev["severity"]):
                delta["downgraded_severities"].append(
                    {"id": cid, "from": prev["severity"], "to": nxt["severity"]}
                )
            if prev["cond_json"] != nxt["cond_json"]:
                if _expr_contains_conjunct(nxt["cond"], prev["cond_json"]):
                    delta["added_constraints"].append(f"{cid}[conjunct]")
                else:
                    delta["removed_constraints"].append(f"{cid}[modified]")


def _finalize_rule_delta(delta: dict[str, Any]) -> dict[str, Any]:
    reasons = _dedupe_sorted(delta["reasons"])
    added_constraints = _dedupe_sorted(delta["added_constraints"])
    removed_constraints = _dedupe_sorted(delta["removed_constraints"])
    seen: set[tuple[str, str, str]] = set()
    downgraded_raw: list[dict[str, str]] = []
    for item in delta["downgraded_severities"]:
        key = (item["id"], item["from"], item["to"])
        if key not in seen:
            seen.add(key)
            downgraded_raw.append({"id": item["id"], "from": item["from"], "to": item["to"]})
    downgraded_raw.sort(key=lambda d: d["id"])
    loosened_frames = _dedupe_sorted(delta["loosened_frames"])
    removed_identities = _dedupe_sorted(delta["removed_identities"])
    added_extensions = _dedupe_sorted(delta["added_extensions"])
    rule_weakened = bool(
        reasons
        or removed_constraints
        or downgraded_raw
        or loosened_frames
        or removed_identities
        or added_extensions
    )
    return {
        "rule_weakened": rule_weakened,
        "reasons": reasons,
        "added_constraints": added_constraints,
        "removed_constraints": removed_constraints,
        "downgraded_severities": downgraded_raw,
        "loosened_frames": loosened_frames,
        "removed_identities": removed_identities,
        "added_extensions": added_extensions,
    }


def _empty_delta() -> dict[str, Any]:
    return {
        "rule_weakened": False,
        "reasons": [],
        "added_constraints": [],
        "removed_constraints": [],
        "downgraded_severities": [],
        "loosened_frames": [],
        "removed_identities": [],
        "added_extensions": [],
    }


def compute_model_rule_delta(prev: Mapping[str, Any], nxt: Mapping[str, Any]) -> dict[str, Any]:
    """Compare two ``decl-ir/v1`` envelopes and detect structural or semantic rule weakening."""
    delta = _empty_delta()
    prev_ext = set(prev.get("extensions") or ())
    for ext in nxt.get("extensions") or ():
        if ext not in prev_ext:
            delta["added_extensions"].append(ext)
    if delta["added_extensions"]:
        exts_str = ", ".join(_dedupe_sorted(delta["added_extensions"]))
        delta["reasons"].append(f"added non-portable extensions: {exts_str}")

    prev_facts = _collect_model_facts(prev)
    next_facts = _collect_model_facts(nxt)

    next_mods_by_id = {m["id"]: m for m in nxt["modules"]}
    for mod in prev["modules"]:
        mid = mod["id"]
        next_mod = next_mods_by_id.get(mid)
        for decl in mod["declarations"]:
            if decl["d"] != "diagnostic":
                continue
            key = f"{mid}:{decl['name']}"
            next_diag = (
                next(
                    (
                        d
                        for d in next_mod["declarations"]
                        if d["d"] == "diagnostic" and d["name"] == decl["name"]
                    ),
                    None,
                )
                if next_mod is not None
                else None
            )
            if next_diag is not None and _sev_rank(next_diag["severity"]) < _sev_rank(
                decl["severity"]
            ):
                delta["downgraded_severities"].append(
                    {
                        "id": f"diagnostic:{key}",
                        "from": decl["severity"],
                        "to": next_diag["severity"],
                    }
                )

    _compare_constraint_maps(prev_facts["constraints"], next_facts["constraints"], delta)

    for closed_path in prev_facts["closed_records"]:
        if closed_path in next_facts["open_records"]:
            delta["reasons"].append(f"opened closed record at {closed_path}")

    prev_compiled = compile_model(dict(prev), allow_extensions=list(prev.get("extensions") or ()))
    next_compiled = compile_model(dict(nxt), allow_extensions=list(nxt.get("extensions") or ()))
    if (
        prev_compiled["ok"]
        and prev_compiled["model"] is not None
        and next_compiled["ok"]
        and next_compiled["model"] is not None
    ):
        prev_env = prev_compiled["model"].linked_entry.env
        next_env = next_compiled["model"].linked_entry.env
        for tname, tdef in prev_env.type_asts.items():
            if tdef.get("params"):
                continue
            next_def = next_env.type_asts.get(tname)
            if next_def is None:
                delta["reasons"].append(f"removed declaration: type {tname}")
                continue
            prev_rt = prev_env.resolve({"k": "named", "name": tname, "args": []})
            next_rt = next_env.resolve({"k": "named", "name": tname, "args": []})
            if not subsumes(next_env, next_rt, prev_rt):
                delta["reasons"].append(f"widened type: type {tname}")

        for iname, inp in prev_env.inputs.items():
            next_inp = next_env.inputs.get(iname)
            if next_inp is None:
                delta["reasons"].append(f"removed declaration: input {iname}")
                continue
            prev_rt = prev_env.resolve(inp["type"])
            next_rt = next_env.resolve(next_inp["type"])
            if not subsumes(next_env, next_rt, prev_rt):
                delta["reasons"].append(f"widened type: input {iname}")

    return _finalize_rule_delta(delta)


computeModelRuleDelta = compute_model_rule_delta


def _merge_rule_delta_into(
    target: dict[str, Any], src: Mapping[str, Any], prefix: str | None = None
) -> None:
    def tag(s: str) -> str:
        return f"{prefix}:{s}" if prefix else s

    for r in src["reasons"]:
        target["reasons"].append(tag(r))
    for c in src["added_constraints"]:
        target["added_constraints"].append(tag(c))
    for c in src["removed_constraints"]:
        target["removed_constraints"].append(tag(c))
    for d in src["downgraded_severities"]:
        target["downgraded_severities"].append(
            {"id": tag(d["id"]), "from": d["from"], "to": d["to"]}
        )
    for f_item in src["loosened_frames"]:
        target["loosened_frames"].append(tag(f_item))
    for i_item in src["removed_identities"]:
        target["removed_identities"].append(tag(i_item))
    for e_item in src["added_extensions"]:
        target["added_extensions"].append(e_item)


def _enc_identity_key(ident: Mapping[str, Any]) -> str:
    obj: dict[str, Any] = {
        "type": ident["type"],
        "key": ident["key"],
        "scope": ident["scope"],
    }
    if ident.get("separator") is not None:
        obj["separator"] = ident["separator"]
    return json.dumps(obj, separators=(",", ":"), ensure_ascii=False)


def _extract_diag_sev_from_decls(decls: Sequence[Mapping[str, Any]]) -> dict[str, str]:
    out: dict[str, str] = {}
    for d in decls:
        if d.get("d") == "diagnostic":
            out[d["name"]] = d["severity"]
    return out


def _entity_invariant_map(
    items: Sequence[Mapping[str, Any]], diag_sev: Mapping[str, str]
) -> dict[str, dict[str, Any]]:
    out: dict[str, dict[str, Any]] = {}
    for inv in items:
        key = f"entity_invariant:{inv['type']}.{inv['name']}"
        sev = inv.get("severity") or _resolve_tail_severity(inv.get("tail"), diag_sev)
        out[key] = {"inv": inv, "severity": str(sev)}
    return out


def _compare_frame_policy(
    tr_name: str,
    prev_frame: Mapping[str, Any] | None,
    next_frame: Mapping[str, Any] | None,
    delta: dict[str, Any],
) -> None:
    if prev_frame is None:
        return
    if next_frame is None:
        delta["loosened_frames"].append(f"{tr_name}:removed_frame")
        return
    if (
        prev_frame.get("default") == "preserve_unmentioned"
        and next_frame.get("default") == "allow_all"
    ):
        delta["loosened_frames"].append(f"{tr_name}:default_allow_all")

    prev_mut: dict[str, dict[str, Any]] = {}
    for r in prev_frame.get("mutable_entities") or ():
        prev_mut[r["type"]] = {
            "keys": _enc_expr_frag(r["keys_expr"]) if r.get("keys_expr") is not None else None,
            "fields": set(r["fields"]) if r.get("fields") is not None else None,
        }
    next_mut: dict[str, dict[str, Any]] = {}
    for r in next_frame.get("mutable_entities") or ():
        next_mut[r["type"]] = {
            "keys": _enc_expr_frag(r["keys_expr"]) if r.get("keys_expr") is not None else None,
            "fields": set(r["fields"]) if r.get("fields") is not None else None,
        }

    for ent_type, next_rule in next_mut.items():
        prev_rule = prev_mut.get(ent_type)
        if prev_rule is None:
            delta["loosened_frames"].append(f"{tr_name}:mutable_entities:{ent_type}")
            continue
        if prev_rule["keys"] is not None and next_rule["keys"] != prev_rule["keys"]:
            delta["loosened_frames"].append(f"{tr_name}:mutable_entities:{ent_type}:keys")
        if prev_rule["fields"] is not None:
            if next_rule["fields"] is None:
                delta["loosened_frames"].append(f"{tr_name}:mutable_entities:{ent_type}:fields")
            else:
                for fld in next_rule["fields"]:
                    if fld not in prev_rule["fields"]:
                        delta["loosened_frames"].append(
                            f"{tr_name}:mutable_entities:{ent_type}:field:{fld}"
                        )

    prev_allow_add = set(prev_frame.get("allow_add") or ())
    for t in next_frame.get("allow_add") or ():
        if t not in prev_allow_add:
            delta["loosened_frames"].append(f"{tr_name}:allow_add:{t}")
    prev_allow_rem = set(prev_frame.get("allow_remove") or ())
    for t in next_frame.get("allow_remove") or ():
        if t not in prev_allow_rem:
            delta["loosened_frames"].append(f"{tr_name}:allow_remove:{t}")
    next_forbid_add = set(next_frame.get("forbid_add") or ())
    for t in prev_frame.get("forbid_add") or ():
        if t not in next_forbid_add:
            delta["loosened_frames"].append(f"{tr_name}:forbid_add:{t}")
    next_forbid_rem = set(next_frame.get("forbid_remove") or ())
    for t in prev_frame.get("forbid_remove") or ():
        if t not in next_forbid_rem:
            delta["loosened_frames"].append(f"{tr_name}:forbid_remove:{t}")


def compute_transition_rule_delta(
    prev: Mapping[str, Any], nxt: Mapping[str, Any]
) -> dict[str, Any]:
    """Compare two ``transition-ir/v1`` envelopes and detect rule weakening."""
    delta = _empty_delta()
    _merge_rule_delta_into(
        delta, compute_model_rule_delta(prev["state_model"], nxt["state_model"]), "state"
    )
    if prev.get("event_model") is not None and nxt.get("event_model") is not None:
        _merge_rule_delta_into(
            delta, compute_model_rule_delta(prev["event_model"], nxt["event_model"]), "event"
        )
    elif prev.get("event_model") is not None and nxt.get("event_model") is None:
        delta["reasons"].append("removed event_model")

    prev_exts = set(prev.get("extensions") or ())
    for ext in nxt.get("extensions") or ():
        if ext not in prev_exts:
            delta["added_extensions"].append(ext)
    if delta["added_extensions"]:
        exts_str = ", ".join(_dedupe_sorted(delta["added_extensions"]))
        delta["reasons"].append(f"added non-portable extensions: {exts_str}")

    next_id_map = {id_spec["type"]: id_spec for id_spec in nxt.get("identities") or ()}
    for prev_id in prev.get("identities") or ():
        next_id = next_id_map.get(prev_id["type"])
        if next_id is None or _enc_identity_key(prev_id) != _enc_identity_key(next_id):
            delta["removed_identities"].append(prev_id["type"])

    prev_diag_sev = _extract_diag_sev_from_decls(prev.get("diagnostics") or ())
    next_diag_sev = _extract_diag_sev_from_decls(nxt.get("diagnostics") or ())
    for dname, prev_sev in prev_diag_sev.items():
        next_sev = next_diag_sev.get(dname)
        if next_sev is not None and _sev_rank(next_sev) < _sev_rank(prev_sev):
            delta["downgraded_severities"].append(
                {"id": f"diagnostic:{dname}", "from": prev_sev, "to": next_sev}
            )

    prev_ei = _entity_invariant_map(prev.get("entity_invariants") or (), prev_diag_sev)
    next_ei = _entity_invariant_map(nxt.get("entity_invariants") or (), next_diag_sev)
    for key in _dedupe_sorted([*prev_ei.keys(), *next_ei.keys()]):
        p = prev_ei.get(key)
        n = next_ei.get(key)
        if p is not None and n is None:
            delta["removed_constraints"].append(key)
            continue
        if p is None and n is not None:
            delta["added_constraints"].append(key)
            continue
        if p is not None and n is not None:
            if _sev_rank(n["severity"]) < _sev_rank(p["severity"]):
                delta["downgraded_severities"].append(
                    {"id": key, "from": p["severity"], "to": n["severity"]}
                )
            p_inv = p["inv"]
            n_inv = n["inv"]
            if p_inv["kind"] != n_inv["kind"]:
                delta["removed_constraints"].append(f"{key}[modified]")
            elif p_inv["kind"] == "immutable":
                next_fields = set(n_inv["fields"])
                prev_fields = set(p_inv["fields"])
                if any(f not in next_fields for f in p_inv["fields"]):
                    delta["removed_constraints"].append(f"{key}[fields]")
                elif any(f not in prev_fields for f in n_inv["fields"]):
                    delta["added_constraints"].append(f"{key}[fields]")
            elif p_inv["kind"] == "monotonic":
                if p_inv["field"] != n_inv["field"] or p_inv["direction"] != n_inv["direction"]:
                    delta["removed_constraints"].append(f"{key}[modified]")
            elif p_inv["kind"] in ("on_matched", "on_added", "on_removed"):
                p_cond = _enc_expr_frag(p_inv["cond"])
                n_cond = _enc_expr_frag(n_inv["cond"])
                if p_cond != n_cond:
                    if _expr_contains_conjunct(n_inv["cond"], p_cond):
                        delta["added_constraints"].append(f"{key}[conjunct]")
                    else:
                        delta["removed_constraints"].append(f"{key}[modified]")

    prev_state_facts: dict[str, Any] = {
        "diagnostics": prev_diag_sev,
        "constraints": {},
        "closed_records": set(),
        "open_records": set(),
    }
    next_state_facts: dict[str, Any] = {
        "diagnostics": next_diag_sev,
        "constraints": {},
        "closed_records": set(),
        "open_records": set(),
    }
    _extract_facts_from_members(
        prev.get("state_invariants") or (), "state_invariant", prev_diag_sev, prev_state_facts
    )
    _extract_facts_from_members(
        nxt.get("state_invariants") or (), "state_invariant", next_diag_sev, next_state_facts
    )
    _compare_constraint_maps(
        prev_state_facts["constraints"], next_state_facts["constraints"], delta
    )

    next_tr_map = {t["name"]: t for t in nxt.get("transitions") or ()}
    for prev_tr in prev.get("transitions") or ():
        tr_name = prev_tr["name"]
        next_tr = next_tr_map.get(tr_name)
        if next_tr is None:
            continue
        pre_prev: dict[str, Any] = {
            "diagnostics": prev_diag_sev,
            "constraints": {},
            "closed_records": set(),
            "open_records": set(),
        }
        pre_next: dict[str, Any] = {
            "diagnostics": next_diag_sev,
            "constraints": {},
            "closed_records": set(),
            "open_records": set(),
        }
        _extract_facts_from_members(
            prev_tr.get("preconditions") or (),
            f"transition:{tr_name}.pre",
            prev_diag_sev,
            pre_prev,
        )
        _extract_facts_from_members(
            next_tr.get("preconditions") or (),
            f"transition:{tr_name}.pre",
            next_diag_sev,
            pre_next,
        )
        _compare_constraint_maps(pre_prev["constraints"], pre_next["constraints"], delta)

        post_prev: dict[str, Any] = {
            "diagnostics": prev_diag_sev,
            "constraints": {},
            "closed_records": set(),
            "open_records": set(),
        }
        post_next: dict[str, Any] = {
            "diagnostics": next_diag_sev,
            "constraints": {},
            "closed_records": set(),
            "open_records": set(),
        }
        _extract_facts_from_members(
            prev_tr.get("postconditions") or (),
            f"transition:{tr_name}.post",
            prev_diag_sev,
            post_prev,
        )
        _extract_facts_from_members(
            next_tr.get("postconditions") or (),
            f"transition:{tr_name}.post",
            next_diag_sev,
            post_next,
        )
        _compare_constraint_maps(post_prev["constraints"], post_next["constraints"], delta)

        if prev_tr.get("event_type") and not next_tr.get("event_type"):
            delta["reasons"].append(f"removed event_type on transition {tr_name}")
        _compare_frame_policy(tr_name, prev_tr.get("frame"), next_tr.get("frame"), delta)

    return _finalize_rule_delta(delta)


computeTransitionRuleDelta = compute_transition_rule_delta


def compute_rule_delta(prev: Mapping[str, Any], nxt: Mapping[str, Any]) -> dict[str, Any]:
    """Dispatch ``compute_rule_delta`` uniformly for model or transition IR envelopes."""
    prev_is_tr = "transition_ir_version" in prev
    next_is_tr = "transition_ir_version" in nxt
    if prev_is_tr and next_is_tr:
        return compute_transition_rule_delta(prev, nxt)
    if not prev_is_tr and not next_is_tr:
        return compute_model_rule_delta(prev, nxt)
    raise ValueError("computeRuleDelta cannot compare a model envelope with a transition envelope")


computeRuleDelta = compute_rule_delta


# ---------------- audit serialization & chain verification ----------------


def _rule_delta_to_core_value(d: Mapping[str, Any]) -> dict[str, Any]:
    return cv.obj(
        [
            ("rule_weakened", cv.bool(bool(d["rule_weakened"]))),
            ("reasons", cv.arr([cv.str(s) for s in d["reasons"]])),
            ("added_constraints", cv.arr([cv.str(s) for s in d["added_constraints"]])),
            ("removed_constraints", cv.arr([cv.str(s) for s in d["removed_constraints"]])),
            (
                "downgraded_severities",
                cv.arr(
                    [
                        cv.obj(
                            [
                                ("id", cv.str(it["id"])),
                                ("from", cv.str(it["from"])),
                                ("to", cv.str(it["to"])),
                            ]
                        )
                        for it in d["downgraded_severities"]
                    ]
                ),
            ),
            ("loosened_frames", cv.arr([cv.str(s) for s in d["loosened_frames"]])),
            ("removed_identities", cv.arr([cv.str(s) for s in d["removed_identities"]])),
            ("added_extensions", cv.arr([cv.str(s) for s in d["added_extensions"]])),
        ]
    )


def _audit_record_preimage_entries(r: Mapping[str, Any]) -> list[tuple[str, dict[str, Any]]]:
    entries: list[tuple[str, dict[str, Any]]] = [
        ("seq", cv.int(int(r["seq"]))),
        ("action", cv.str(r["action"])),
        ("tool", cv.str(r["tool"])),
    ]
    if r.get("target_id") is not None:
        entries.append(("target_id", cv.str(r["target_id"])))
    entries.append(("status", cv.str(r["status"])))
    if r.get("auth_code") is not None:
        entries.append(("auth_code", cv.str(r["auth_code"])))
    if r.get("prev_artifact_sha256") is not None:
        entries.append(("prev_artifact_sha256", cv.str(r["prev_artifact_sha256"])))
    if r.get("artifact_sha256") is not None:
        entries.append(("artifact_sha256", cv.str(r["artifact_sha256"])))
    entries.append(("args_sha256", cv.str(r["args_sha256"])))
    entries.append(("result_ok", cv.bool(bool(r["result_ok"]))))
    if r.get("rule_delta") is not None:
        entries.append(("rule_delta", _rule_delta_to_core_value(r["rule_delta"])))
    entries.append(("prev_entry_hash", cv.str(r["prev_entry_hash"])))
    return entries


def _audit_record_to_core_value(r: Mapping[str, Any]) -> dict[str, Any]:
    entries = _audit_record_preimage_entries(r)
    entries.append(("entry_hash", cv.str(r["entry_hash"])))
    return cv.obj(entries)


def verify_audit_chain(records: Sequence[Mapping[str, Any]]) -> bool:
    """Verify an ordered hash-chained audit record sequence from ``seq = 0``."""
    prev_hash = ZERO_HASH
    for idx, rec in enumerate(records):
        if rec.get("seq") != idx:
            return False
        if rec.get("prev_entry_hash") != prev_hash:
            return False
        preimage = core_value_to_json(cv.obj(_audit_record_preimage_entries(rec)))
        expected = _sha256_hex([preimage])
        if rec.get("entry_hash") != expected:
            return False
        prev_hash = str(rec["entry_hash"])
    return True


verifyAuditChain = verify_audit_chain


# ---------------- policy & security helpers ----------------


def _resolve_policy(p: Mapping[str, Any] | None = None) -> dict[str, Any]:
    pol = p or {}
    ext = pol.get("extension_policy") or {}
    sec = pol.get("secret_policy") or {}
    return {
        "rule_policy": str(pol.get("rule_policy") or "locked"),
        "forbid_rule_weakening": (
            bool(pol["forbid_rule_weakening"])
            if pol.get("forbid_rule_weakening") is not None
            else True
        ),
        "advertise_locked_policy_tools": (
            bool(pol["advertise_locked_policy_tools"])
            if pol.get("advertise_locked_policy_tools") is not None
            else False
        ),
        "data_policy": str(pol.get("data_policy") or "validate_and_evaluate"),
        "extension_policy": {
            "allow_non_portable": bool(ext.get("allow_non_portable", False)),
            "allowed_extensions": sorted(str(x) for x in (ext.get("allowed_extensions") or ())),
        },
        "secret_policy": {
            "allow_dynamic_files": bool(sec.get("allow_dynamic_files", False)),
            "allowed_roots": sorted(str(x) for x in (sec.get("allowed_roots") or ())),
            "redact_paths": sorted(str(x) for x in (sec.get("redact_paths") or ())),
        },
    }


def _collect_member_kind_index(summary: Mapping[str, Any]) -> dict[str, dict[str, str]]:
    out: dict[str, dict[str, str]] = {}
    for mod in summary.get("modules") or ():
        for t in mod.get("types") or ():
            t_map = out.setdefault(t["name"], {})
            for m in t.get("members") or ():
                if m["kind"] in ("required", "optional", "defaulted", "derived", "hidden"):
                    t_map[m["name"]] = m["kind"]
    return out


def _find_sole_input_name(summary: Mapping[str, Any]) -> str | None:
    names: list[str] = []
    for mod in summary.get("modules") or ():
        for inp in mod.get("inputs") or ():
            names.append(inp["name"])
    return names[0] if len(names) == 1 else None


def _collect_ir_extensions(env: Mapping[str, Any]) -> list[str]:
    if "transition_ir_version" in env:
        sm = env.get("state_model") or {}
        em = env.get("event_model") or {}
        return _dedupe_sorted(
            [
                *(env.get("extensions") or ()),
                *(sm.get("extensions") or ()),
                *(em.get("extensions") or ()),
            ]
        )
    return _dedupe_sorted(list(env.get("extensions") or ()))


def _check_extension_policy(
    extensions: Sequence[str], policy: Mapping[str, Any]
) -> tuple[bool, str | None]:
    if not extensions:
        return True, None
    if not policy["allow_non_portable"]:
        return (
            False,
            f"non-portable extension(s) rejected by extension_policy: {', '.join(extensions)}",
        )
    allowed = set(policy["allowed_extensions"])
    denied = [e for e in extensions if e not in allowed]
    if denied:
        return False, f"extension(s) not in allowed_extensions: {', '.join(denied)}"
    return True, None


def _scan_env_directives(val: Mapping[str, Any]) -> str | None:
    k = val["k"]
    if k == "string":
        lower = str(val["v"]).strip().lower()
        if lower.startswith("$env:") or lower.startswith("env://"):
            return f"environment/secret directive in tool argument is forbidden: {val['v']}"
        return None
    if k == "array":
        for it in val["items"]:
            hit = _scan_env_directives(it)
            if hit is not None:
                return hit
        return None
    if k == "object":
        for _, ev in val["entries"]:
            hit = _scan_env_directives(ev)
            if hit is not None:
                return hit
        return None
    return None


def _check_secret_policy(
    args_core: Mapping[str, Any], policy: Mapping[str, Any]
) -> tuple[bool, str | None]:
    env_hit = _scan_env_directives(args_core)
    if env_hit is not None:
        return False, env_hit
    if args_core["k"] == "object":
        for k, v in args_core["entries"]:
            if k not in _PATH_BEARING_ARG_KEYS or v["k"] != "string" or not v["v"]:
                continue
            path_val = str(v["v"])
            if not policy["allow_dynamic_files"]:
                return False, f'dynamic host path argument "{k}" denied by secret_policy'
            if ".." in path_val:
                return False, f'path traversal in "{k}" denied by secret_policy'
            roots = policy["allowed_roots"]
            in_root = bool(roots) and any(
                path_val == root or path_val.startswith(root if root.endswith("/") else f"{root}/")
                for root in roots
            )
            if not in_root:
                return False, f'host path in "{k}" is outside secret_policy.allowed_roots'
            if any(
                path_val == rp or path_val.startswith(f"{rp}/") for rp in policy["redact_paths"]
            ):
                return False, f'host path in "{k}" matches secret_policy.redact_paths'
    return True, None


def _split_redact_segs(s: str) -> list[str] | None:
    out: list[str] = []
    i = 0
    if s.startswith("$."):
        out.append("$")
        i = 2
    elif s == "$":
        return ["$"]
    elif s.startswith("$["):
        out.append("$")
        i = 1
    while i < len(s):
        if s[i] == ".":
            i += 1
            continue
        if s[i] == "[":
            j = s.find("]", i)
            if j < 0:
                return None
            inner = s[i + 1 : j]
            if inner.startswith('"') and inner.endswith('"'):
                try:
                    inner = str(json.loads(inner))
                except Exception:
                    return None
            out.append(inner)
            i = j + 1
            continue
        next_dot = s.find(".", i)
        next_brk = s.find("[", i)
        if next_dot >= 0 and next_brk >= 0:
            end = min(next_dot, next_brk)
        elif next_dot >= 0:
            end = next_dot
        elif next_brk >= 0:
            end = next_brk
        else:
            end = len(s)
        if end == i:
            return None
        out.append(s[i:end])
        i = end
    return out


def _redact_pattern_matches(pattern: str, path: str) -> bool:
    if pattern == path:
        return True
    if path.startswith(f"{pattern}.") or path.startswith(f"{pattern}["):
        return True
    if "*" not in pattern:
        return False
    p_segs = _split_redact_segs(pattern)
    c_segs = _split_redact_segs(path)
    if p_segs is None or c_segs is None or len(p_segs) > len(c_segs):
        return False
    for p_seg, c_seg in zip(p_segs, c_segs[: len(p_segs)], strict=True):
        if p_seg == "*":
            continue
        if p_seg != c_seg:
            return False
    return True


def _redact_core_value(
    val: dict[str, Any],
    segs: list[Any],
    redact_patterns: Sequence[str],
    out_paths: set[str],
) -> dict[str, Any]:
    if not redact_patterns:
        return val
    p = path_str(segs)
    if any(_redact_pattern_matches(pat, p) for pat in redact_patterns):
        out_paths.add(p)
        return cv.str("[REDACTED]")
    k = val["k"]
    if k == "array":
        return cv.arr(
            [
                _redact_core_value(it, [*segs, idx], redact_patterns, out_paths)
                for idx, it in enumerate(val["items"])
            ]
        )
    if k == "object":
        return cv.obj(
            [
                (str(ek), _redact_core_value(ev, [*segs, str(ek)], redact_patterns, out_paths))
                for ek, ev in val["entries"]
            ]
        )
    return val


# ---------------- canonical CoreValue encoders for tool outputs ----------------


def _core_diag_to_agent_diag(d: Mapping[str, Any]) -> dict[str, Any]:
    out: dict[str, Any] = {"file": d["file"]}
    if d.get("code") is not None:
        out["code"] = d["code"]
    if d.get("id") is not None:
        out["id"] = d["id"]
    out["severity"] = d["severity"]
    out["message"] = d["message"]
    out["path"] = d["path"]
    if d.get("location") is not None:
        out["location"] = d["location"]
    return out


def _agent_diag_to_core_value(d: Mapping[str, Any]) -> dict[str, Any]:
    entries: list[tuple[str, dict[str, Any]]] = [("file", cv.str(d["file"]))]
    if d.get("code") is not None:
        entries.append(("code", cv.str(d["code"])))
    if d.get("id") is not None:
        entries.append(("id", cv.str(d["id"])))
    entries.append(("severity", cv.str(d["severity"])))
    entries.append(("message", cv.str(d["message"])))
    entries.append(("path", cv.str(d["path"])))
    loc = d.get("location")
    if loc is not None:
        entries.append(
            (
                "location",
                cv.obj(
                    [
                        ("file", cv.str(loc["file"])),
                        ("line", cv.int(int(loc["line"]))),
                        ("col", cv.int(int(loc["col"]))),
                    ]
                ),
            )
        )
    if d.get("rule_node_id") is not None:
        entries.append(("rule_node_id", cv.str(d["rule_node_id"])))
    return cv.obj(entries)


def _transition_issue_to_core_value(i: Mapping[str, Any]) -> dict[str, Any]:
    entries: list[tuple[str, dict[str, Any]]] = [("phase", cv.str(i["phase"]))]
    if i.get("code") is not None:
        entries.append(("code", cv.str(i["code"])))
    if i.get("id") is not None:
        entries.append(("id", cv.str(i["id"])))
    entries.append(("severity", cv.str(i["severity"])))
    entries.append(("message", cv.str(i["message"])))
    entries.append(("path", cv.str(i["path"])))
    entries.append(("decl_path", cv.str(i["decl_path"])))
    if i.get("before_path") is not None:
        entries.append(("before_path", cv.str(i["before_path"])))
    if i.get("after_path") is not None:
        entries.append(("after_path", cv.str(i["after_path"])))
    if i.get("event_path") is not None:
        entries.append(("event_path", cv.str(i["event_path"])))
    ent = i.get("entity")
    if ent is not None:
        entries.append(
            ("entity", cv.obj([("type", cv.str(ent["type"])), ("key", cv.str(ent["key"]))]))
        )
    return cv.obj(entries)


def _state_diff_to_core_value(diff: Mapping[str, Any]) -> dict[str, Any]:
    def entity_item_to_cv(it: Mapping[str, Any]) -> dict[str, Any]:
        return cv.obj(
            [
                ("type", cv.str(it["type"])),
                ("key", cv.str(it["key"])),
                ("status", cv.str(it["status"])),
                ("moved", cv.bool(bool(it["moved"]))),
                ("modified", cv.bool(bool(it["modified"]))),
                (
                    "before_path",
                    cv.str(it["before_path"]) if it.get("before_path") is not None else cv.null(),
                ),
                (
                    "after_path",
                    cv.str(it["after_path"]) if it.get("after_path") is not None else cv.null(),
                ),
                ("modified_fields", cv.arr([cv.str(f) for f in it["modified_fields"]])),
            ]
        )

    by_type_entries: list[tuple[str, dict[str, Any]]] = []
    for t_name in sorted(diff["by_type"].keys()):
        grp = diff["by_type"][t_name]
        by_type_entries.append(
            (
                t_name,
                cv.obj(
                    [
                        ("added", cv.arr([entity_item_to_cv(x) for x in grp["added"]])),
                        ("removed", cv.arr([entity_item_to_cv(x) for x in grp["removed"]])),
                        ("moved", cv.arr([entity_item_to_cv(x) for x in grp["moved"]])),
                        ("modified", cv.arr([entity_item_to_cv(x) for x in grp["modified"]])),
                        ("unchanged", cv.arr([entity_item_to_cv(x) for x in grp["unchanged"]])),
                    ]
                ),
            )
        )
    return cv.obj(
        [
            ("ok", cv.bool(bool(diff["ok"]))),
            ("stuttering", cv.bool(bool(diff["stuttering"]))),
            ("has_changes", cv.bool(bool(diff["has_changes"]))),
            ("before_hash", cv.str(diff["before_hash"])),
            ("after_hash", cv.str(diff["after_hash"])),
            ("by_type", cv.obj(by_type_entries)),
            ("changes", cv.arr([entity_item_to_cv(x) for x in diff["changes"]])),
            ("issues", cv.arr([_transition_issue_to_core_value(x) for x in diff["issues"]])),
        ]
    )


def _model_summary_to_core_value(s: Mapping[str, Any]) -> dict[str, Any]:
    return cv.obj(
        [
            ("ir_version", cv.str(s["ir_version"])),
            ("entry", cv.str(s["entry"])),
            ("portable", cv.bool(bool(s["portable"]))),
            (
                "modules",
                cv.arr(
                    [
                        cv.obj(
                            [
                                ("id", cv.str(mod["id"])),
                                (
                                    "types",
                                    cv.arr(
                                        [
                                            cv.obj(
                                                [
                                                    ("name", cv.str(t["name"])),
                                                    ("exported", cv.bool(bool(t["exported"]))),
                                                    (
                                                        "params",
                                                        cv.arr([cv.str(p) for p in t["params"]]),
                                                    ),
                                                    ("kind", cv.str(t["kind"])),
                                                    ("open", cv.bool(bool(t["open"]))),
                                                    (
                                                        "members",
                                                        cv.arr(
                                                            [
                                                                cv.obj(
                                                                    [
                                                                        ("name", cv.str(m["name"])),
                                                                        ("kind", cv.str(m["kind"])),
                                                                        (
                                                                            "has_type",
                                                                            cv.bool(
                                                                                bool(m["has_type"])
                                                                            ),
                                                                        ),
                                                                    ]
                                                                )
                                                                for m in t["members"]
                                                            ]
                                                        ),
                                                    ),
                                                    (
                                                        "refs",
                                                        cv.arr(
                                                            [
                                                                cv.obj(
                                                                    [
                                                                        (
                                                                            "member",
                                                                            cv.str(r["member"]),
                                                                        ),
                                                                        (
                                                                            "target",
                                                                            cv.str(r["target"]),
                                                                        ),
                                                                    ]
                                                                )
                                                                for r in t["refs"]
                                                            ]
                                                        ),
                                                    ),
                                                    (
                                                        "referrers",
                                                        cv.arr(
                                                            [
                                                                cv.obj(
                                                                    [
                                                                        (
                                                                            "in_member",
                                                                            cv.str(r["in_member"]),
                                                                        ),
                                                                        (
                                                                            "source_type",
                                                                            cv.str(
                                                                                r["source_type"]
                                                                            ),
                                                                        ),
                                                                        (
                                                                            "source_member",
                                                                            cv.str(
                                                                                r["source_member"]
                                                                            ),
                                                                        ),
                                                                    ]
                                                                )
                                                                for r in t["referrers"]
                                                            ]
                                                        ),
                                                    ),
                                                    (
                                                        "constraints",
                                                        cv.arr(
                                                            [
                                                                cv.obj(
                                                                    [
                                                                        ("name", cv.str(c["name"])),
                                                                        (
                                                                            "severity",
                                                                            cv.str(c["severity"]),
                                                                        ),
                                                                    ]
                                                                )
                                                                for c in t["constraints"]
                                                            ]
                                                        ),
                                                    ),
                                                ]
                                            )
                                            for t in mod["types"]
                                        ]
                                    ),
                                ),
                                (
                                    "inputs",
                                    cv.arr(
                                        [
                                            cv.obj(
                                                [
                                                    ("name", cv.str(i["name"])),
                                                    ("exported", cv.bool(bool(i["exported"]))),
                                                    (
                                                        "has_fallback",
                                                        cv.bool(bool(i["has_fallback"])),
                                                    ),
                                                ]
                                            )
                                            for i in mod["inputs"]
                                        ]
                                    ),
                                ),
                                (
                                    "outputs",
                                    cv.arr(
                                        [
                                            cv.obj(
                                                [
                                                    ("name", cv.str(o["name"])),
                                                    ("exported", cv.bool(bool(o["exported"]))),
                                                ]
                                            )
                                            for o in mod["outputs"]
                                        ]
                                    ),
                                ),
                                (
                                    "diagnostics",
                                    cv.arr(
                                        [
                                            cv.obj(
                                                [
                                                    ("name", cv.str(d["name"])),
                                                    ("severity", cv.str(d["severity"])),
                                                    ("exported", cv.bool(bool(d["exported"]))),
                                                ]
                                            )
                                            for d in mod["diagnostics"]
                                        ]
                                    ),
                                ),
                            ]
                        )
                        for mod in s["modules"]
                    ]
                ),
            ),
        ]
    )


def _ref_edge_to_core_value(r: Mapping[str, Any]) -> dict[str, Any]:
    entries: list[tuple[str, dict[str, Any]]] = [
        ("from", cv.str(r["from"])),
        ("member", cv.str(r["member"])),
        ("slotPath", cv.str(r["slotPath"])),
        ("to", cv.str(r["to"])),
    ]
    if r.get("targetType") is not None:
        entries.append(("targetType", cv.str(r["targetType"])))
    return cv.obj(entries)


def _build_static_overview(graph: Mapping[str, Any]) -> dict[str, Any]:
    inputs: list[str] = []
    outputs: list[str] = []
    constraints: list[str] = []
    for n in graph["nodes"]:
        nk = n["kind"]
        if nk == "input":
            inputs.append(n["id"])
        elif nk == "output":
            outputs.append(n["id"])
        elif nk == "assert":
            constraints.append(n["id"])
    return cv.obj(
        [
            ("node_count", cv.int(len(graph["nodes"]))),
            ("edge_count", cv.int(len(graph["edges"]))),
            ("inputs", cv.arr([cv.str(s) for s in _dedupe_sorted(inputs)])),
            ("outputs", cv.arr([cv.str(s) for s in _dedupe_sorted(outputs)])),
            ("constraints", cv.arr([cv.str(s) for s in _dedupe_sorted(constraints)])),
        ]
    )


def _transition_inspection_to_core_value(
    env: Mapping[str, Any], insp: Mapping[str, Any]
) -> dict[str, Any]:
    frame_by_tr = {t["name"]: t.get("frame") for t in env["transitions"]}
    tr_entries: list[tuple[str, dict[str, Any]]] = []
    for name in insp["transition_names"]:
        tr = insp["transitions"][name]
        frame = frame_by_tr.get(name)
        items: list[tuple[str, dict[str, Any]]] = [
            ("kind", cv.str(tr["kind"])),
            ("has_compute", cv.bool(bool(tr["has_compute"]))),
            ("preconditions", cv.arr([cv.str(p) for p in tr["preconditions"]])),
            ("postconditions", cv.arr([cv.str(p) for p in tr["postconditions"]])),
            ("has_frame", cv.bool(bool(tr["has_frame"]))),
        ]
        if frame is not None:
            f_entries: list[tuple[str, dict[str, Any]]] = [("default", cv.str(frame["default"]))]
            if frame.get("mutable_entities") is not None:
                mut_items: list[dict[str, Any]] = []
                for m in frame["mutable_entities"]:
                    m_entries: list[tuple[str, dict[str, Any]]] = [("type", cv.str(m["type"]))]
                    if m.get("fields") is not None:
                        m_entries.append(("fields", cv.arr([cv.str(f) for f in m["fields"]])))
                    mut_items.append(cv.obj(m_entries))
                f_entries.append(("mutable_entities", cv.arr(mut_items)))
            if frame.get("allow_add") is not None:
                f_entries.append(("allow_add", cv.arr([cv.str(x) for x in frame["allow_add"]])))
            if frame.get("forbid_add") is not None:
                f_entries.append(("forbid_add", cv.arr([cv.str(x) for x in frame["forbid_add"]])))
            if frame.get("allow_remove") is not None:
                f_entries.append(
                    ("allow_remove", cv.arr([cv.str(x) for x in frame["allow_remove"]]))
                )
            if frame.get("forbid_remove") is not None:
                f_entries.append(
                    ("forbid_remove", cv.arr([cv.str(x) for x in frame["forbid_remove"]]))
                )
            items.append(("frame", cv.obj(f_entries)))
        tr_entries.append((name, cv.obj(items)))

    id_items: list[dict[str, Any]] = []
    for ident in insp["identities"]:
        id_entries: list[tuple[str, dict[str, Any]]] = [
            ("type", cv.str(ident["type"])),
            ("key", cv.arr([cv.str(k) for k in ident["key"]])),
            ("scope", cv.str(ident["scope"])),
        ]
        if ident.get("separator") is not None:
            id_entries.append(("separator", cv.str(ident["separator"])))
        id_items.append(cv.obj(id_entries))

    return cv.obj(
        [
            ("transition_ir_version", cv.str(insp["transition_ir_version"])),
            ("name", cv.str(insp["name"])),
            ("state_type", cv.str(insp["state_type"])),
            ("identities", cv.arr(id_items)),
            ("transition_names", cv.arr([cv.str(n) for n in insp["transition_names"]])),
            ("transitions", cv.obj(tr_entries)),
            (
                "entity_invariants",
                cv.arr(
                    [
                        cv.obj(
                            [
                                ("kind", cv.str(ei["kind"])),
                                ("name", cv.str(ei["name"])),
                                ("type", cv.str(ei["type"])),
                            ]
                        )
                        for ei in insp["entity_invariants"]
                    ]
                ),
            ),
            ("state_invariants", cv.arr([cv.str(s) for s in insp["state_invariants"]])),
            ("state_summary", _model_summary_to_core_value(insp["state_summary"])),
        ]
    )


def _split_slot_path(slot_path: str) -> dict[str, str] | None:
    try:
        segs = parse_path(slot_path, "$")
        if len(segs) < 2:
            return None
        last = segs[-1]
        member = last if isinstance(last, str) else (last.k if isinstance(last, Key) else None)
        if not isinstance(member, str) or member == "$":
            return None
        inst_path = path_str(segs[:-1])
        return {"inst_path": inst_path, "member": member}
    except Exception:
        dot = slot_path.rfind(".")
        if dot <= 0 or dot >= len(slot_path) - 1:
            return None
        return {"inst_path": slot_path[:dot], "member": slot_path[dot + 1 :]}


def _normalize_candidate_runtime_path(raw_path: str, entry: Mapping[str, Any]) -> str:
    strip = "__value" if entry["kind"] == "schema" else None
    norm = normalize_trace_path(raw_path, strip)
    sole = entry.get("sole_input_name")
    if entry["kind"] == "model" and sole and norm.startswith("$."):
        return f"{sole}{norm[1:]}"
    return norm


# ---------------- canonical tool catalog & name normalization ----------------


def normalize_tool_name(raw_name: str) -> CanonicalToolName | None:
    """Normalize underscore tool names and Strategy §8.1 dotted aliases."""
    if raw_name in CANONICAL_TOOL_NAMES:
        return raw_name
    return DOTTED_ALIASES.get(raw_name)


normalizeToolName = normalize_tool_name


_TOOL_SPECS: tuple[dict[str, Any], ...] = (
    {
        "name": "registry_list",
        "description": (
            "List all registered models, schemas, and state transitions with their "
            "SHA-256 contract digests, pin flags, and portability flags."
        ),
        "annotations": {
            "readOnlyHint": True,
            "destructiveHint": False,
            "idempotentHint": True,
            "openWorldHint": False,
        },
        "inputSchema": {"type": "object", "properties": {}, "additionalProperties": False},
    },
    {
        "name": "model_describe",
        "description": (
            "Inspect a registered model or schema summary, dependency counts, and optional "
            "Draft 2020-12 JSON Schema with semantic loss report."
        ),
        "annotations": {
            "readOnlyHint": True,
            "destructiveHint": False,
            "idempotentHint": True,
            "openWorldHint": False,
        },
        "inputSchema": {
            "type": "object",
            "required": ["model_id"],
            "properties": {
                "model_id": {
                    "type": "string",
                    "description": "Registered model or schema identifier.",
                },
                "include_json_schema": {
                    "type": "boolean",
                    "description": "Include generated Draft 2020-12 JSON Schema and loss report.",
                },
                "include_dependencies": {
                    "type": "boolean",
                    "description": "Include static dependency overview (defaults to true).",
                },
                "loss_policy": {
                    "type": "string",
                    "enum": ["annotate", "reject", "strip", "report", "strict", "embed"],
                    "description": "Loss handling policy when exporting JSON Schema.",
                },
            },
            "additionalProperties": False,
        },
    },
    {
        "name": "model_validate",
        "description": (
            "Validate input documents or value payloads against a registered model/schema "
            "using exact Decl type, constraint, ref<T>, and $referrers checks."
        ),
        "annotations": {
            "readOnlyHint": True,
            "destructiveHint": False,
            "idempotentHint": True,
            "openWorldHint": False,
        },
        "inputSchema": {
            "type": "object",
            "required": ["model_id"],
            "properties": {
                "model_id": {"type": "string"},
                "inputs": {"type": "object", "additionalProperties": True},
                "input_json": {"type": "object", "additionalProperties": {"type": "string"}},
                "value": {},
                "value_json": {"type": "string"},
                "fail_on_warn": {"type": "boolean"},
            },
            "additionalProperties": False,
        },
    },
    {
        "name": "model_evaluate",
        "description": (
            "Evaluate a registered model/schema with defaults and derived members, "
            "returning canonical lossless outputs_json and decoded outputs."
        ),
        "annotations": {
            "readOnlyHint": True,
            "destructiveHint": False,
            "idempotentHint": True,
            "openWorldHint": False,
        },
        "inputSchema": {
            "type": "object",
            "required": ["model_id"],
            "properties": {
                "model_id": {"type": "string"},
                "inputs": {"type": "object", "additionalProperties": True},
                "input_json": {"type": "object", "additionalProperties": {"type": "string"}},
                "value": {},
                "value_json": {"type": "string"},
                "outputs": {"type": "array", "items": {"type": "string"}},
            },
            "additionalProperties": False,
        },
    },
    {
        "name": "model_explain",
        "description": (
            "Explain validation or constraint failures by tracing dependency reads, "
            "ref<T>/$referrers edges, and editable_inputs (excluding derived/hidden fields)."
        ),
        "annotations": {
            "readOnlyHint": True,
            "destructiveHint": False,
            "idempotentHint": True,
            "openWorldHint": False,
        },
        "inputSchema": {
            "type": "object",
            "required": ["model_id"],
            "properties": {
                "model_id": {"type": "string"},
                "inputs": {"type": "object", "additionalProperties": True},
                "input_json": {"type": "object", "additionalProperties": {"type": "string"}},
                "value": {},
                "value_json": {"type": "string"},
                "target_path": {"type": "string"},
                "diagnostic_id": {"type": "string"},
                "max_depth": {"type": "integer", "minimum": 1},
            },
            "additionalProperties": False,
        },
    },
    {
        "name": "model_impact",
        "description": (
            "Compute static symbol blast radius or runtime slot blast radius including "
            "affected constraints and inbound ref<T>/$referrers edges."
        ),
        "annotations": {
            "readOnlyHint": True,
            "destructiveHint": False,
            "idempotentHint": True,
            "openWorldHint": False,
        },
        "inputSchema": {
            "type": "object",
            "required": ["model_id"],
            "properties": {
                "model_id": {"type": "string"},
                "changed_paths": {"type": "array", "items": {"type": "string"}},
                "symbol_ids": {"type": "array", "items": {"type": "string"}},
                "inputs": {"type": "object", "additionalProperties": True},
                "input_json": {"type": "object", "additionalProperties": {"type": "string"}},
                "value": {},
                "value_json": {"type": "string"},
                "transitive": {"type": "boolean"},
            },
            "additionalProperties": False,
        },
    },
    {
        "name": "transition_describe",
        "description": (
            "Inspect a registered CompiledTransition state-transition contract including "
            "identities, transitions, frame policies, and invariants."
        ),
        "annotations": {
            "readOnlyHint": True,
            "destructiveHint": False,
            "idempotentHint": True,
            "openWorldHint": False,
        },
        "inputSchema": {
            "type": "object",
            "required": ["transition_id"],
            "properties": {"transition_id": {"type": "string"}},
            "additionalProperties": False,
        },
    },
    {
        "name": "transition_check",
        "description": (
            "Verify a single transition step, pure state-pair invariants, bounded trace, "
            "or 3-way semantic merge against a registered transition contract."
        ),
        "annotations": {
            "readOnlyHint": True,
            "destructiveHint": False,
            "idempotentHint": True,
            "openWorldHint": False,
        },
        "inputSchema": {
            "type": "object",
            "required": ["transition_id"],
            "properties": {
                "transition_id": {"type": "string"},
                "operation": {"type": "string", "enum": ["check", "invariants", "trace", "merge"]},
                "transition": {"type": "string"},
                "incremental": {"type": "boolean"},
                "enforce_deterministic_match": {"type": "boolean"},
                "before": {},
                "before_json": {"type": "string"},
                "event": {},
                "event_json": {"type": "string"},
                "after": {},
                "after_json": {"type": "string"},
                "states": {"type": "array"},
                "states_json": {"type": "array", "items": {"type": "string"}},
                "steps": {"type": "array"},
                "base": {},
                "base_json": {"type": "string"},
                "left": {},
                "left_json": {"type": "string"},
                "right": {},
                "right_json": {"type": "string"},
                "policy": {"type": "string"},
            },
            "additionalProperties": False,
        },
    },
    {
        "name": "transition_apply",
        "description": (
            "Purely execute a functional transition or simulate a multi-step trace, returning "
            "canonical after_state_json, hashes, diff, and diagnostics."
        ),
        "annotations": {
            "readOnlyHint": True,
            "destructiveHint": False,
            "idempotentHint": True,
            "openWorldHint": False,
        },
        "inputSchema": {
            "type": "object",
            "required": ["transition_id"],
            "properties": {
                "transition_id": {"type": "string"},
                "operation": {"type": "string", "enum": ["apply", "simulate_trace"]},
                "transition": {"type": "string"},
                "incremental": {"type": "boolean"},
                "before": {},
                "before_json": {"type": "string"},
                "event": {},
                "event_json": {"type": "string"},
                "steps": {"type": "array"},
                "stop_on_error": {"type": "boolean"},
                "max_steps": {"type": "integer", "minimum": 0},
            },
            "additionalProperties": False,
        },
    },
    {
        "name": "policy_register_model",
        "description": (
            "Register or replace a decl-ir/v1 model envelope subject to AuthorityPolicy, "
            "SHA-256 pinning, and anti-rule-weakening checks."
        ),
        "annotations": {
            "readOnlyHint": False,
            "destructiveHint": True,
            "idempotentHint": False,
            "openWorldHint": False,
        },
        "inputSchema": {
            "type": "object",
            "required": ["model_id", "model_ir_json"],
            "properties": {
                "model_id": {"type": "string"},
                "model_ir_json": {"type": "string"},
                "pinned": {"type": "boolean"},
                "expected_sha256": {"type": "string"},
            },
            "additionalProperties": False,
        },
    },
    {
        "name": "policy_register_transition",
        "description": (
            "Register or replace a decl-transition/v1 contract subject to AuthorityPolicy, "
            "SHA-256 pinning, and anti-rule-weakening checks."
        ),
        "annotations": {
            "readOnlyHint": False,
            "destructiveHint": True,
            "idempotentHint": False,
            "openWorldHint": False,
        },
        "inputSchema": {
            "type": "object",
            "required": ["transition_id", "transition_ir_json"],
            "properties": {
                "transition_id": {"type": "string"},
                "transition_ir_json": {"type": "string"},
                "pinned": {"type": "boolean"},
                "expected_sha256": {"type": "string"},
            },
            "additionalProperties": False,
        },
    },
    {
        "name": "audit_log",
        "description": (
            "Return the deterministic SHA-256 hash-chained audit trail with chain_valid "
            "verification and allowed/denied/error counters."
        ),
        "annotations": {
            "readOnlyHint": True,
            "destructiveHint": False,
            "idempotentHint": True,
            "openWorldHint": False,
        },
        "inputSchema": {
            "type": "object",
            "properties": {
                "since_seq": {"type": "integer", "minimum": 0},
                "limit": {"type": "integer", "minimum": 1},
            },
            "additionalProperties": False,
        },
    },
)


# ---------------- AgentWorkspace ----------------


def _unpack_register_opts(
    options: Mapping[str, Any] | None,
    pinned: bool | None,
    expected_sha256: str | None,
    source: str | None,
) -> tuple[bool, str | None, str | None]:
    opts = options or {}
    eff_pinned = (
        pinned
        if pinned is not None
        else (bool(opts["pinned"]) if opts.get("pinned") is not None else True)
    )
    eff_sha = (
        expected_sha256
        if expected_sha256 is not None
        else opts.get("expected_sha256", opts.get("expectedSha256"))
    )
    eff_source = source if source is not None else opts.get("source")
    return eff_pinned, str(eff_sha) if eff_sha else None, str(eff_source) if eff_source else None


class AgentWorkspace:
    """In-process Stage 4 AI agent workspace enforcing authority policy and hash-chained audit."""

    def __init__(
        self,
        options: Mapping[str, Any] | None = None,
        *,
        policy: Mapping[str, Any] | None = None,
    ) -> None:
        raw_pol = policy if policy is not None else (options.get("policy") if options else None)
        self._policy_config: dict[str, Any] = _resolve_policy(raw_pol)
        self._models: dict[str, dict[str, Any]] = {}
        self._transitions: dict[str, dict[str, Any]] = {}
        self._audit: list[dict[str, Any]] = []
        self._last_hash: str = ZERO_HASH

    def policy(self) -> dict[str, Any]:
        """Return a snapshot copy of the resolved ``AuthorityPolicy``."""
        return copy.deepcopy(self._policy_config)

    def set_policy(self, policy: Mapping[str, Any]) -> None:
        """Replace the active ``AuthorityPolicy`` configuration."""
        self._policy_config = _resolve_policy(policy)

    setPolicy = set_policy

    def audit_records(self) -> list[dict[str, Any]]:
        """Return a deep copy of recorded audit trail entries."""
        return [copy.deepcopy(r) for r in self._audit]

    auditRecords = audit_records

    def verify_audit_chain(self) -> bool:
        """Recompute and verify every ``prev_entry_hash`` and ``entry_hash`` from ``seq = 0``."""
        return verify_audit_chain(self._audit)

    verifyAuditChain = verify_audit_chain

    def _append_audit(
        self,
        *,
        action: str,
        tool: str,
        status: str,
        args_sha256: str,
        result_ok: bool,
        target_id: str | None = None,
        auth_code: str | None = None,
        prev_artifact_sha256: str | None = None,
        artifact_sha256: str | None = None,
        rule_delta: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        base: dict[str, Any] = {
            "seq": len(self._audit),
            "action": action,
            "tool": tool,
        }
        if target_id is not None:
            base["target_id"] = target_id
        base["status"] = status
        if auth_code is not None:
            base["auth_code"] = auth_code
        if prev_artifact_sha256 is not None:
            base["prev_artifact_sha256"] = prev_artifact_sha256
        if artifact_sha256 is not None:
            base["artifact_sha256"] = artifact_sha256
        base["args_sha256"] = args_sha256
        base["result_ok"] = result_ok
        if rule_delta is not None:
            base["rule_delta"] = rule_delta
        base["prev_entry_hash"] = self._last_hash
        preimage = core_value_to_json(cv.obj(_audit_record_preimage_entries(base)))
        entry_hash = _sha256_hex([preimage])
        full = {**base, "entry_hash": entry_hash}
        self._audit.append(full)
        self._last_hash = entry_hash
        return full

    def register_model(
        self,
        model_id: str,
        model_or_ir: CompiledModel | Mapping[str, Any] | str,
        options: Mapping[str, Any] | None = None,
        *,
        pinned: bool | None = None,
        expected_sha256: str | None = None,
        source: str | None = None,
    ) -> dict[str, Any]:
        """Preload a ``CompiledModel``, ``IrEnvelope`` dict, or IR JSON string."""
        if not model_id:
            raise ValueError("model id must be non-empty")
        eff_pinned, eff_sha, eff_source = _unpack_register_opts(
            options, pinned, expected_sha256, source
        )
        compiled: CompiledModel | None = None
        if isinstance(model_or_ir, CompiledModel):
            compiled = model_or_ir
            envelope = model_or_ir.envelope
        elif isinstance(model_or_ir, str):
            parsed = parse_ir(model_or_ir, eff_source or f"<model:{model_id}>")
            if not parsed["ok"] or parsed["envelope"] is None:
                diags = parsed["diagnostics"]
                raise ValueError(diags[0]["message"] if diags else "invalid IR JSON")
            envelope = parsed["envelope"]
        else:
            envelope = dict(model_or_ir)
            diags = validate_ir_envelope(envelope, eff_source or f"<model:{model_id}>")
            if diags:
                raise ValueError(diags[0]["message"])

        exts = _collect_ir_extensions(envelope)
        ext_ok, ext_msg = _check_extension_policy(exts, self._policy_config["extension_policy"])
        if not ext_ok:
            raise ValueError(f"AUTH_EXTENSION_DENIED: {ext_msg}")

        canon_ir = serialize_ir(envelope)
        contract_sha256 = _sha256_hex([canon_ir])
        if eff_sha is not None and eff_sha != contract_sha256:
            raise ValueError(f"AUTH_HASH_MISMATCH: expected {eff_sha}, got {contract_sha256}")

        if compiled is None:
            cres = compile_model(
                envelope,
                allow_extensions=self._policy_config["extension_policy"]["allowed_extensions"],
            )
            if not cres["ok"] or cres["model"] is None:
                diags = cres["diagnostics"]
                raise ValueError(diags[0]["message"] if diags else "model compilation failed")
            compiled = cres["model"]

        summary = compiled.inspect()
        prev = self._models.get(model_id)
        entry: dict[str, Any] = {
            "id": model_id,
            "kind": "model",
            "envelope": envelope,
            "model": compiled,
            "schema": None,
            "contract_sha256": contract_sha256,
            "pinned": eff_pinned,
            "portable": bool(summary["portable"]),
            "source": eff_source,
            "summary": summary,
            "member_kinds": _collect_member_kind_index(summary),
            "sole_input_name": _find_sole_input_name(summary),
        }
        self._models[model_id] = entry
        self._append_audit(
            action="init_register",
            tool="init_register_model",
            target_id=model_id,
            status="allowed",
            prev_artifact_sha256=prev["contract_sha256"] if prev else None,
            artifact_sha256=contract_sha256,
            args_sha256=_sha256_hex([core_value_to_json(cv.obj([("id", cv.str(model_id))]))]),
            result_ok=True,
        )
        return {
            "id": model_id,
            "contract_sha256": contract_sha256,
            "portable": bool(summary["portable"]),
        }

    registerModel = register_model

    def register_schema(
        self,
        schema_id: str,
        schema_or_json: CompiledSchema[Any] | Mapping[str, Any],
        options: Mapping[str, Any] | None = None,
        *,
        pinned: bool | None = None,
        expected_sha256: str | None = None,
        source: str | None = None,
    ) -> dict[str, Any]:
        """Preload a ``CompiledSchema`` or Draft 2020-12 JSON Schema object."""
        if not schema_id:
            raise ValueError("schema id must be non-empty")
        eff_pinned, eff_sha, eff_source = _unpack_register_opts(
            options, pinned, expected_sha256, source
        )
        schema_obj: CompiledSchema[Any] | None = None
        if isinstance(schema_or_json, CompiledSchema):
            schema_obj = schema_or_json
            model = schema_obj.model
            envelope = schema_obj.to_ir()
        else:
            converted = from_json_schema(schema_or_json, module_id=schema_id)
            model = converted["model"]
            envelope = model.envelope
            cres = compile_model(
                envelope,
                allow_extensions=self._policy_config["extension_policy"]["allowed_extensions"],
            )
            if not cres["ok"] or cres["model"] is None:
                diags = cres["diagnostics"]
                raise ValueError(diags[0]["message"] if diags else "schema compilation failed")
            model = cres["model"]

        exts = _collect_ir_extensions(envelope)
        ext_ok, ext_msg = _check_extension_policy(exts, self._policy_config["extension_policy"])
        if not ext_ok:
            raise ValueError(f"AUTH_EXTENSION_DENIED: {ext_msg}")

        canon_ir = serialize_ir(envelope)
        contract_sha256 = _sha256_hex([canon_ir])
        if eff_sha is not None and eff_sha != contract_sha256:
            raise ValueError(f"AUTH_HASH_MISMATCH: expected {eff_sha}, got {contract_sha256}")

        summary = model.inspect()
        prev = self._models.get(schema_id)
        entry: dict[str, Any] = {
            "id": schema_id,
            "kind": "schema",
            "envelope": envelope,
            "model": model,
            "schema": schema_obj,
            "contract_sha256": contract_sha256,
            "pinned": eff_pinned,
            "portable": bool(summary["portable"]),
            "source": eff_source,
            "summary": summary,
            "member_kinds": _collect_member_kind_index(summary),
            "sole_input_name": "__value",
        }
        self._models[schema_id] = entry
        self._append_audit(
            action="init_register",
            tool="init_register_schema",
            target_id=schema_id,
            status="allowed",
            prev_artifact_sha256=prev["contract_sha256"] if prev else None,
            artifact_sha256=contract_sha256,
            args_sha256=_sha256_hex([core_value_to_json(cv.obj([("id", cv.str(schema_id))]))]),
            result_ok=True,
        )
        return {
            "id": schema_id,
            "contract_sha256": contract_sha256,
            "portable": bool(summary["portable"]),
        }

    registerSchema = register_schema

    def register_transition(
        self,
        transition_id: str,
        tr_or_ir: CompiledTransition | Mapping[str, Any] | str,
        options: Mapping[str, Any] | None = None,
        *,
        pinned: bool | None = None,
        expected_sha256: str | None = None,
        source: str | None = None,
    ) -> dict[str, Any]:
        """Preload a ``CompiledTransition``, ``TransitionIrEnvelope``, or IR JSON string."""
        if not transition_id:
            raise ValueError("transition id must be non-empty")
        eff_pinned, eff_sha, eff_source = _unpack_register_opts(
            options, pinned, expected_sha256, source
        )
        allowed_exts = self._policy_config["extension_policy"]["allowed_extensions"]
        compiled: CompiledTransition
        envelope: dict[str, Any]
        if isinstance(tr_or_ir, CompiledTransition):
            compiled = tr_or_ir
            envelope = tr_or_ir.to_ir()
        elif isinstance(tr_or_ir, str):
            parsed = parse_transition_ir(tr_or_ir, allow_extensions=allowed_exts)
            if not parsed["ok"] or parsed["envelope"] is None:
                diags = parsed["diagnostics"]
                raise ValueError(diags[0]["message"] if diags else "invalid transition IR JSON")
            envelope = parsed["envelope"]
            compiled = compile_transition(envelope, allow_extensions=allowed_exts)
        else:
            envelope = dict(tr_or_ir)
            compiled = compile_transition(envelope, allow_extensions=allowed_exts)

        exts = _collect_ir_extensions(envelope)
        ext_ok, ext_msg = _check_extension_policy(exts, self._policy_config["extension_policy"])
        if not ext_ok:
            raise ValueError(f"AUTH_EXTENSION_DENIED: {ext_msg}")

        canon_ir = serialize_transition_ir(envelope)
        contract_sha256 = _sha256_hex([canon_ir])
        if eff_sha is not None and eff_sha != contract_sha256:
            raise ValueError(f"AUTH_HASH_MISMATCH: expected {eff_sha}, got {contract_sha256}")

        portable = len(exts) == 0
        prev = self._transitions.get(transition_id)
        entry: dict[str, Any] = {
            "id": transition_id,
            "envelope": envelope,
            "compiled": compiled,
            "contract_sha256": contract_sha256,
            "pinned": eff_pinned,
            "portable": portable,
            "source": eff_source,
            "inspection": compiled.inspect(),
        }
        self._transitions[transition_id] = entry
        self._append_audit(
            action="init_register",
            tool="init_register_transition",
            target_id=transition_id,
            status="allowed",
            prev_artifact_sha256=prev["contract_sha256"] if prev else None,
            artifact_sha256=contract_sha256,
            args_sha256=_sha256_hex([core_value_to_json(cv.obj([("id", cv.str(transition_id))]))]),
            result_ok=True,
        )
        return {
            "id": transition_id,
            "contract_sha256": contract_sha256,
            "portable": portable,
        }

    registerTransition = register_transition

    def to_tool_definitions(self, fmt: ToolSchemaFormat = "mcp") -> list[dict[str, Any]]:
        """Export tool definitions in ``mcp``, ``openai``, or ``anthropic`` format."""
        visible = [
            t
            for t in _TOOL_SPECS
            if not (
                t["name"] in ("policy_register_model", "policy_register_transition")
                and self._policy_config["rule_policy"] == "locked"
                and not self._policy_config["advertise_locked_policy_tools"]
            )
        ]
        if fmt == "openai":
            return [
                {
                    "type": "function",
                    "function": {
                        "name": t["name"],
                        "description": t["description"],
                        "parameters": copy.deepcopy(t["inputSchema"]),
                    },
                }
                for t in visible
            ]
        if fmt == "anthropic":
            return [
                {
                    "name": t["name"],
                    "description": t["description"],
                    "input_schema": copy.deepcopy(t["inputSchema"]),
                }
                for t in visible
            ]
        return [
            {
                "name": t["name"],
                "description": t["description"],
                "inputSchema": copy.deepcopy(t["inputSchema"]),
                "annotations": copy.deepcopy(t["annotations"]),
            }
            for t in visible
        ]

    toToolDefinitions = to_tool_definitions

    def registered_model_ids(self) -> list[str]:
        """Return registered model and schema IDs in sorted order."""
        return sorted(self._models.keys())

    registeredModelIds = registered_model_ids

    def registered_transition_ids(self) -> list[str]:
        """Return registered transition IDs in sorted order."""
        return sorted(self._transitions.keys())

    registeredTransitionIds = registered_transition_ids

    def read_resource(self, uri: str) -> dict[str, str] | None:
        """Read-only resource accessor backing MCP ``resources/read``."""
        if uri == "decl://audit/log":
            payload = cv.obj(
                [
                    ("chain_valid", cv.bool(self.verify_audit_chain())),
                    ("records", cv.arr([_audit_record_to_core_value(r) for r in self._audit])),
                ]
            )
            return {"mimeType": "application/json", "text": core_value_to_json(payload)}
        if uri.startswith("decl://models/"):
            rest = uri[len("decl://models/") :]
            slash = rest.rfind("/")
            if slash <= 0:
                return None
            mid = unquote(rest[:slash])
            leaf = rest[slash + 1 :]
            entry = self._models.get(mid)
            if entry is None:
                return None
            if leaf == "summary":
                payload = cv.obj(
                    [
                        ("model_id", cv.str(entry["id"])),
                        ("kind", cv.str(entry["kind"])),
                        ("contract_sha256", cv.str(entry["contract_sha256"])),
                        ("pinned", cv.bool(entry["pinned"])),
                        ("portable", cv.bool(entry["portable"])),
                        ("summary", _model_summary_to_core_value(entry["summary"])),
                    ]
                )
                return {"mimeType": "application/json", "text": core_value_to_json(payload)}
            if leaf == "ir":
                return {"mimeType": "application/json", "text": serialize_ir(entry["envelope"])}
            if leaf == "schema":
                target = entry["schema"] if entry["schema"] is not None else entry["model"]
                js = to_json_schema(target, loss_policy="report")
                return {
                    "mimeType": "application/schema+json",
                    "text": core_value_to_json(py_arg_to_core_value(js["schema"])),
                }
            return None
        if uri.startswith("decl://transitions/"):
            rest = uri[len("decl://transitions/") :]
            slash = rest.rfind("/")
            if slash <= 0:
                return None
            tid = unquote(rest[:slash])
            leaf = rest[slash + 1 :]
            entry = self._transitions.get(tid)
            if entry is None:
                return None
            if leaf == "summary":
                payload = cv.obj(
                    [
                        ("transition_id", cv.str(entry["id"])),
                        ("contract_sha256", cv.str(entry["contract_sha256"])),
                        ("pinned", cv.bool(entry["pinned"])),
                        ("portable", cv.bool(entry["portable"])),
                        (
                            "inspection",
                            _transition_inspection_to_core_value(
                                entry["envelope"], entry["inspection"]
                            ),
                        ),
                    ]
                )
                return {"mimeType": "application/json", "text": core_value_to_json(payload)}
            if leaf == "ir":
                return {
                    "mimeType": "application/json",
                    "text": serialize_transition_ir(entry["envelope"]),
                }
            return None
        return None

    readResource = read_resource

    def call_tool(self, name: str, args: Any = None) -> dict[str, Any]:
        """Execute a registered tool from plain Python arguments or a ``CoreValue``."""
        args_core = py_arg_to_core_value({} if args is None else args)
        return self.call_tool_core(name, args_core)

    callTool = call_tool

    def call_tool_core(self, raw_name: str, args_core: dict[str, Any]) -> dict[str, Any]:
        """Execute a registered tool with lossless ``CoreValue`` arguments."""
        tool = normalize_tool_name(raw_name)
        args_sha = _sha256_hex([core_value_to_json(_canonical_sort_core_value(args_core))])

        def make_error_result(
            tool_label: str,
            code: str,
            message: str,
            *,
            target_id: str | None = None,
            auth_code: str | None = None,
            prev_sha: str | None = None,
            artifact_sha: str | None = None,
            rule_delta: dict[str, Any] | None = None,
        ) -> dict[str, Any]:
            status = "denied" if auth_code is not None else "error"
            self._append_audit(
                action="tool_call",
                tool=tool_label,
                target_id=target_id,
                status=status,
                auth_code=auth_code,
                prev_artifact_sha256=prev_sha,
                artifact_sha256=artifact_sha,
                args_sha256=args_sha,
                result_ok=False,
                rule_delta=rule_delta,
            )
            err_entries: list[tuple[str, dict[str, Any]]] = [
                ("code", cv.str(code)),
                ("message", cv.str(message)),
            ]
            if rule_delta is not None:
                err_entries.append(("rule_delta", _rule_delta_to_core_value(rule_delta)))
            payload = cv.obj([("ok", cv.bool(False)), ("error", cv.obj(err_entries))])
            content_json = core_value_to_json(payload)
            structured, _ = _core_value_to_host_json(payload)
            return {
                "is_error": True,
                "tool": tool_label,
                "content_core": payload,
                "content_json": content_json,
                "structured": structured,
            }

        def make_domain_result(
            canon_tool: str,
            payload: dict[str, Any],
            ok: bool,
            *,
            target_id: str | None = None,
            prev_sha: str | None = None,
            artifact_sha: str | None = None,
            rule_delta: dict[str, Any] | None = None,
        ) -> dict[str, Any]:
            self._append_audit(
                action="tool_call",
                tool=canon_tool,
                target_id=target_id,
                status="allowed",
                prev_artifact_sha256=prev_sha,
                artifact_sha256=artifact_sha,
                args_sha256=args_sha,
                result_ok=ok,
                rule_delta=rule_delta,
            )
            content_json = core_value_to_json(payload)
            structured, _ = _core_value_to_host_json(payload)
            return {
                "is_error": False,
                "tool": canon_tool,
                "content_core": payload,
                "content_json": content_json,
                "structured": structured,
            }

        if tool is None:
            return make_error_result(raw_name, "TOOL_NOT_FOUND", f"unknown tool: {raw_name}")
        if args_core.get("k") != "object":
            return make_error_result(
                tool, "INVALID_ARGUMENTS", "tool arguments must be a JSON object"
            )

        args_map = _core_obj_to_map(args_core)
        maybe_model_id = args_map.get("model_id")
        maybe_tr_id = args_map.get("transition_id")
        target_id = (
            maybe_model_id["v"]
            if maybe_model_id is not None and maybe_model_id["k"] == "string"
            else (
                maybe_tr_id["v"]
                if maybe_tr_id is not None and maybe_tr_id["k"] == "string"
                else None
            )
        )

        sec_ok, sec_msg = _check_secret_policy(args_core, self._policy_config["secret_policy"])
        if not sec_ok:
            return make_error_result(
                tool,
                "AUTH_SECRET_PATH_DENIED",
                sec_msg or "secret path denied",
                target_id=target_id,
                auth_code="AUTH_SECRET_PATH_DENIED",
            )

        has_runtime_inputs = any(
            k in args_map for k in ("inputs", "input_json", "value", "value_json")
        )
        is_data_tool = tool in (
            "model_validate",
            "model_evaluate",
            "model_explain",
            "transition_check",
            "transition_apply",
        ) or (tool == "model_impact" and has_runtime_inputs)
        if is_data_tool and self._policy_config["data_policy"] == "inspect_only":
            return make_error_result(
                tool,
                "AUTH_DATA_DENIED",
                f"tool '{tool}' with data execution is denied under data_policy='inspect_only'",
                target_id=target_id,
                auth_code="AUTH_DATA_DENIED",
            )

        if tool == "registry_list":
            model_items: list[dict[str, Any]] = []
            for mid in self.registered_model_ids():
                m = self._models[mid]
                ents: list[tuple[str, dict[str, Any]]] = [
                    ("id", cv.str(m["id"])),
                    ("kind", cv.str(m["kind"])),
                    ("contract_sha256", cv.str(m["contract_sha256"])),
                    ("pinned", cv.bool(m["pinned"])),
                    ("portable", cv.bool(m["portable"])),
                ]
                if m.get("source") is not None:
                    ents.append(("source", cv.str(m["source"])))
                model_items.append(cv.obj(ents))
            tr_items: list[dict[str, Any]] = []
            for tid in self.registered_transition_ids():
                t = self._transitions[tid]
                ents = [
                    ("id", cv.str(t["id"])),
                    ("contract_sha256", cv.str(t["contract_sha256"])),
                    ("pinned", cv.bool(t["pinned"])),
                    ("portable", cv.bool(t["portable"])),
                ]
                if t.get("source") is not None:
                    ents.append(("source", cv.str(t["source"])))
                tr_items.append(cv.obj(ents))
            return make_domain_result(
                tool,
                cv.obj(
                    [
                        ("ok", cv.bool(True)),
                        ("models", cv.arr(model_items)),
                        ("transitions", cv.arr(tr_items)),
                    ]
                ),
                True,
            )

        if tool == "model_describe":
            entry_or_err = self._require_model_entry(args_map, tool, make_error_result)
            if entry_or_err[0] is False:
                return entry_or_err[1]
            entry = entry_or_err[1]
            inc_js_val = args_map.get("include_json_schema")
            inc_deps_val = args_map.get("include_dependencies")
            loss_pol_val = args_map.get("loss_policy")
            include_js = (
                bool(inc_js_val["v"])
                if inc_js_val is not None and inc_js_val["k"] == "bool"
                else False
            )
            include_deps = (
                bool(inc_deps_val["v"])
                if inc_deps_val is not None and inc_deps_val["k"] == "bool"
                else True
            )

            loss_policy: Literal["report", "strict", "embed"] = "report"
            if loss_pol_val is not None:
                if loss_pol_val["k"] != "string":
                    return make_error_result(
                        tool,
                        "INVALID_ARGUMENTS",
                        "loss_policy must be a string",
                        target_id=entry["id"],
                        artifact_sha=entry["contract_sha256"],
                    )
                lp = str(loss_pol_val["v"])
                if lp in ("annotate", "report"):
                    loss_policy = "report"
                elif lp in ("reject", "strict"):
                    loss_policy = "strict"
                elif lp in ("strip", "embed"):
                    loss_policy = "embed"
                else:
                    return make_error_result(
                        tool,
                        "INVALID_ARGUMENTS",
                        f"invalid loss_policy '{lp}'",
                        target_id=entry["id"],
                        artifact_sha=entry["contract_sha256"],
                    )

            out_entries: list[tuple[str, dict[str, Any]]] = [
                ("ok", cv.bool(True)),
                ("model_id", cv.str(entry["id"])),
                ("kind", cv.str(entry["kind"])),
                ("contract_sha256", cv.str(entry["contract_sha256"])),
                ("pinned", cv.bool(entry["pinned"])),
                ("portable", cv.bool(entry["portable"])),
                ("summary", _model_summary_to_core_value(entry["summary"])),
            ]
            if include_deps:
                graph = self._model_dependencies(entry)
                out_entries.append(("dependency_overview", _build_static_overview(graph)))
            if include_js:
                try:
                    target = entry["schema"] if entry["schema"] is not None else entry["model"]
                    js_res = to_json_schema(target, loss_policy=loss_policy)
                    out_entries.append(("json_schema", py_arg_to_core_value(js_res["schema"])))
                    out_entries.append(
                        (
                            "loss_report",
                            cv.obj(
                                [
                                    ("fidelity", cv.str(js_res["fidelity"])),
                                    (
                                        "losses",
                                        cv.arr(
                                            [
                                                cv.obj(
                                                    [
                                                        ("kind", cv.str(l_item["kind"])),
                                                        ("path", cv.str(l_item["path"])),
                                                        ("construct", cv.str(l_item["construct"])),
                                                        ("boundary", cv.str(l_item["boundary"])),
                                                        ("impact", cv.str(l_item["impact"])),
                                                        ("detail", cv.str(l_item["detail"])),
                                                    ]
                                                )
                                                for l_item in js_res["losses"]
                                            ]
                                        ),
                                    ),
                                ]
                            ),
                        )
                    )
                except Exception as exc:
                    return make_error_result(
                        tool,
                        "INVALID_ARGUMENTS",
                        str(exc) or "JSON Schema export failed under strict loss policy",
                        target_id=entry["id"],
                        artifact_sha=entry["contract_sha256"],
                    )
            return make_domain_result(
                tool,
                cv.obj(out_entries),
                True,
                target_id=entry["id"],
                artifact_sha=entry["contract_sha256"],
            )

        if tool == "model_validate":
            entry_or_err = self._require_model_entry(args_map, tool, make_error_result)
            if entry_or_err[0] is False:
                return entry_or_err[1]
            entry = entry_or_err[1]
            bound_ok, bound_res = self._extract_core_inputs(args_map, entry)
            if not bound_ok:
                return make_error_result(
                    tool,
                    bound_res["code"],
                    bound_res["message"],
                    target_id=entry["id"],
                    artifact_sha=entry["contract_sha256"],
                )
            fail_val = args_map.get("fail_on_warn")
            fail_on_warn = (
                bool(fail_val["v"]) if fail_val is not None and fail_val["k"] == "bool" else False
            )

            res = entry["model"].validate(bound_res)
            strip = "__value" if entry["kind"] == "schema" else None
            diags = [
                _core_diag_to_agent_diag({**d, "path": normalize_trace_path(d["path"], strip)})
                for d in res["diagnostics"]
            ]
            err_count = sum(1 for d in diags if d["severity"] == "error")
            warn_count = sum(1 for d in diags if d["severity"] == "warn")
            ok = err_count == 0 and (not fail_on_warn or warn_count == 0)
            payload = cv.obj(
                [
                    ("ok", cv.bool(ok)),
                    ("model_id", cv.str(entry["id"])),
                    ("kind", cv.str(entry["kind"])),
                    ("contract_sha256", cv.str(entry["contract_sha256"])),
                    ("portable", cv.bool(bool(res["portable"]))),
                    ("fail_on_warn", cv.bool(fail_on_warn)),
                    ("error_count", cv.int(err_count)),
                    ("warning_count", cv.int(warn_count)),
                    ("diagnostics", cv.arr([_agent_diag_to_core_value(d) for d in diags])),
                ]
            )
            return make_domain_result(
                tool,
                payload,
                ok,
                target_id=entry["id"],
                artifact_sha=entry["contract_sha256"],
            )

        if tool == "model_evaluate":
            entry_or_err = self._require_model_entry(args_map, tool, make_error_result)
            if entry_or_err[0] is False:
                return entry_or_err[1]
            entry = entry_or_err[1]
            bound_ok, bound_res = self._extract_core_inputs(args_map, entry)
            if not bound_ok:
                return make_error_result(
                    tool,
                    bound_res["code"],
                    bound_res["message"],
                    target_id=entry["id"],
                    artifact_sha=entry["contract_sha256"],
                )
            outputs_arg = args_map.get("outputs")
            requested_outputs: list[str] | None = None
            if outputs_arg is not None:
                if outputs_arg["k"] != "array" or any(
                    it["k"] != "string" for it in outputs_arg["items"]
                ):
                    return make_error_result(
                        tool,
                        "INVALID_ARGUMENTS",
                        "outputs must be an array of strings",
                        target_id=entry["id"],
                        artifact_sha=entry["contract_sha256"],
                    )
                requested_outputs = [str(it["v"]) for it in outputs_arg["items"]]
            elif entry["kind"] == "schema":
                requested_outputs = ["__value"]

            eval_res = entry["model"].evaluate(inputs=bound_res, outputs=requested_outputs)
            strip = "__value" if entry["kind"] == "schema" else None
            diags = [
                _core_diag_to_agent_diag({**d, "path": normalize_trace_path(d["path"], strip)})
                for d in eval_res["diagnostics"]
            ]

            redacted_set: set[str] = set()
            outputs_json_entries: list[tuple[str, dict[str, Any]]] = []
            outputs_entries: list[tuple[str, dict[str, Any]]] = []
            int_precision_loss = False
            outputs_val = eval_res["outputs_value"]
            outputs_json_map = eval_res["outputs_json"]
            for out_name in sorted(outputs_val.keys()):
                out_key = "$" if (entry["kind"] == "schema" and out_name == "__value") else out_name
                scrubbed = _redact_core_value(
                    outputs_val[out_name],
                    ["$" if out_name == "__value" else out_name],
                    self._policy_config["secret_policy"]["redact_paths"],
                    redacted_set,
                )
                json_text = (
                    core_value_to_json(scrubbed)
                    if redacted_set
                    else (outputs_json_map.get(out_name) or core_value_to_json(scrubbed))
                )
                outputs_json_entries.append((out_key, cv.str(json_text)))
                outputs_entries.append((out_key, scrubbed))
                _, host_loss = _core_value_to_host_json(scrubbed)
                if host_loss:
                    int_precision_loss = True
            redacted_paths = sorted(redacted_set)

            out_payload_entries: list[tuple[str, dict[str, Any]]] = [
                ("ok", cv.bool(bool(eval_res["ok"]))),
                ("model_id", cv.str(entry["id"])),
                ("kind", cv.str(entry["kind"])),
                ("contract_sha256", cv.str(entry["contract_sha256"])),
                ("portable", cv.bool(bool(eval_res["portable"]))),
                ("int_precision_loss", cv.bool(int_precision_loss)),
                ("outputs_json", cv.obj(outputs_json_entries)),
                ("outputs", cv.obj(outputs_entries)),
            ]
            if redacted_paths:
                out_payload_entries.append(
                    ("redacted_paths", cv.arr([cv.str(p) for p in redacted_paths]))
                )
            out_payload_entries.append(
                ("diagnostics", cv.arr([_agent_diag_to_core_value(d) for d in diags]))
            )
            return make_domain_result(
                tool,
                cv.obj(out_payload_entries),
                bool(eval_res["ok"]),
                target_id=entry["id"],
                artifact_sha=entry["contract_sha256"],
            )

        if tool == "model_explain":
            entry_or_err = self._require_model_entry(args_map, tool, make_error_result)
            if entry_or_err[0] is False:
                return entry_or_err[1]
            entry = entry_or_err[1]
            bound_ok, bound_res = self._extract_core_inputs(args_map, entry)
            if not bound_ok:
                return make_error_result(
                    tool,
                    bound_res["code"],
                    bound_res["message"],
                    target_id=entry["id"],
                    artifact_sha=entry["contract_sha256"],
                )
            tp_val = args_map.get("target_path")
            did_val = args_map.get("diagnostic_id")
            md_val = args_map.get("max_depth")
            target_path_filter = (
                _normalize_candidate_runtime_path(str(tp_val["v"]), entry)
                if tp_val is not None and tp_val["k"] == "string"
                else None
            )
            diag_id_filter = (
                str(did_val["v"]) if did_val is not None and did_val["k"] == "string" else None
            )
            max_depth = (
                max(1, int(md_val["v"])) if md_val is not None and md_val["k"] == "int" else 8
            )

            strip = "__value" if entry["kind"] == "schema" else None
            val_res = entry["model"].validate(bound_res)
            trace = entry["model"].trace_dependencies(
                bound_res, strip_root=strip, outputs=[strip] if strip else None
            )
            static_graph = self._model_dependencies(entry)

            diags_cv, violations_cv, editable_cv, non_editable_cv = self._build_explain_payload(
                entry,
                val_res["diagnostics"],
                trace,
                static_graph,
                strip,
                target_path_filter,
                diag_id_filter,
                max_depth,
            )
            ok = bool(val_res["ok"])
            payload = cv.obj(
                [
                    ("ok", cv.bool(ok)),
                    ("model_id", cv.str(entry["id"])),
                    ("kind", cv.str(entry["kind"])),
                    ("contract_sha256", cv.str(entry["contract_sha256"])),
                    ("portable", cv.bool(bool(val_res["portable"]))),
                    ("diagnostics", diags_cv),
                    ("violations", violations_cv),
                    ("editable_inputs", editable_cv),
                    ("non_editable_slots", non_editable_cv),
                ]
            )
            return make_domain_result(
                tool,
                payload,
                ok,
                target_id=entry["id"],
                artifact_sha=entry["contract_sha256"],
            )

        if tool == "model_impact":
            entry_or_err = self._require_model_entry(args_map, tool, make_error_result)
            if entry_or_err[0] is False:
                return entry_or_err[1]
            entry = entry_or_err[1]
            changed_arg = args_map.get("changed_paths")
            symbol_arg = args_map.get("symbol_ids")
            trans_arg = args_map.get("transitive")
            transitive = (
                bool(trans_arg["v"]) if trans_arg is not None and trans_arg["k"] == "bool" else True
            )

            changed_paths: list[str] = []
            if changed_arg is not None:
                if changed_arg["k"] != "array" or any(
                    it["k"] != "string" for it in changed_arg["items"]
                ):
                    return make_error_result(
                        tool,
                        "INVALID_ARGUMENTS",
                        "changed_paths must be an array of strings",
                        target_id=entry["id"],
                        artifact_sha=entry["contract_sha256"],
                    )
                changed_paths = [str(it["v"]) for it in changed_arg["items"]]
            symbol_ids: list[str] = []
            if symbol_arg is not None:
                if symbol_arg["k"] != "array" or any(
                    it["k"] != "string" for it in symbol_arg["items"]
                ):
                    return make_error_result(
                        tool,
                        "INVALID_ARGUMENTS",
                        "symbol_ids must be an array of strings",
                        target_id=entry["id"],
                        artifact_sha=entry["contract_sha256"],
                    )
                symbol_ids = [str(it["v"]) for it in symbol_arg["items"]]

            static_graph = self._model_dependencies(entry)
            mode: Literal["static", "runtime"] = "runtime" if has_runtime_inputs else "static"
            impact_trace: dict[str, Any] | None = None
            if has_runtime_inputs:
                bound_ok, bound_res = self._extract_core_inputs(args_map, entry)
                if not bound_ok:
                    return make_error_result(
                        tool,
                        bound_res["code"],
                        bound_res["message"],
                        target_id=entry["id"],
                        artifact_sha=entry["contract_sha256"],
                    )
                strip = "__value" if entry["kind"] == "schema" else None
                impact_trace = entry["model"].trace_dependencies(
                    bound_res, strip_root=strip, outputs=[strip] if strip else None
                )

            impact_cv = self._build_impact_payload(
                entry, mode, static_graph, impact_trace, changed_paths, symbol_ids, transitive
            )
            return make_domain_result(
                tool,
                impact_cv,
                True,
                target_id=entry["id"],
                artifact_sha=entry["contract_sha256"],
            )

        if tool == "transition_describe":
            entry_or_err = self._require_transition_entry(args_map, tool, make_error_result)
            if entry_or_err[0] is False:
                return entry_or_err[1]
            entry = entry_or_err[1]
            payload = cv.obj(
                [
                    ("ok", cv.bool(True)),
                    ("transition_id", cv.str(entry["id"])),
                    ("contract_sha256", cv.str(entry["contract_sha256"])),
                    ("pinned", cv.bool(entry["pinned"])),
                    ("portable", cv.bool(entry["portable"])),
                    (
                        "inspection",
                        _transition_inspection_to_core_value(
                            entry["envelope"], entry["inspection"]
                        ),
                    ),
                ]
            )
            return make_domain_result(
                tool,
                payload,
                True,
                target_id=entry["id"],
                artifact_sha=entry["contract_sha256"],
            )

        if tool == "transition_check":
            entry_or_err = self._require_transition_entry(args_map, tool, make_error_result)
            if entry_or_err[0] is False:
                return entry_or_err[1]
            entry = entry_or_err[1]
            op_val = args_map.get("operation")
            op = (
                "check" if op_val is None else (str(op_val["v"]) if op_val["k"] == "string" else "")
            )
            if op not in ("check", "invariants", "trace", "merge"):
                return make_error_result(
                    tool,
                    "INVALID_ARGUMENTS",
                    "operation must be 'check' | 'invariants' | 'trace' | 'merge'",
                    target_id=entry["id"],
                    artifact_sha=entry["contract_sha256"],
                )
            tr_val = args_map.get("transition")
            tr_name = str(tr_val["v"]) if tr_val is not None and tr_val["k"] == "string" else None
            inc_val = args_map.get("incremental")
            incremental = (
                bool(inc_val["v"]) if inc_val is not None and inc_val["k"] == "bool" else True
            )
            det_val = args_map.get("enforce_deterministic_match")
            enforce_det = (
                bool(det_val["v"]) if det_val is not None and det_val["k"] == "bool" else True
            )

            if op == "invariants":
                b_ok, b_val = self._extract_state_or_event_core(args_map, "before", "before_json")
                if not b_ok:
                    return make_error_result(
                        tool,
                        b_val["code"],
                        b_val["message"],
                        target_id=entry["id"],
                        artifact_sha=entry["contract_sha256"],
                    )
                a_ok, a_val = self._extract_state_or_event_core(args_map, "after", "after_json")
                if not a_ok:
                    return make_error_result(
                        tool,
                        a_val["code"],
                        a_val["message"],
                        target_id=entry["id"],
                        artifact_sha=entry["contract_sha256"],
                    )
                res = entry["compiled"].check_invariants_core(b_val, a_val, incremental=incremental)
                out_entries = [
                    ("ok", cv.bool(bool(res["ok"]))),
                    ("transition_id", cv.str(entry["id"])),
                    ("operation", cv.str("invariants")),
                    ("contract_sha256", cv.str(entry["contract_sha256"])),
                    ("portable", cv.bool(bool(res["portable"]))),
                ]
                if res.get("before_hash") is not None:
                    out_entries.append(("before_hash", cv.str(res["before_hash"])))
                if res.get("after_hash") is not None:
                    out_entries.append(("after_hash", cv.str(res["after_hash"])))
                if res.get("stuttering") is not None:
                    out_entries.append(("stuttering", cv.bool(bool(res["stuttering"]))))
                if res.get("diff") is not None:
                    out_entries.append(("diff", _state_diff_to_core_value(res["diff"])))
                out_entries.append(
                    ("issues", cv.arr([_transition_issue_to_core_value(i) for i in res["issues"]]))
                )
                return make_domain_result(
                    tool,
                    cv.obj(out_entries),
                    bool(res["ok"]),
                    target_id=entry["id"],
                    artifact_sha=entry["contract_sha256"],
                )

            if op == "trace":
                s_ok, states_val = self._extract_states_array(args_map)
                if not s_ok:
                    return make_error_result(
                        tool,
                        states_val["code"],
                        states_val["message"],
                        target_id=entry["id"],
                        artifact_sha=entry["contract_sha256"],
                    )
                steps_arg = args_map.get("steps")
                if steps_arg is None or steps_arg["k"] != "array":
                    return make_error_result(
                        tool,
                        "INVALID_ARGUMENTS",
                        "trace requires steps array",
                        target_id=entry["id"],
                        artifact_sha=entry["contract_sha256"],
                    )
                st_ok, steps_val = self._decode_trace_steps(steps_arg["items"])
                if not st_ok:
                    return make_error_result(
                        tool,
                        steps_val["code"],
                        steps_val["message"],
                        target_id=entry["id"],
                        artifact_sha=entry["contract_sha256"],
                    )
                res = entry["compiled"].check_trace_core(
                    states_val,
                    steps_val,
                    incremental=incremental,
                    enforce_deterministic_match=enforce_det,
                )
                out_entries = [
                    ("ok", cv.bool(bool(res["ok"]))),
                    ("transition_id", cv.str(entry["id"])),
                    ("operation", cv.str("trace")),
                    ("contract_sha256", cv.str(entry["contract_sha256"])),
                    ("portable", cv.bool(entry["portable"])),
                ]
                if res.get("final_hash") is not None:
                    out_entries.append(("final_hash", cv.str(res["final_hash"])))
                out_entries.append(("hashes", cv.arr([cv.str(h) for h in res["hashes"]])))
                out_entries.append(("steps", self._encode_trace_steps(res["steps"])))
                out_entries.append(
                    ("issues", cv.arr([_transition_issue_to_core_value(i) for i in res["issues"]]))
                )
                return make_domain_result(
                    tool,
                    cv.obj(out_entries),
                    bool(res["ok"]),
                    target_id=entry["id"],
                    artifact_sha=entry["contract_sha256"],
                )

            if op == "merge":
                base_ok, base_val = self._extract_state_or_event_core(args_map, "base", "base_json")
                if not base_ok:
                    return make_error_result(
                        tool,
                        base_val["code"],
                        base_val["message"],
                        target_id=entry["id"],
                        artifact_sha=entry["contract_sha256"],
                    )
                left_ok, left_val = self._extract_state_or_event_core(args_map, "left", "left_json")
                if not left_ok:
                    return make_error_result(
                        tool,
                        left_val["code"],
                        left_val["message"],
                        target_id=entry["id"],
                        artifact_sha=entry["contract_sha256"],
                    )
                right_ok, right_val = self._extract_state_or_event_core(
                    args_map, "right", "right_json"
                )
                if not right_ok:
                    return make_error_result(
                        tool,
                        right_val["code"],
                        right_val["message"],
                        target_id=entry["id"],
                        artifact_sha=entry["contract_sha256"],
                    )
                pol_val = args_map.get("policy")
                raw_policy = (
                    str(pol_val["v"])
                    if pol_val is not None and pol_val["k"] == "string"
                    else "disjoint_entity_merge"
                )
                if raw_policy in ("fail_on_conflict", "optimistic_serialize"):
                    merge_policy = "optimistic_serialize"
                elif raw_policy in ("disjoint_entity_merge", "custom_domain_resolver"):
                    merge_policy = raw_policy
                else:
                    return make_error_result(
                        tool,
                        "INVALID_ARGUMENTS",
                        f"invalid merge policy: {raw_policy}",
                        target_id=entry["id"],
                        artifact_sha=entry["contract_sha256"],
                    )

                res = entry["compiled"].check_concurrent_merge_core(
                    base_val, left_val, right_val, policy=merge_policy, incremental=incremental
                )
                out_entries = [
                    ("ok", cv.bool(bool(res["ok"]))),
                    ("transition_id", cv.str(entry["id"])),
                    ("operation", cv.str("merge")),
                    ("contract_sha256", cv.str(entry["contract_sha256"])),
                    ("portable", cv.bool(entry["portable"])),
                    ("policy", cv.str(res["policy"])),
                ]
                if res.get("merged_hash") is not None:
                    out_entries.append(("merged_hash", cv.str(res["merged_hash"])))
                if res.get("merged_state") is not None:
                    canon_core = entry["compiled"].to_canonical_state_core_value(
                        res["merged_state"]
                    )
                    out_entries.append(
                        ("merged_state_json", cv.str(core_value_to_json(canon_core)))
                    )
                    out_entries.append(("merged_state", canon_core))
                conflict_items: list[dict[str, Any]] = []
                for c in res["conflicts"]:
                    c_entries: list[tuple[str, dict[str, Any]]] = [("kind", cv.str(c["kind"]))]
                    if c.get("entity_type") is not None:
                        c_entries.append(("entity_type", cv.str(c["entity_type"])))
                    if c.get("key") is not None:
                        c_entries.append(("key", cv.str(c["key"])))
                    if c.get("field") is not None:
                        c_entries.append(("field", cv.str(c["field"])))
                    c_entries.append(("path", cv.str(c["path"])))
                    c_entries.append(("decl_path", cv.str(c["decl_path"])))
                    if c.get("base") is not None:
                        c_entries.append(("base", py_arg_to_core_value(c["base"])))
                    if c.get("left") is not None:
                        c_entries.append(("left", py_arg_to_core_value(c["left"])))
                    if c.get("right") is not None:
                        c_entries.append(("right", py_arg_to_core_value(c["right"])))
                    c_entries.append(("message", cv.str(c["message"])))
                    conflict_items.append(cv.obj(c_entries))
                out_entries.append(("conflicts", cv.arr(conflict_items)))
                out_entries.append(
                    ("issues", cv.arr([_transition_issue_to_core_value(i) for i in res["issues"]]))
                )
                return make_domain_result(
                    tool,
                    cv.obj(out_entries),
                    bool(res["ok"]),
                    target_id=entry["id"],
                    artifact_sha=entry["contract_sha256"],
                )

            # Default operation == "check"
            b_ok, b_val = self._extract_state_or_event_core(args_map, "before", "before_json")
            if not b_ok:
                return make_error_result(
                    tool,
                    b_val["code"],
                    b_val["message"],
                    target_id=entry["id"],
                    artifact_sha=entry["contract_sha256"],
                )
            e_ok, e_val = self._extract_state_or_event_core(
                args_map, "event", "event_json", optional=True
            )
            if not e_ok:
                return make_error_result(
                    tool,
                    e_val["code"],
                    e_val["message"],
                    target_id=entry["id"],
                    artifact_sha=entry["contract_sha256"],
                )
            a_ok, a_val = self._extract_state_or_event_core(args_map, "after", "after_json")
            if not a_ok:
                return make_error_result(
                    tool,
                    a_val["code"],
                    a_val["message"],
                    target_id=entry["id"],
                    artifact_sha=entry["contract_sha256"],
                )
            res = entry["compiled"].check_core(
                b_val,
                e_val if e_val is not None else cv.obj([]),
                a_val,
                transition=tr_name,
                incremental=incremental,
                enforce_deterministic_match=enforce_det,
            )
            out_entries = [
                ("ok", cv.bool(bool(res["ok"]))),
                ("transition_id", cv.str(entry["id"])),
                ("operation", cv.str("check")),
                ("contract_sha256", cv.str(entry["contract_sha256"])),
                ("portable", cv.bool(bool(res["portable"]))),
            ]
            if res.get("transition") is not None:
                out_entries.append(("transition", cv.str(res["transition"])))
            if res.get("before_hash") is not None:
                out_entries.append(("before_hash", cv.str(res["before_hash"])))
            if res.get("after_hash") is not None:
                out_entries.append(("after_hash", cv.str(res["after_hash"])))
            if res.get("stuttering") is not None:
                out_entries.append(("stuttering", cv.bool(bool(res["stuttering"]))))
            if res.get("diff") is not None:
                out_entries.append(("diff", _state_diff_to_core_value(res["diff"])))
            out_entries.append(
                ("issues", cv.arr([_transition_issue_to_core_value(i) for i in res["issues"]]))
            )
            return make_domain_result(
                tool,
                cv.obj(out_entries),
                bool(res["ok"]),
                target_id=entry["id"],
                artifact_sha=entry["contract_sha256"],
            )

        if tool == "transition_apply":
            entry_or_err = self._require_transition_entry(args_map, tool, make_error_result)
            if entry_or_err[0] is False:
                return entry_or_err[1]
            entry = entry_or_err[1]
            op_val = args_map.get("operation")
            op = (
                "apply" if op_val is None else (str(op_val["v"]) if op_val["k"] == "string" else "")
            )
            if op not in ("apply", "simulate_trace"):
                return make_error_result(
                    tool,
                    "INVALID_ARGUMENTS",
                    "operation must be 'apply' | 'simulate_trace'",
                    target_id=entry["id"],
                    artifact_sha=entry["contract_sha256"],
                )
            b_ok, b_val = self._extract_state_or_event_core(args_map, "before", "before_json")
            if not b_ok:
                return make_error_result(
                    tool,
                    b_val["code"],
                    b_val["message"],
                    target_id=entry["id"],
                    artifact_sha=entry["contract_sha256"],
                )
            inc_val = args_map.get("incremental")
            incremental = (
                bool(inc_val["v"]) if inc_val is not None and inc_val["k"] == "bool" else True
            )

            if op == "simulate_trace":
                steps_arg = args_map.get("steps")
                if steps_arg is None or steps_arg["k"] != "array":
                    return make_error_result(
                        tool,
                        "INVALID_ARGUMENTS",
                        "simulate_trace requires steps array",
                        target_id=entry["id"],
                        artifact_sha=entry["contract_sha256"],
                    )
                st_ok, steps_val = self._decode_trace_steps(steps_arg["items"])
                if not st_ok:
                    return make_error_result(
                        tool,
                        steps_val["code"],
                        steps_val["message"],
                        target_id=entry["id"],
                        artifact_sha=entry["contract_sha256"],
                    )
                stop_val = args_map.get("stop_on_error")
                stop_on_error = (
                    bool(stop_val["v"])
                    if stop_val is not None and stop_val["k"] == "bool"
                    else True
                )
                ms_val = args_map.get("max_steps")
                max_steps = (
                    int(ms_val["v"]) if ms_val is not None and ms_val["k"] == "int" else None
                )
                res = entry["compiled"].simulate_trace_core(
                    b_val,
                    steps_val,
                    incremental=incremental,
                    stop_on_error=stop_on_error,
                    max_steps=max_steps,
                )
                redacted_set = set()
                int_loss = False
                out_entries = [
                    ("ok", cv.bool(bool(res["ok"]))),
                    ("transition_id", cv.str(entry["id"])),
                    ("operation", cv.str("simulate_trace")),
                    ("contract_sha256", cv.str(entry["contract_sha256"])),
                    ("portable", cv.bool(entry["portable"])),
                ]
                final_state_cv: dict[str, Any] | None = None
                if res.get("final_state") is not None:
                    raw_canon = entry["compiled"].to_canonical_state_core_value(res["final_state"])
                    final_state_cv = _redact_core_value(
                        raw_canon,
                        ["$"],
                        self._policy_config["secret_policy"]["redact_paths"],
                        redacted_set,
                    )
                    _, host_loss = _core_value_to_host_json(final_state_cv)
                    if host_loss:
                        int_loss = True
                out_entries.append(("int_precision_loss", cv.bool(int_loss)))
                if res.get("final_hash") is not None:
                    out_entries.append(("final_hash", cv.str(res["final_hash"])))
                if final_state_cv is not None:
                    out_entries.append(
                        ("final_state_json", cv.str(core_value_to_json(final_state_cv)))
                    )
                    out_entries.append(("final_state", final_state_cv))
                out_entries.append(("hashes", cv.arr([cv.str(h) for h in res["hashes"]])))
                out_entries.append(("steps", self._encode_trace_steps(res["steps"])))
                redacted_paths = sorted(redacted_set)
                if redacted_paths:
                    out_entries.append(
                        ("redacted_paths", cv.arr([cv.str(p) for p in redacted_paths]))
                    )
                out_entries.append(
                    ("issues", cv.arr([_transition_issue_to_core_value(i) for i in res["issues"]]))
                )
                return make_domain_result(
                    tool,
                    cv.obj(out_entries),
                    bool(res["ok"]),
                    target_id=entry["id"],
                    artifact_sha=entry["contract_sha256"],
                )

            e_ok, e_val = self._extract_state_or_event_core(
                args_map, "event", "event_json", optional=True
            )
            if not e_ok:
                return make_error_result(
                    tool,
                    e_val["code"],
                    e_val["message"],
                    target_id=entry["id"],
                    artifact_sha=entry["contract_sha256"],
                )
            tr_val = args_map.get("transition")
            tr_name = str(tr_val["v"]) if tr_val is not None and tr_val["k"] == "string" else None
            res = entry["compiled"].apply_core(
                b_val,
                e_val if e_val is not None else cv.obj([]),
                transition=tr_name,
                incremental=incremental,
            )
            redacted_set = set()
            int_loss = False
            after_state_cv: dict[str, Any] | None = None
            if res.get("after_state") is not None:
                raw_canon = entry["compiled"].to_canonical_state_core_value(res["after_state"])
                after_state_cv = _redact_core_value(
                    raw_canon,
                    ["$"],
                    self._policy_config["secret_policy"]["redact_paths"],
                    redacted_set,
                )
                _, host_loss = _core_value_to_host_json(after_state_cv)
                if host_loss:
                    int_loss = True
            redacted_paths = sorted(redacted_set)
            out_entries = [
                ("ok", cv.bool(bool(res["ok"]))),
                ("transition_id", cv.str(entry["id"])),
                ("operation", cv.str("apply")),
                ("contract_sha256", cv.str(entry["contract_sha256"])),
                ("portable", cv.bool(bool(res["portable"]))),
                ("int_precision_loss", cv.bool(int_loss)),
            ]
            if res.get("transition") is not None:
                out_entries.append(("transition", cv.str(res["transition"])))
            if res.get("before_hash") is not None:
                out_entries.append(("before_hash", cv.str(res["before_hash"])))
            if res.get("after_hash") is not None:
                out_entries.append(("after_hash", cv.str(res["after_hash"])))
            if res.get("stuttering") is not None:
                out_entries.append(("stuttering", cv.bool(bool(res["stuttering"]))))
            if after_state_cv is not None:
                out_entries.append(("after_state_json", cv.str(core_value_to_json(after_state_cv))))
                out_entries.append(("after_state", after_state_cv))
            if res.get("diff") is not None:
                out_entries.append(("diff", _state_diff_to_core_value(res["diff"])))
            if redacted_paths:
                out_entries.append(("redacted_paths", cv.arr([cv.str(p) for p in redacted_paths])))
            out_entries.append(
                ("issues", cv.arr([_transition_issue_to_core_value(i) for i in res["issues"]]))
            )
            return make_domain_result(
                tool,
                cv.obj(out_entries),
                bool(res["ok"]),
                target_id=entry["id"],
                artifact_sha=entry["contract_sha256"],
            )

        if tool == "policy_register_model":
            mid_val = args_map.get("model_id")
            ir_val = args_map.get("model_ir_json")
            if (
                mid_val is None
                or mid_val["k"] != "string"
                or not mid_val["v"]
                or ir_val is None
                or ir_val["k"] != "string"
            ):
                return make_error_result(
                    tool,
                    "INVALID_ARGUMENTS",
                    "policy_register_model requires string model_id and model_ir_json",
                )
            mid = str(mid_val["v"])
            prev = self._models.get(mid)
            if self._policy_config["rule_policy"] == "locked":
                return make_error_result(
                    tool,
                    "AUTH_RULE_LOCKED",
                    "rule registration is forbidden when rule_policy='locked'",
                    target_id=mid,
                    auth_code="AUTH_RULE_LOCKED",
                    prev_sha=prev["contract_sha256"] if prev else None,
                )
            if prev is not None and (
                self._policy_config["rule_policy"] == "append_only" or prev["pinned"]
            ):
                return make_error_result(
                    tool,
                    "AUTH_RULE_PINNED",
                    f"model '{mid}' is pinned and cannot be replaced under current rule_policy",
                    target_id=mid,
                    auth_code="AUTH_RULE_PINNED",
                    prev_sha=prev["contract_sha256"],
                )

            parsed = parse_ir(str(ir_val["v"]), f"<policy:{mid}>")
            if not parsed["ok"] or parsed["envelope"] is None:
                diags = parsed["diagnostics"]
                return make_error_result(
                    tool,
                    "COMPILE_ERROR",
                    diags[0]["message"] if diags else "invalid model_ir_json",
                    target_id=mid,
                    prev_sha=prev["contract_sha256"] if prev else None,
                )
            cand_env = parsed["envelope"]
            exts = _collect_ir_extensions(cand_env)
            ext_ok, ext_msg = _check_extension_policy(exts, self._policy_config["extension_policy"])
            if not ext_ok:
                return make_error_result(
                    tool,
                    "AUTH_EXTENSION_DENIED",
                    ext_msg or "extension denied",
                    target_id=mid,
                    auth_code="AUTH_EXTENSION_DENIED",
                    prev_sha=prev["contract_sha256"] if prev else None,
                )

            canon_json = serialize_ir(cand_env)
            new_sha = _sha256_hex([canon_json])
            expected_sha_val = args_map.get("expected_sha256")
            if expected_sha_val is not None:
                if expected_sha_val["k"] != "string":
                    return make_error_result(
                        tool, "INVALID_ARGUMENTS", "expected_sha256 must be a string", target_id=mid
                    )
                if expected_sha_val["v"] != new_sha:
                    return make_error_result(
                        tool,
                        "AUTH_HASH_MISMATCH",
                        (
                            f"expected_sha256 {expected_sha_val['v']} "
                            f"did not match compiled digest {new_sha}"
                        ),
                        target_id=mid,
                        auth_code="AUTH_HASH_MISMATCH",
                        prev_sha=prev["contract_sha256"] if prev else None,
                        artifact_sha=new_sha,
                    )

            comp_res = compile_model(
                cand_env,
                allow_extensions=self._policy_config["extension_policy"]["allowed_extensions"],
            )
            if not comp_res["ok"] or comp_res["model"] is None:
                diags = comp_res["diagnostics"]
                return make_error_result(
                    tool,
                    "COMPILE_ERROR",
                    diags[0]["message"] if diags else "model compilation failed",
                    target_id=mid,
                    prev_sha=prev["contract_sha256"] if prev else None,
                )

            rule_delta: dict[str, Any] | None = None
            if prev is not None:
                rule_delta = compute_model_rule_delta(prev["envelope"], cand_env)
                if self._policy_config["forbid_rule_weakening"] and rule_delta["rule_weakened"]:
                    return make_error_result(
                        tool,
                        "AUTH_RULE_WEAKENED",
                        f"model update for '{mid}' weakens validation rules and was rejected",
                        target_id=mid,
                        auth_code="AUTH_RULE_WEAKENED",
                        prev_sha=prev["contract_sha256"],
                        artifact_sha=new_sha,
                        rule_delta=rule_delta,
                    )

            pinned_val = args_map.get("pinned")
            next_pinned = (
                bool(pinned_val["v"])
                if pinned_val is not None and pinned_val["k"] == "bool"
                else False
            )
            comp_model = comp_res["model"]
            summary = comp_model.inspect()
            self._models[mid] = {
                "id": mid,
                "kind": "model",
                "envelope": cand_env,
                "model": comp_model,
                "schema": None,
                "contract_sha256": new_sha,
                "pinned": next_pinned,
                "portable": bool(summary["portable"]),
                "source": None,
                "summary": summary,
                "member_kinds": _collect_member_kind_index(summary),
                "sole_input_name": _find_sole_input_name(summary),
            }
            out_entries = [
                ("ok", cv.bool(True)),
                ("id", cv.str(mid)),
                ("kind", cv.str("model")),
                ("replaced", cv.bool(prev is not None)),
                ("contract_sha256", cv.str(new_sha)),
                ("pinned", cv.bool(next_pinned)),
                ("portable", cv.bool(bool(summary["portable"]))),
            ]
            if rule_delta is not None:
                out_entries.append(("rule_delta", _rule_delta_to_core_value(rule_delta)))
            return make_domain_result(
                tool,
                cv.obj(out_entries),
                True,
                target_id=mid,
                prev_sha=prev["contract_sha256"] if prev else None,
                artifact_sha=new_sha,
                rule_delta=rule_delta,
            )

        if tool == "policy_register_transition":
            tid_val = args_map.get("transition_id")
            tr_json_val = args_map.get("transition_ir_json")
            if (
                tid_val is None
                or tid_val["k"] != "string"
                or not tid_val["v"]
                or tr_json_val is None
                or tr_json_val["k"] != "string"
            ):
                return make_error_result(
                    tool,
                    "INVALID_ARGUMENTS",
                    "policy_register_transition requires string transition_id "
                    "and transition_ir_json",
                )
            tid = str(tid_val["v"])
            prev = self._transitions.get(tid)
            if self._policy_config["rule_policy"] == "locked":
                return make_error_result(
                    tool,
                    "AUTH_RULE_LOCKED",
                    "rule registration is forbidden when rule_policy='locked'",
                    target_id=tid,
                    auth_code="AUTH_RULE_LOCKED",
                    prev_sha=prev["contract_sha256"] if prev else None,
                )
            if prev is not None and (
                self._policy_config["rule_policy"] == "append_only" or prev["pinned"]
            ):
                return make_error_result(
                    tool,
                    "AUTH_RULE_PINNED",
                    f"transition '{tid}' is pinned and cannot be replaced "
                    "under current rule_policy",
                    target_id=tid,
                    auth_code="AUTH_RULE_PINNED",
                    prev_sha=prev["contract_sha256"],
                )

            tr_text = str(tr_json_val["v"])
            ext_pol = self._policy_config["extension_policy"]
            probe_exts = (
                ["__probe__", *ext_pol["allowed_extensions"]]
                if ext_pol["allow_non_portable"]
                else []
            )
            parsed_raw = parse_transition_ir(tr_text, allow_extensions=probe_exts)
            try:
                raw_obj = json.loads(tr_text)
            except Exception:
                raw_obj = None
            if isinstance(raw_obj, Mapping) and isinstance(raw_obj.get("extensions"), Sequence):
                raw_sm = raw_obj.get("state_model")
                probe_env: dict[str, Any] = {
                    "transition_ir_version": str(raw_obj.get("transition_ir_version") or ""),
                    "extensions": list(raw_obj["extensions"]),
                    "state_model": (
                        raw_sm
                        if isinstance(raw_sm, Mapping)
                        else {
                            "ir_version": IR_VERSION,
                            "entry": "",
                            "modules": [],
                            "extensions": [],
                        }
                    ),
                }
                if isinstance(raw_obj.get("event_model"), Mapping):
                    probe_env["event_model"] = raw_obj["event_model"]
                all_exts = _collect_ir_extensions(probe_env)
                ext_ok, ext_msg = _check_extension_policy(all_exts, ext_pol)
                if not ext_ok:
                    return make_error_result(
                        tool,
                        "AUTH_EXTENSION_DENIED",
                        ext_msg or "extension denied",
                        target_id=tid,
                        auth_code="AUTH_EXTENSION_DENIED",
                        prev_sha=prev["contract_sha256"] if prev else None,
                    )

            parsed = parse_transition_ir(tr_text, allow_extensions=ext_pol["allowed_extensions"])
            if not parsed["ok"] or parsed["envelope"] is None:
                diags = parsed["diagnostics"] or parsed_raw["diagnostics"]
                return make_error_result(
                    tool,
                    "COMPILE_ERROR",
                    diags[0]["message"] if diags else "invalid transition_ir_json",
                    target_id=tid,
                    prev_sha=prev["contract_sha256"] if prev else None,
                )
            cand_env = parsed["envelope"]
            all_exts = _collect_ir_extensions(cand_env)
            ext_ok, ext_msg = _check_extension_policy(all_exts, ext_pol)
            if not ext_ok:
                return make_error_result(
                    tool,
                    "AUTH_EXTENSION_DENIED",
                    ext_msg or "extension denied",
                    target_id=tid,
                    auth_code="AUTH_EXTENSION_DENIED",
                    prev_sha=prev["contract_sha256"] if prev else None,
                )

            canon_json = serialize_transition_ir(cand_env)
            new_sha = _sha256_hex([canon_json])
            expected_sha_val = args_map.get("expected_sha256")
            if expected_sha_val is not None:
                if expected_sha_val["k"] != "string":
                    return make_error_result(
                        tool, "INVALID_ARGUMENTS", "expected_sha256 must be a string", target_id=tid
                    )
                if expected_sha_val["v"] != new_sha:
                    return make_error_result(
                        tool,
                        "AUTH_HASH_MISMATCH",
                        (
                            f"expected_sha256 {expected_sha_val['v']} "
                            f"did not match compiled digest {new_sha}"
                        ),
                        target_id=tid,
                        auth_code="AUTH_HASH_MISMATCH",
                        prev_sha=prev["contract_sha256"] if prev else None,
                        artifact_sha=new_sha,
                    )

            try:
                compiled = compile_transition(
                    cand_env, allow_extensions=ext_pol["allowed_extensions"]
                )
            except TransitionError as exc:
                return make_error_result(
                    tool,
                    "COMPILE_ERROR",
                    str(exc) or "transition compilation failed",
                    target_id=tid,
                    prev_sha=prev["contract_sha256"] if prev else None,
                )
            except Exception as exc:
                return make_error_result(
                    tool,
                    "COMPILE_ERROR",
                    str(exc) or "transition compilation failed",
                    target_id=tid,
                    prev_sha=prev["contract_sha256"] if prev else None,
                )

            rule_delta = None
            if prev is not None:
                rule_delta = compute_transition_rule_delta(prev["envelope"], cand_env)
                if self._policy_config["forbid_rule_weakening"] and rule_delta["rule_weakened"]:
                    return make_error_result(
                        tool,
                        "AUTH_RULE_WEAKENED",
                        f"transition update for '{tid}' weakens validation/transition "
                        "rules and was rejected",
                        target_id=tid,
                        auth_code="AUTH_RULE_WEAKENED",
                        prev_sha=prev["contract_sha256"],
                        artifact_sha=new_sha,
                        rule_delta=rule_delta,
                    )

            pinned_val = args_map.get("pinned")
            next_pinned = (
                bool(pinned_val["v"])
                if pinned_val is not None and pinned_val["k"] == "bool"
                else False
            )
            portable = len(all_exts) == 0
            self._transitions[tid] = {
                "id": tid,
                "envelope": cand_env,
                "compiled": compiled,
                "contract_sha256": new_sha,
                "pinned": next_pinned,
                "portable": portable,
                "source": None,
                "inspection": compiled.inspect(),
            }
            out_entries = [
                ("ok", cv.bool(True)),
                ("id", cv.str(tid)),
                ("kind", cv.str("transition")),
                ("replaced", cv.bool(prev is not None)),
                ("contract_sha256", cv.str(new_sha)),
                ("pinned", cv.bool(next_pinned)),
                ("portable", cv.bool(portable)),
            ]
            if rule_delta is not None:
                out_entries.append(("rule_delta", _rule_delta_to_core_value(rule_delta)))
            return make_domain_result(
                tool,
                cv.obj(out_entries),
                True,
                target_id=tid,
                prev_sha=prev["contract_sha256"] if prev else None,
                artifact_sha=new_sha,
                rule_delta=rule_delta,
            )

        # audit_log
        since_val = args_map.get("since_seq")
        limit_val = args_map.get("limit")
        since_seq = int(since_val["v"]) if since_val is not None and since_val["k"] == "int" else 0
        limit = int(limit_val["v"]) if limit_val is not None and limit_val["k"] == "int" else None
        if (since_val is not None and since_val["k"] != "int") or since_seq < 0:
            return make_error_result(
                tool, "INVALID_ARGUMENTS", "since_seq must be a non-negative integer"
            )
        if limit_val is not None and (limit_val["k"] != "int" or (limit or 0) < 1):
            return make_error_result(tool, "INVALID_ARGUMENTS", "limit must be a positive integer")
        filtered = [r for r in self._audit if int(r["seq"]) >= since_seq]
        sliced = filtered[:limit] if limit is not None else filtered
        allowed_count = sum(1 for r in self._audit if r["status"] == "allowed")
        denied_count = sum(1 for r in self._audit if r["status"] == "denied")
        error_count = sum(1 for r in self._audit if r["status"] == "error")
        payload = cv.obj(
            [
                ("ok", cv.bool(True)),
                ("chain_valid", cv.bool(self.verify_audit_chain())),
                ("total_count", cv.int(len(self._audit))),
                ("allowed_count", cv.int(allowed_count)),
                ("denied_count", cv.int(denied_count)),
                ("error_count", cv.int(error_count)),
                ("records", cv.arr([_audit_record_to_core_value(r) for r in sliced])),
            ]
        )
        return make_domain_result(tool, payload, True)

    callToolCore = call_tool_core

    def _model_dependencies(self, entry: Mapping[str, Any]) -> dict[str, Any]:
        if entry["schema"] is not None:
            return entry["schema"].dependencies()
        if entry["kind"] == "schema":
            entry_id = entry["envelope"]["entry"]
            entry_mod = next(
                (m for m in entry["envelope"]["modules"] if m["id"] == entry_id),
                entry["envelope"]["modules"][0],
            )
            has_root = any(
                d["d"] == "type" and d["name"] == "__Root" for d in entry_mod["declarations"]
            )
            strip_spec: dict[str, str] = {"input_name": "__value"}
            if has_root:
                strip_spec["type_name"] = "__Root"
            return entry["model"].dependencies(strip_root=strip_spec)
        return entry["model"].dependencies()

    def _require_model_entry(
        self,
        args_map: Mapping[str, dict[str, Any]],
        tool: str,
        make_err: Callable[..., dict[str, Any]],
    ) -> tuple[bool, dict[str, Any]]:
        id_val = args_map.get("model_id")
        if id_val is None or id_val["k"] != "string" or not id_val["v"]:
            return False, make_err(tool, "INVALID_ARGUMENTS", "model_id must be a non-empty string")
        entry = self._models.get(str(id_val["v"]))
        if entry is None:
            return False, make_err(
                tool,
                "ARTIFACT_NOT_FOUND",
                f"unknown model_id: {id_val['v']}",
                target_id=id_val["v"],
            )
        return True, entry

    def _require_transition_entry(
        self,
        args_map: Mapping[str, dict[str, Any]],
        tool: str,
        make_err: Callable[..., dict[str, Any]],
    ) -> tuple[bool, dict[str, Any]]:
        id_val = args_map.get("transition_id")
        if id_val is None or id_val["k"] != "string" or not id_val["v"]:
            return (
                False,
                make_err(tool, "INVALID_ARGUMENTS", "transition_id must be a non-empty string"),
            )
        entry = self._transitions.get(str(id_val["v"]))
        if entry is None:
            return False, make_err(
                tool,
                "ARTIFACT_NOT_FOUND",
                f"unknown transition_id: {id_val['v']}",
                target_id=id_val["v"],
            )
        return True, entry

    def _extract_core_inputs(
        self, args_map: Mapping[str, dict[str, Any]], entry: Mapping[str, Any]
    ) -> tuple[bool, dict[str, Any]]:
        out: dict[str, dict[str, Any]] = {}
        inputs_arg = args_map.get("inputs")
        if inputs_arg is not None:
            if inputs_arg["k"] != "object":
                return False, {"code": "INVALID_ARGUMENTS", "message": "inputs must be an object"}
            for ek, ev in inputs_arg["entries"]:
                out[str(ek)] = core_input_value(ev)
        input_json_arg = args_map.get("input_json")
        if input_json_arg is not None:
            if input_json_arg["k"] != "object":
                return False, {
                    "code": "INVALID_ARGUMENTS",
                    "message": "input_json must be an object of JSON strings",
                }
            for ek, ev in input_json_arg["entries"]:
                if ev["k"] != "string":
                    return False, {
                        "code": "INVALID_ARGUMENTS",
                        "message": f"input_json.{ek} must be a JSON string",
                    }
                out[str(ek)] = core_input_json(str(ev["v"]))
        val_arg = args_map.get("value")
        val_json_arg = args_map.get("value_json")
        if val_arg is not None or val_json_arg is not None:
            if val_json_arg is not None and val_json_arg["k"] != "string":
                return False, {
                    "code": "INVALID_ARGUMENTS",
                    "message": "value_json must be a JSON string",
                }
            target_key = "__value" if entry["kind"] == "schema" else entry.get("sole_input_name")
            if not target_key:
                return False, {
                    "code": "INVALID_ARGUMENTS",
                    "message": (
                        f"model '{entry['id']}' does not have a single unique input; "
                        "pass inputs/input_json map instead"
                    ),
                }
            if val_json_arg is not None and val_json_arg["k"] == "string":
                out[target_key] = core_input_json(str(val_json_arg["v"]))
            elif val_arg is not None:
                out[target_key] = core_input_value(val_arg)
        return True, out

    def _extract_state_or_event_core(
        self,
        args_map: Mapping[str, dict[str, Any]],
        val_key: str,
        json_key: str,
        optional: bool = False,
    ) -> tuple[bool, Any]:
        j = args_map.get(json_key)
        if j is not None:
            if j["k"] != "string":
                return False, {
                    "code": "INVALID_ARGUMENTS",
                    "message": f"{json_key} must be a JSON string",
                }
            try:
                return True, json_to_core_value(str(j["v"]))
            except Exception as exc:
                return False, {
                    "code": "INVALID_ARGUMENTS",
                    "message": f"{json_key} is not valid JSON: {exc}",
                }
        v = args_map.get(val_key)
        if v is not None:
            return True, v
        if optional:
            return True, None
        return False, {
            "code": "INVALID_ARGUMENTS",
            "message": f"missing required argument {val_key} or {json_key}",
        }

    def _extract_states_array(self, args_map: Mapping[str, dict[str, Any]]) -> tuple[bool, Any]:
        sj = args_map.get("states_json")
        if sj is not None:
            if sj["k"] != "array" or any(x["k"] != "string" for x in sj["items"]):
                return False, {
                    "code": "INVALID_ARGUMENTS",
                    "message": "states_json must be an array of JSON strings",
                }
            states: list[dict[str, Any]] = []
            for idx, item in enumerate(sj["items"]):
                try:
                    states.append(json_to_core_value(str(item["v"])))
                except Exception as exc:
                    return False, {
                        "code": "INVALID_ARGUMENTS",
                        "message": f"states_json[{idx}] is invalid JSON: {exc}",
                    }
            return True, states
        sa = args_map.get("states")
        if sa is not None and sa["k"] == "array":
            return True, list(sa["items"])
        return False, {
            "code": "INVALID_ARGUMENTS",
            "message": "trace requires states or states_json array",
        }

    def _decode_trace_steps(self, items: Sequence[dict[str, Any]]) -> tuple[bool, Any]:
        steps: list[dict[str, Any]] = []
        for idx, it in enumerate(items):
            if it.get("k") != "object":
                return False, {
                    "code": "INVALID_ARGUMENTS",
                    "message": f"steps[{idx}] must be a JSON object",
                }
            m = _core_obj_to_map(it)
            ev_json = m.get("event_json")
            ev_val = m.get("event")
            tr_val = m.get("transition")
            if ev_json is not None or ev_val is not None or tr_val is not None:
                ev_core = ev_val
                if ev_json is not None:
                    if ev_json["k"] != "string":
                        return False, {
                            "code": "INVALID_ARGUMENTS",
                            "message": f"steps[{idx}].event_json must be a JSON string",
                        }
                    try:
                        ev_core = json_to_core_value(str(ev_json["v"]))
                    except Exception as exc:
                        return False, {
                            "code": "INVALID_ARGUMENTS",
                            "message": f"steps[{idx}].event_json is invalid JSON: {exc}",
                        }
                step_obj: dict[str, Any] = {"event": ev_core if ev_core is not None else cv.obj([])}
                if tr_val is not None and tr_val["k"] == "string":
                    step_obj["transition"] = str(tr_val["v"])
                steps.append(step_obj)
            else:
                steps.append(it)
        return True, steps

    def _encode_trace_steps(self, steps: Sequence[Mapping[str, Any]]) -> dict[str, Any]:
        out: list[dict[str, Any]] = []
        for s in steps:
            entries: list[tuple[str, dict[str, Any]]] = [
                ("index", cv.int(int(s["index"]))),
                ("ok", cv.bool(bool(s["ok"]))),
            ]
            if s.get("transition") is not None:
                entries.append(("transition", cv.str(s["transition"])))
            if s.get("before_hash") is not None:
                entries.append(("before_hash", cv.str(s["before_hash"])))
            if s.get("after_hash") is not None:
                entries.append(("after_hash", cv.str(s["after_hash"])))
            if s.get("stuttering") is not None:
                entries.append(("stuttering", cv.bool(bool(s["stuttering"]))))
            if s.get("diff") is not None:
                entries.append(("diff", _state_diff_to_core_value(s["diff"])))
            entries.append(
                ("issues", cv.arr([_transition_issue_to_core_value(i) for i in s["issues"]]))
            )
            out.append(cv.obj(entries))
        return cv.arr(out)

    def _build_explain_payload(
        self,
        entry: Mapping[str, Any],
        raw_diags: Sequence[Mapping[str, Any]],
        trace: Mapping[str, Any],
        static_graph: Mapping[str, Any],
        strip: str | None,
        target_path_filter: str | None,
        diag_id_filter: str | None,
        max_depth: int,
    ) -> tuple[dict[str, Any], dict[str, Any], dict[str, Any], dict[str, Any]]:
        inst_by_path = {i["path"]: i for i in trace["instances"]}
        constraints_by_id = {c["id"]: c for c in trace["constraints"]}

        def constraint_matches_diag_id(c_name: str, c_id: str, diag_id: str | None) -> bool:
            return (
                not diag_id
                or c_name == diag_id
                or c_id.endswith(f"#{diag_id}")
                or diag_id.endswith(f".{c_name}")
            )

        diags: list[dict[str, Any]] = []
        for d in raw_diags:
            norm_path = normalize_trace_path(d["path"], strip)
            matched = next(
                (
                    c
                    for c in trace["constraints"]
                    if c["instance"] == norm_path
                    and constraint_matches_diag_id(c["name"], c["id"], d.get("id"))
                ),
                None,
            )
            ad = _core_diag_to_agent_diag({**d, "path": norm_path})
            if matched is not None:
                ad["rule_node_id"] = matched["id"]
            diags.append(ad)

        filtered_diags: list[dict[str, Any]] = []
        for d in diags:
            if (
                target_path_filter
                and d["path"] != target_path_filter
                and not d["path"].startswith(f"{target_path_filter}.")
            ):
                continue
            if diag_id_filter:
                d_id = str(d.get("id") or "")
                r_id = str(d.get("rule_node_id") or "")
                if (
                    d.get("id") != diag_id_filter
                    and d.get("rule_node_id") != diag_id_filter
                    and not d_id.endswith(f".{diag_id_filter}")
                    and not r_id.endswith(f"#{diag_id_filter}")
                ):
                    continue
            filtered_diags.append(d)

        editable_map: dict[str, dict[str, Any]] = {}
        non_editable_map: dict[str, dict[str, Any]] = {}

        def classify_slot(slot_key: str) -> dict[str, str] | None:
            sp = _split_slot_path(slot_key)
            if sp is None:
                return None
            inst = inst_by_path.get(sp["inst_path"])
            if inst is None or not inst.get("type"):
                return None
            t_name = str(inst["type"])
            mk = entry["member_kinds"].get(t_name, {}).get(sp["member"])
            if not mk:
                return None
            return {
                "inst_path": sp["inst_path"],
                "type_name": t_name,
                "member": sp["member"],
                "kind": mk,
            }

        def collect_editable_slice(seed_keys: Sequence[str], reason: str) -> None:
            visited: set[str] = set()
            queue: list[tuple[str, int]] = [(k, 0) for k in seed_keys]
            while queue:
                key, depth = queue.pop(0)
                if key in visited or depth > max_depth:
                    continue
                visited.add(key)
                classified = classify_slot(key)
                if classified is not None:
                    if classified["kind"] in ("derived", "hidden"):
                        if key not in non_editable_map:
                            non_editable_map[key] = {
                                "path": key,
                                "type_name": classified["type_name"],
                                "member": classified["member"],
                                "member_kind": classified["kind"],
                            }
                    elif key not in editable_map:
                        editable_map[key] = {
                            "path": key,
                            "type_name": classified["type_name"],
                            "member": classified["member"],
                            "member_kind": classified["kind"],
                            "reason": reason,
                        }
                for dep in trace["forward"].get(key) or ():
                    if dep not in visited:
                        queue.append((dep, depth + 1))

        violations_cv: list[dict[str, Any]] = []
        for d in filtered_diags:
            rule_nid = d.get("rule_node_id")
            matched_c = constraints_by_id.get(str(rule_nid)) if rule_nid else None
            if matched_c is None:
                matched_c = next(
                    (
                        c
                        for c in trace["constraints"]
                        if c["status"] == "failed"
                        and c["instance"] == d["path"]
                        and constraint_matches_diag_id(c["name"], c["id"], d.get("id"))
                    ),
                    None,
                )
            inst_path = matched_c["instance"] if matched_c is not None else d["path"]
            reads = (
                list(matched_c["reads"])
                if matched_c is not None
                else list(trace["forward"].get(d["path"]) or ())
            )

            ref_edge_map: dict[tuple[str, str, str], dict[str, Any]] = {}
            for r in (trace.get("inboundRefs") or {}).get(inst_path) or ():
                ref_edge_map[(r["from"], r["slotPath"], r["to"])] = r
            for r in (trace.get("outboundRefs") or {}).get(inst_path) or ():
                ref_edge_map[(r["from"], r["slotPath"], r["to"])] = r
            for r in trace["refs"]:
                if r["slotPath"] == d["path"] or r["from"] == inst_path or r["to"] == inst_path:
                    ref_edge_map[(r["from"], r["slotPath"], r["to"])] = r
            ref_edges = sorted(
                ref_edge_map.values(), key=lambda r: (r["from"], r["slotPath"], r["to"])
            )

            rule_id = matched_c["id"] if matched_c is not None else (d.get("id") or d["path"])
            upstream_deps = (
                list(trace["forwardTransitive"].get(matched_c["id"]) or ())
                if matched_c is not None
                else list(trace["forwardTransitive"].get(d["path"]) or ())
            )
            inst_node = inst_by_path.get(inst_path)
            inst_type = inst_node.get("type") if inst_node is not None else None
            static_sym_key = (
                f"{inst_type}#{matched_c['name']}"
                if inst_type and matched_c is not None
                else inst_type
            )
            downstream_deps = _dedupe_sorted(
                [
                    *(trace["reverseTransitive"].get(inst_path) or ()),
                    *(
                        static_graph["reverseTransitive"].get(static_sym_key) or ()
                        if static_sym_key
                        else ()
                    ),
                ]
            )
            seed_keys: list[str] = [
                *([matched_c["id"]] if matched_c is not None else []),
                d["path"],
                *reads,
                *[r["slotPath"] for r in ref_edges],
            ]
            reason_text = f"{d['code']}: {d['message']}" if d.get("code") else d["message"]
            collect_editable_slice(seed_keys, reason_text)

            v_entries: list[tuple[str, dict[str, Any]]] = [
                ("diagnostic", _agent_diag_to_core_value(d)),
                ("rule_node_id", cv.str(rule_id)),
                ("instance_path", cv.str(inst_path)),
            ]
            if matched_c is not None and matched_c.get("name") is not None:
                v_entries.append(("constraint_name", cv.str(matched_c["name"])))
            v_entries.extend(
                [
                    ("severity", cv.str(d["severity"])),
                    ("reads", cv.arr([cv.str(r) for r in reads])),
                    ("ref_edges", cv.arr([_ref_edge_to_core_value(r) for r in ref_edges])),
                    ("upstream_deps", cv.arr([cv.str(u) for u in upstream_deps])),
                    ("downstream_dependents", cv.arr([cv.str(x) for x in downstream_deps])),
                ]
            )
            violations_cv.append(cv.obj(v_entries))

        editable_list = sorted(editable_map.values(), key=lambda x: x["path"])
        non_editable_list = sorted(non_editable_map.values(), key=lambda x: x["path"])
        return (
            cv.arr([_agent_diag_to_core_value(d) for d in diags]),
            cv.arr(violations_cv),
            cv.arr(
                [
                    cv.obj(
                        [
                            ("path", cv.str(e["path"])),
                            ("type_name", cv.str(e["type_name"])),
                            ("member", cv.str(e["member"])),
                            ("member_kind", cv.str(e["member_kind"])),
                            ("reason", cv.str(e["reason"])),
                        ]
                    )
                    for e in editable_list
                ]
            ),
            cv.arr(
                [
                    cv.obj(
                        [
                            ("path", cv.str(e["path"])),
                            ("type_name", cv.str(e["type_name"])),
                            ("member", cv.str(e["member"])),
                            ("member_kind", cv.str(e["member_kind"])),
                        ]
                    )
                    for e in non_editable_list
                ]
            ),
        )

    def _build_impact_payload(
        self,
        entry: Mapping[str, Any],
        mode: Literal["static", "runtime"],
        static_graph: Mapping[str, Any],
        trace: Mapping[str, Any] | None,
        changed_paths: Sequence[str],
        symbol_ids: Sequence[str],
        transitive: bool,
    ) -> dict[str, Any]:
        seed_static: set[str] = set(symbol_ids)
        seed_runtime: set[str] = set()
        inbound_refs_map: dict[tuple[str, str, str], dict[str, Any]] = {}
        inst_by_path = {i["path"]: i for i in (trace["instances"] if trace is not None else ())}

        for raw_p in changed_paths:
            norm = _normalize_candidate_runtime_path(raw_p, entry)
            if mode == "runtime" and trace is not None:
                seed_runtime.add(norm)
                sp = _split_slot_path(norm)
                if sp is not None:
                    inst = inst_by_path.get(sp["inst_path"])
                    if inst is not None and inst.get("type"):
                        seed_static.add(f"{inst['type']}.{sp['member']}")
                    for r in (trace.get("inboundRefs") or {}).get(sp["inst_path"]) or ():
                        inbound_refs_map[(r["from"], r["slotPath"], r["to"])] = r
                        from_t = (inst_by_path.get(r["from"]) or {}).get("type") or ""
                        seed_runtime.add(f"edge:{from_t}|{r['member']}|{sp['inst_path']}")
                    for r in trace["refs"]:
                        if (
                            r["slotPath"] == norm
                            or r["to"] == sp["inst_path"]
                            or r["from"] == sp["inst_path"]
                        ):
                            inbound_refs_map[(r["from"], r["slotPath"], r["to"])] = r
                            from_t = (inst_by_path.get(r["from"]) or {}).get("type")
                            if from_t:
                                seed_runtime.add(f"edge:{from_t}|{r['member']}|{r['to']}")
                elif norm in inst_by_path:
                    t_name = inst_by_path[norm].get("type")
                    if t_name:
                        seed_static.add(f"type:{t_name}")
                    for r in (trace.get("inboundRefs") or {}).get(norm) or ():
                        inbound_refs_map[(r["from"], r["slotPath"], r["to"])] = r
            else:
                sp = _split_slot_path(raw_p)
                if sp is not None:
                    matching_node = next(
                        (n for n in static_graph["nodes"] if n["id"].endswith(f".{sp['member']}")),
                        None,
                    )
                    if matching_node is not None:
                        seed_static.add(matching_node["id"])
                else:
                    seed_static.add(raw_p)

        static_rev = static_graph["reverseTransitive"] if transitive else static_graph["reverse"]
        affected_symbols_set: set[str] = set()
        for s in seed_static:
            for dep in static_rev.get(s) or ():
                affected_symbols_set.add(dep)

        affected_slots_set: set[str] = set()
        affected_constraints_map: dict[str, dict[str, str]] = {}
        if trace is not None:
            rt_rev = trace["reverseTransitive"] if transitive else trace["reverse"]
            runtime_reachable: set[str] = set()
            for s in seed_runtime:
                for dep in rt_rev.get(s) or ():
                    runtime_reachable.add(dep)
            constraint_by_id = {c["id"]: c for c in trace["constraints"]}
            for dep in runtime_reachable:
                if dep.startswith("assert:"):
                    c = constraint_by_id.get(dep)
                    if c is not None:
                        affected_constraints_map[c["id"]] = {
                            "id": c["id"],
                            "instance": c["instance"],
                            "name": c["name"],
                            "severity": c["severity"],
                            "current_status": c["status"],
                        }
                    else:
                        affected_constraints_map[dep] = {
                            "id": dep,
                            "instance": "",
                            "name": dep[len("assert:") :],
                            "severity": "error",
                            "current_status": "unknown",
                        }
                elif (
                    not dep.startswith("edge:")
                    and not dep.startswith("root:")
                    and not dep.startswith("value:")
                ):
                    affected_slots_set.add(dep)

        static_node_by_id = {n["id"]: n for n in static_graph["nodes"]}
        if mode == "static":
            for sym in affected_symbols_set:
                node = static_node_by_id.get(sym)
                if node is not None and node.get("kind") == "assert":
                    h_idx = sym.find("#")
                    affected_constraints_map[sym] = {
                        "id": sym,
                        "instance": "",
                        "name": sym[h_idx + 1 :] if h_idx >= 0 else sym,
                        "severity": str(node.get("severity") or "error"),
                        "current_status": "unknown",
                    }

        required_checks_set: set[str] = set(affected_constraints_map.keys())
        for sym in (*seed_static, *affected_symbols_set):
            node = static_node_by_id.get(sym)
            if node is not None and node.get("kind") in ("assert", "output"):
                required_checks_set.add(sym)

        seed_nodes = _dedupe_sorted(
            [*seed_runtime, *seed_static] if mode == "runtime" else list(seed_static)
        )
        affected_symbols = _dedupe_sorted(list(affected_symbols_set))
        affected_slots = _dedupe_sorted(list(affected_slots_set))
        affected_constraints = sorted(affected_constraints_map.values(), key=lambda c: c["id"])
        inbound_refs = sorted(
            inbound_refs_map.values(), key=lambda r: (r["from"], r["slotPath"], r["to"])
        )
        required_checks = _dedupe_sorted(list(required_checks_set))

        return cv.obj(
            [
                ("ok", cv.bool(True)),
                ("model_id", cv.str(entry["id"])),
                ("contract_sha256", cv.str(entry["contract_sha256"])),
                ("mode", cv.str(mode)),
                ("seed_nodes", cv.arr([cv.str(s) for s in seed_nodes])),
                ("affected_symbols", cv.arr([cv.str(s) for s in affected_symbols])),
                ("affected_slots", cv.arr([cv.str(s) for s in affected_slots])),
                (
                    "affected_constraints",
                    cv.arr(
                        [
                            cv.obj(
                                [
                                    ("id", cv.str(c["id"])),
                                    ("instance", cv.str(c["instance"])),
                                    ("name", cv.str(c["name"])),
                                    ("severity", cv.str(c["severity"])),
                                    ("current_status", cv.str(c["current_status"])),
                                ]
                            )
                            for c in affected_constraints
                        ]
                    ),
                ),
                ("inbound_references", cv.arr([_ref_edge_to_core_value(r) for r in inbound_refs])),
                ("required_checks", cv.arr([cv.str(s) for s in required_checks])),
            ]
        )


# ---------------- transport-neutral JSON-RPC 2.0 McpServerCore ----------------


def _rpc_result(req_id: dict[str, Any], result: dict[str, Any]) -> dict[str, Any]:
    return cv.obj([("jsonrpc", cv.str("2.0")), ("id", req_id), ("result", result)])


def _rpc_error(req_id: dict[str, Any], code: int, message: str) -> dict[str, Any]:
    return cv.obj(
        [
            ("jsonrpc", cv.str("2.0")),
            ("id", req_id),
            ("error", cv.obj([("code", cv.int(code)), ("message", cv.str(message))])),
        ]
    )


def _uri_encode_component(s: str) -> str:
    return quote(s, safe="-_.!~*'()")


class McpServerCore:
    """Transport-neutral JSON-RPC 2.0 server wrapping ``AgentWorkspace``."""

    def __init__(self, workspace: AgentWorkspace) -> None:
        self.workspace = workspace

    def handle_line(self, line: str) -> str | None:
        """Handle one UTF-8 JSON-RPC 2.0 line, returning wire JSON or ``None``."""
        trimmed = line.strip()
        if not trimmed:
            return None
        try:
            core_msg = json_to_core_value(trimmed)
        except Exception:
            return core_value_to_json(_rpc_error(cv.null(), -32700, "parse error"))
        res = self.handle_core_message(core_msg)
        return core_value_to_json(res) if res is not None else None

    handleLine = handle_line

    def handle_core_message(self, msg: dict[str, Any]) -> dict[str, Any] | None:
        """Handle one decoded lossless JSON-RPC 2.0 ``CoreValue`` message."""
        if msg.get("k") != "object":
            return _rpc_error(cv.null(), -32600, "invalid request")
        id_val = _core_obj_get(msg, "id")
        jsonrpc_val = _core_obj_get(msg, "jsonrpc")
        method_val = _core_obj_get(msg, "method")
        if (
            jsonrpc_val is None
            or jsonrpc_val.get("k") != "string"
            or jsonrpc_val.get("v") != "2.0"
            or method_val is None
            or method_val.get("k") != "string"
        ):
            if id_val is None:
                return None
            return _rpc_error(id_val, -32600, "invalid request")

        method = str(method_val["v"])
        params_val = _core_obj_get(msg, "params")

        if id_val is None:
            return None

        if method == "initialize":
            req_ver = (
                _core_obj_get(params_val, "protocolVersion")
                if params_val is not None and params_val.get("k") == "object"
                else None
            )
            negotiated = (
                MCP_LEGACY_PROTOCOL_VERSION
                if req_ver is not None
                and req_ver.get("k") == "string"
                and req_ver.get("v") == MCP_LEGACY_PROTOCOL_VERSION
                else MCP_PROTOCOL_VERSION
            )
            return _rpc_result(
                id_val,
                cv.obj(
                    [
                        ("protocolVersion", cv.str(negotiated)),
                        (
                            "capabilities",
                            cv.obj(
                                [
                                    ("tools", cv.obj([("listChanged", cv.bool(False))])),
                                    (
                                        "resources",
                                        cv.obj(
                                            [
                                                ("subscribe", cv.bool(False)),
                                                ("listChanged", cv.bool(False)),
                                            ]
                                        ),
                                    ),
                                ]
                            ),
                        ),
                        (
                            "serverInfo",
                            cv.obj([("name", cv.str("decl-mcp")), ("version", cv.str(VERSION))]),
                        ),
                    ]
                ),
            )

        if method == "ping":
            return _rpc_result(id_val, cv.obj([]))

        if method == "tools/list":
            tools = self.workspace.to_tool_definitions("mcp")
            return _rpc_result(id_val, cv.obj([("tools", py_arg_to_core_value(tools))]))

        if method == "tools/call":
            if params_val is None or params_val.get("k") != "object":
                return _rpc_error(id_val, -32602, "tools/call requires params object")
            name_val = _core_obj_get(params_val, "name")
            if name_val is None or name_val.get("k") != "string" or not name_val.get("v"):
                return _rpc_error(id_val, -32602, "tools/call requires string params.name")
            args_val = _core_obj_get(params_val, "arguments")
            if args_val is None:
                args_val = cv.obj([])
            if args_val.get("k") != "object":
                return _rpc_error(id_val, -32602, "tools/call params.arguments must be an object")
            res = self.workspace.call_tool_core(str(name_val["v"]), args_val)
            return _rpc_result(
                id_val,
                cv.obj(
                    [
                        (
                            "content",
                            cv.arr(
                                [
                                    cv.obj(
                                        [
                                            ("type", cv.str("text")),
                                            ("text", cv.str(res["content_json"])),
                                        ]
                                    )
                                ]
                            ),
                        ),
                        ("structuredContent", res["content_core"]),
                        ("isError", cv.bool(bool(res["is_error"]))),
                    ]
                ),
            )

        if method == "resources/list":
            items: list[dict[str, Any]] = []
            for mid in self.workspace.registered_model_ids():
                enc = _uri_encode_component(mid)
                items.extend(
                    [
                        cv.obj(
                            [
                                ("uri", cv.str(f"decl://models/{enc}/summary")),
                                ("name", cv.str(f"{mid} summary")),
                                ("mimeType", cv.str("application/json")),
                            ]
                        ),
                        cv.obj(
                            [
                                ("uri", cv.str(f"decl://models/{enc}/ir")),
                                ("name", cv.str(f"{mid} decl-ir/v1")),
                                ("mimeType", cv.str("application/json")),
                            ]
                        ),
                        cv.obj(
                            [
                                ("uri", cv.str(f"decl://models/{enc}/schema")),
                                ("name", cv.str(f"{mid} JSON Schema")),
                                ("mimeType", cv.str("application/schema+json")),
                            ]
                        ),
                    ]
                )
            for tid in self.workspace.registered_transition_ids():
                enc = _uri_encode_component(tid)
                items.extend(
                    [
                        cv.obj(
                            [
                                ("uri", cv.str(f"decl://transitions/{enc}/summary")),
                                ("name", cv.str(f"{tid} transition summary")),
                                ("mimeType", cv.str("application/json")),
                            ]
                        ),
                        cv.obj(
                            [
                                ("uri", cv.str(f"decl://transitions/{enc}/ir")),
                                ("name", cv.str(f"{tid} decl-transition/v1")),
                                ("mimeType", cv.str("application/json")),
                            ]
                        ),
                    ]
                )
            items.append(
                cv.obj(
                    [
                        ("uri", cv.str("decl://audit/log")),
                        ("name", cv.str("Audit chain log")),
                        ("mimeType", cv.str("application/json")),
                    ]
                )
            )
            return _rpc_result(id_val, cv.obj([("resources", cv.arr(items))]))

        if method == "resources/read":
            if params_val is None or params_val.get("k") != "object":
                return _rpc_error(id_val, -32602, "resources/read requires params object")
            uri_val = _core_obj_get(params_val, "uri")
            if uri_val is None or uri_val.get("k") != "string" or not uri_val.get("v"):
                return _rpc_error(id_val, -32602, "resources/read requires string params.uri")
            uri_str = str(uri_val["v"])
            read = self.workspace.read_resource(uri_str)
            if read is None:
                return _rpc_error(id_val, -32602, f"resource not found: {uri_str}")
            return _rpc_result(
                id_val,
                cv.obj(
                    [
                        (
                            "contents",
                            cv.arr(
                                [
                                    cv.obj(
                                        [
                                            ("uri", cv.str(uri_str)),
                                            ("mimeType", cv.str(read["mimeType"])),
                                            ("text", cv.str(read["text"])),
                                        ]
                                    )
                                ]
                            ),
                        )
                    ]
                ),
            )

        return _rpc_error(id_val, -32601, f"method not found: {method}")

    handleCoreMessage = handle_core_message


def connect_mcp_server(workspace: AgentWorkspace, io: Any) -> Callable[[str], None]:
    """Connect an ``AgentWorkspace`` over any newline-delimited JSON-RPC transport."""
    core = McpServerCore(workspace)
    send_fn: Callable[[str], Any]
    if callable(io):
        send_fn = io
    elif isinstance(io, Mapping) and callable(io.get("send")):
        send_fn = io["send"]
    elif hasattr(io, "send") and callable(io.send):
        send_fn = io.send
    else:
        raise TypeError("connect_mcp_server requires a send callable or io.send method")

    def on_line(line: str) -> None:
        out = core.handle_line(line)
        if out is not None:
            send_fn(out)

    return on_line


connectMcpServer = connect_mcp_server
