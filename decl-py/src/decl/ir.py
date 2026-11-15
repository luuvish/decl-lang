"""Portable Semantic IR (``decl-ir/v1``): syntax-free, file-free declaration and
module-graph interchange format matching ``decl-ts/src/ir.ts`` and ``decl-rs/src/ir.rs``.
"""

from __future__ import annotations

import json
import math
import os
import re
from collections.abc import Callable
from typing import Any, TypeGuard

from .checker import check_surface
from .module import load_modules
from .package import open_package_universe, verify_lock
from .semantics import (
    JObj,
    is_bool,
    is_float,
    is_int,
    is_str,
    js_num_str,
    json_str,
    read_json,
    sort_diags,
)

IR_VERSION = "1.0"

_INT_LEX_RE = re.compile(r"^-?(?:0|[1-9][0-9]*)$")
_FLOAT_LEX_RE = re.compile(r"^-?(?:0|[1-9][0-9]*)(?:\.[0-9]+(?:[eE][+-]?[0-9]+)?|[eE][+-]?[0-9]+)$")
_NUM_LEX_RE = re.compile(r"^-?(?:0|[1-9][0-9]*)(?:\.[0-9]+)?(?:[eE][+-]?[0-9]+)?$")
_PRIM_NAMES = frozenset({"int", "uint", "float", "bool", "string", "null"})
_CTX_NAMES = frozenset({"$this", "$parent", "$root", "$key", "$path"})
_DECL_CTX_VARS = frozenset({"$parent", "$root", "$key"})
_SEVERITIES = frozenset({"error", "warn", "info"})


def _reject_json_constant(token: str) -> Any:
    raise ValueError(f"invalid JSON number constant: {token}")


def parse_json_lossless(src: str) -> Any:
    """Validate strict RFC-8259 JSON syntax before lossless decoding via ``read_json``."""
    json.loads(src, parse_constant=_reject_json_constant)
    return read_json(src)


def _is_non_empty_str(v: Any) -> TypeGuard[str]:
    return isinstance(v, str) and len(v) > 0


def _is_pos_int(v: Any) -> bool:
    return is_int(v) and v >= 1


def canonical_float(num: float) -> str:
    """Format a finite float as a canonical Decl IR float lexeme (contains ``.`` or exponent)."""
    if not math.isfinite(num):
        raise ValueError(f"non-finite float in IR: {num!r}")
    norm = 0.0 if num == 0.0 else float(num)
    s = js_num_str(norm)
    return s if ("." in s or "e" in s or "E" in s) else f"{s}.0"


def make_core_diagnostic(
    file: str,
    severity: str,
    message: str,
    path: str = "",
    *,
    code: str | None = None,
    diag_id: str | None = None,
    location: dict[str, Any] | None = None,
) -> dict[str, Any]:
    """Construct a diagnostic dict in canonical ``§12.2`` key order."""
    out: dict[str, Any] = {"file": file}
    if code is not None:
        out["code"] = code
    if diag_id is not None:
        out["id"] = diag_id
    out["severity"] = severity
    out["message"] = message
    out["path"] = path
    if location is not None:
        out["location"] = {
            "file": location["file"],
            "line": location["line"],
            "col": location["col"],
        }
    return out


def diag_to_core_diagnostic(file: str, d: dict[str, Any]) -> dict[str, Any]:
    """Convert an internal engine/checker diagnostic dict into a ``CoreDiagnostic``."""
    loc = d.get("loc")
    location = (
        {"file": file, "line": int(loc["sl"]) + 1, "col": int(loc["sc"]) + 1}
        if isinstance(loc, dict)
        else None
    )
    return make_core_diagnostic(
        file,
        str(d.get("severity", "error")),
        str(d.get("message", "")),
        str(d.get("path", "")),
        code=d.get("code") if d.get("code") is not None else None,
        diag_id=d.get("id") if d.get("id") is not None else None,
        location=location,
    )


# ---------------- AST <-> IR lowering ----------------


def _loc_to_origin(loc: dict[str, Any] | None, source: str | None) -> dict[str, Any] | None:
    if source is None:
        return None
    if loc is None:
        return {"source": source}
    return {
        "source": source,
        "line": int(loc["sl"]) + 1,
        "col": int(loc["sc"]) + 1,
        "end_line": int(loc["el"]) + 1,
        "end_col": int(loc["ec"]) + 1,
    }


def _origin_to_loc(origin: dict[str, Any] | None) -> dict[str, int] | None:
    if origin is None or "line" not in origin or "col" not in origin:
        return None
    line = int(origin["line"])
    col = int(origin["col"])
    end_line = int(origin.get("end_line", line))
    end_col = int(origin.get("end_col", col))
    return {
        "sl": max(0, line - 1),
        "sc": max(0, col - 1),
        "el": max(0, end_line - 1),
        "ec": max(0, end_col - 1),
    }


def _scalar_to_ir(v: Any) -> dict[str, Any]:
    if v is None:
        return {"k": "null"}
    if is_bool(v):
        return {"k": "bool", "v": v}
    if is_int(v):
        return {"k": "int", "v": str(v)}
    if is_float(v):
        return {"k": "float", "v": canonical_float(v)}
    if is_str(v):
        return {"k": "string", "v": v}
    raise ValueError(f"unsupported literal scalar in AST: {v!r}")


def _scalar_to_ast(s: dict[str, Any]) -> Any:
    k = s["k"]
    if k == "null":
        return None
    if k == "bool":
        return bool(s["v"])
    if k == "int":
        return int(s["v"])
    if k == "float":
        return float(s["v"])
    if k == "string":
        return str(s["v"])
    raise ValueError(f"unsupported IR scalar kind: {k!r}")


def _bound_to_ir(v: Any, from_array: bool = False) -> dict[str, Any]:
    if is_str(v):
        return {"k": "const", "name": v}
    if is_int(v):
        return {"k": "int", "v": str(v)}
    if is_float(v):
        if from_array and math.isfinite(v) and v.is_integer() and abs(v) < 9007199254740992:
            return {"k": "int", "v": str(int(v))}
        return {"k": "float", "v": canonical_float(v)}
    raise ValueError(f"unsupported AST bound: {v!r}")


def _bound_to_ast(b: dict[str, Any]) -> Any:
    k = b["k"]
    if k == "const":
        return str(b["name"])
    if k == "int":
        return int(b["v"])
    if k == "float":
        return float(b["v"])
    raise ValueError(f"unsupported IR bound kind: {k!r}")


def _template_to_ir(parts: list[Any]) -> list[dict[str, Any]]:
    out: list[dict[str, Any]] = []
    for p in parts:
        if isinstance(p, str):
            out.append({"k": "text", "v": p})
        else:
            out.append({"k": "expr", "expr": _expr_to_ir(p)})
    return out


def _template_to_ast(parts: list[dict[str, Any]]) -> list[Any]:
    out: list[Any] = []
    for p in parts:
        if p["k"] == "text":
            out.append(p["v"])
        else:
            out.append(_expr_to_ast(p["expr"]))
    return out


def _tail_to_ir(tail: dict[str, Any]) -> dict[str, Any]:
    if tail["t"] == "inline":
        return {
            "t": "inline",
            "severity": tail["severity"],
            "template": _template_to_ir(tail["template"]),
        }
    return {
        "t": "ref",
        "name": tail["name"],
        "args": [_expr_to_ir(a) for a in tail["args"]],
    }


def _tail_to_ast(tail: dict[str, Any]) -> dict[str, Any]:
    if tail["t"] == "inline":
        return {
            "t": "inline",
            "severity": tail["severity"],
            "template": _template_to_ast(tail["template"]),
        }
    return {
        "t": "ref",
        "name": tail["name"],
        "args": [_expr_to_ast(a) for a in tail["args"]],
    }


def _anns_to_ir(anns: list[dict[str, Any]] | None, source: str | None) -> list[dict[str, Any]]:
    if not anns:
        return []
    out: list[dict[str, Any]] = []
    for a in anns:
        item: dict[str, Any] = {"name": a["name"], "args": [_expr_to_ir(x) for x in a["args"]]}
        origin = _loc_to_origin(a.get("loc"), source)
        if origin is not None:
            item["origin"] = origin
        out.append(item)
    return out


def _anns_to_ast(anns: list[dict[str, Any]] | None) -> list[dict[str, Any]]:
    if not anns:
        return []
    out: list[dict[str, Any]] = []
    for a in anns:
        item: dict[str, Any] = {"name": a["name"], "args": [_expr_to_ast(x) for x in a["args"]]}
        loc = _origin_to_loc(a.get("origin"))
        if loc is not None:
            item["loc"] = loc
        out.append(item)
    return out


def _clause_to_ir(c: dict[str, Any]) -> dict[str, Any]:
    return {
        "v": c["v"],
        "iter": _expr_to_ir(c["iter"]),
        "filters": [_expr_to_ir(f) for f in c.get("filters") or []],
    }


def _clause_to_ast(c: dict[str, Any]) -> dict[str, Any]:
    return {
        "v": c["v"],
        "iter": _expr_to_ast(c["iter"]),
        "filters": [_expr_to_ast(f) for f in c.get("filters") or []],
    }


def _expr_to_ir(expr: dict[str, Any]) -> dict[str, Any]:
    k = expr["e"]
    if k == "paren":
        return _expr_to_ir(expr["x"])
    if k == "lit":
        return {"e": "lit", "value": _scalar_to_ir(expr["v"])}
    if k == "unitlit":
        return {"e": "quantity", "num": canonical_float(float(expr["num"])), "unit": expr["unit"]}
    if k == "template":
        return {"e": "template", "parts": _template_to_ir(expr["parts"])}
    if k == "name":
        return {"e": "name", "name": expr["name"]}
    if k == "ctx":
        return {"e": "ctx", "name": expr["name"]}
    if k == "referrers":
        return {"e": "referrers", "type": expr["type"], "member": expr["member"]}
    if k == "obj":
        entries: list[dict[str, Any]] = []
        for en in expr["entries"]:
            val = en["val"]
            if en["key"] == "..." and isinstance(val, dict) and val.get("e") == "spread":
                entries.append({"kind": "spread", "expr": _expr_to_ir(val["expr"])})
            else:
                entries.append({"kind": "kv", "key": en["key"], "val": _expr_to_ir(val)})
        return {"e": "obj", "entries": entries}
    if k == "spread":
        return _expr_to_ir(expr["expr"])
    if k == "arr":
        return {
            "e": "arr",
            "items": [
                {"spread": bool(it["spread"]), "expr": _expr_to_ir(it["expr"])}
                for it in expr["items"]
            ],
        }
    if k == "comp":
        return {
            "e": "comp",
            "head": _expr_to_ir(expr["head"]),
            "clauses": [_clause_to_ir(c) for c in expr["clauses"]],
        }
    if k == "mapcomp":
        return {
            "e": "mapcomp",
            "key": _expr_to_ir(expr["key"]),
            "val": _expr_to_ir(expr["val"]),
            "clauses": [_clause_to_ir(c) for c in expr["clauses"]],
        }
    if k == "bin":
        return {
            "e": "bin",
            "op": expr["op"],
            "l": _expr_to_ir(expr["l"]),
            "r": _expr_to_ir(expr["r"]),
        }
    if k == "un":
        return {"e": "un", "op": expr["op"], "x": _expr_to_ir(expr["x"])}
    if k == "if":
        return {
            "e": "if",
            "c": _expr_to_ir(expr["c"]),
            "t": _expr_to_ir(expr["t"]),
            "f": _expr_to_ir(expr["f"]),
        }
    if k == "lambda":
        return {"e": "lambda", "params": list(expr["params"]), "body": _expr_to_ir(expr["body"])}
    if k == "call":
        return {
            "e": "call",
            "fn": _expr_to_ir(expr["fn"]),
            "args": [_expr_to_ir(a) for a in expr["args"]],
        }
    if k == "member":
        out: dict[str, Any] = {"e": "member", "x": _expr_to_ir(expr["x"]), "name": expr["name"]}
        if expr.get("safe"):
            out["safe"] = True
        return out
    if k == "index":
        return {"e": "index", "x": _expr_to_ir(expr["x"]), "i": _expr_to_ir(expr["i"])}
    if k == "with":
        return {"e": "with", "base": _expr_to_ir(expr["base"]), "patch": _expr_to_ir(expr["patch"])}
    if k == "pattern":
        return {"e": "pattern", "re": expr["re"]}
    if k == "match":
        arms: list[dict[str, Any]] = []
        for a in expr["arms"]:
            arm: dict[str, Any] = {"v": a["v"]}
            if a.get("type") is not None:
                arm["type"] = _type_to_ir(a["type"], None)
            arm["body"] = _expr_to_ir(a["body"])
            arms.append(arm)
        return {"e": "match", "subject": _expr_to_ir(expr["subject"]), "arms": arms}
    raise ValueError(f"unsupported expression kind in AST->IR: {k!r}")


def _expr_to_ast(expr: dict[str, Any]) -> dict[str, Any]:
    k = expr["e"]
    if k == "lit":
        return {"e": "lit", "v": _scalar_to_ast(expr["value"])}
    if k == "quantity":
        return {"e": "unitlit", "num": float(expr["num"]), "unit": expr["unit"]}
    if k == "template":
        return {"e": "template", "parts": _template_to_ast(expr["parts"])}
    if k == "name":
        return {"e": "name", "name": expr["name"]}
    if k == "ctx":
        return {"e": "ctx", "name": expr["name"]}
    if k == "referrers":
        return {"e": "referrers", "type": expr["type"], "member": expr["member"]}
    if k == "obj":
        entries: list[dict[str, Any]] = []
        for en in expr["entries"]:
            if en["kind"] == "spread":
                entries.append(
                    {"key": "...", "val": {"e": "spread", "expr": _expr_to_ast(en["expr"])}}
                )
            else:
                entries.append({"key": en["key"], "val": _expr_to_ast(en["val"])})
        return {"e": "obj", "entries": entries}
    if k == "arr":
        return {
            "e": "arr",
            "items": [
                {"spread": bool(it["spread"]), "expr": _expr_to_ast(it["expr"])}
                for it in expr["items"]
            ],
        }
    if k == "comp":
        return {
            "e": "comp",
            "head": _expr_to_ast(expr["head"]),
            "clauses": [_clause_to_ast(c) for c in expr["clauses"]],
        }
    if k == "mapcomp":
        return {
            "e": "mapcomp",
            "key": _expr_to_ast(expr["key"]),
            "val": _expr_to_ast(expr["val"]),
            "clauses": [_clause_to_ast(c) for c in expr["clauses"]],
        }
    if k == "bin":
        return {
            "e": "bin",
            "op": expr["op"],
            "l": _expr_to_ast(expr["l"]),
            "r": _expr_to_ast(expr["r"]),
        }
    if k == "un":
        return {"e": "un", "op": expr["op"], "x": _expr_to_ast(expr["x"])}
    if k == "if":
        return {
            "e": "if",
            "c": _expr_to_ast(expr["c"]),
            "t": _expr_to_ast(expr["t"]),
            "f": _expr_to_ast(expr["f"]),
        }
    if k == "lambda":
        return {"e": "lambda", "params": list(expr["params"]), "body": _expr_to_ast(expr["body"])}
    if k == "call":
        return {
            "e": "call",
            "fn": _expr_to_ast(expr["fn"]),
            "args": [_expr_to_ast(a) for a in expr["args"]],
        }
    if k == "member":
        out: dict[str, Any] = {"e": "member", "x": _expr_to_ast(expr["x"]), "name": expr["name"]}
        if expr.get("safe"):
            out["safe"] = True
        return out
    if k == "index":
        return {"e": "index", "x": _expr_to_ast(expr["x"]), "i": _expr_to_ast(expr["i"])}
    if k == "with":
        return {
            "e": "with",
            "base": _expr_to_ast(expr["base"]),
            "patch": _expr_to_ast(expr["patch"]),
        }
    if k == "pattern":
        return {"e": "pattern", "re": expr["re"]}
    if k == "match":
        arms = [
            {
                "v": a["v"],
                "type": _type_to_ast(a["type"]) if a.get("type") is not None else None,
                "body": _expr_to_ast(a["body"]),
            }
            for a in expr["arms"]
        ]
        return {"e": "match", "subject": _expr_to_ast(expr["subject"]), "arms": arms}
    raise ValueError(f"unsupported expression kind in IR->AST: {k!r}")


def _member_to_ir(mem: dict[str, Any], source: str | None) -> dict[str, Any]:
    k = mem["m"]
    if k == "value":
        if mem.get("opt"):
            if mem.get("dflt") is not None:
                out: dict[str, Any] = {
                    "m": "defaulted",
                    "name": mem["name"],
                    "type": _type_to_ir(mem["type"], source),
                    "expr": _expr_to_ir(mem["dflt"]),
                }
            else:
                out = {
                    "m": "optional",
                    "name": mem["name"],
                    "type": _type_to_ir(mem["type"], source),
                }
        else:
            out = {
                "m": "required",
                "name": mem["name"],
                "type": _type_to_ir(mem["type"], source),
            }
    elif k == "derived":
        out = {
            "m": "hidden" if mem.get("hidden") else "derived",
            "name": mem["name"],
        }
        if mem.get("type") is not None:
            out["type"] = _type_to_ir(mem["type"], source)
        out["expr"] = _expr_to_ir(mem["expr"])
    elif k == "context":
        out = {
            "m": "context",
            "variable": mem["variable"],
            "type": _type_to_ir(mem["type"], source),
        }
    elif k == "assert":
        out = {"m": "assert", "name": mem["name"], "cond": _expr_to_ir(mem["cond"])}
        if mem.get("tail") is not None:
            out["tail"] = _tail_to_ir(mem["tail"])
    elif k == "when":
        out = {
            "m": "when",
            "cond": _expr_to_ir(mem["cond"]),
            "body": [_member_to_ir(b, source) for b in mem["body"]],
        }
    else:
        raise ValueError(f"unsupported AST member kind: {k!r}")
    anns = _anns_to_ir(mem.get("annotations"), source)
    if anns:
        out["annotations"] = anns
    origin = _loc_to_origin(mem.get("loc"), source)
    if origin is not None:
        out["origin"] = origin
    return out


def _member_to_ast(mem: dict[str, Any]) -> dict[str, Any]:
    k = mem["m"]
    if k == "required":
        out: dict[str, Any] = {
            "m": "value",
            "name": mem["name"],
            "opt": False,
            "type": _type_to_ast(mem["type"]),
            "dflt": None,
        }
    elif k == "optional":
        out = {
            "m": "value",
            "name": mem["name"],
            "opt": True,
            "type": _type_to_ast(mem["type"]),
            "dflt": None,
        }
    elif k == "defaulted":
        out = {
            "m": "value",
            "name": mem["name"],
            "opt": True,
            "type": _type_to_ast(mem["type"]),
            "dflt": _expr_to_ast(mem["expr"]),
        }
    elif k == "derived":
        out = {
            "m": "derived",
            "name": mem["name"],
            "type": _type_to_ast(mem["type"]) if mem.get("type") is not None else None,
            "expr": _expr_to_ast(mem["expr"]),
        }
    elif k == "hidden":
        out = {
            "m": "derived",
            "name": mem["name"],
            "type": _type_to_ast(mem["type"]) if mem.get("type") is not None else None,
            "expr": _expr_to_ast(mem["expr"]),
            "hidden": True,
        }
    elif k == "context":
        out = {"m": "context", "variable": mem["variable"], "type": _type_to_ast(mem["type"])}
    elif k == "assert":
        out = {
            "m": "assert",
            "name": mem["name"],
            "cond": _expr_to_ast(mem["cond"]),
            "tail": _tail_to_ast(mem["tail"]) if mem.get("tail") is not None else None,
        }
    elif k == "when":
        out = {
            "m": "when",
            "cond": _expr_to_ast(mem["cond"]),
            "body": [_member_to_ast(b) for b in mem["body"]],
        }
    else:
        raise ValueError(f"unsupported IR member kind: {k!r}")
    anns = _anns_to_ast(mem.get("annotations"))
    if anns:
        out["annotations"] = anns
    loc = _origin_to_loc(mem.get("origin"))
    if loc is not None:
        out["loc"] = loc
    return out


def _type_to_ir(t: dict[str, Any], source: str | None) -> dict[str, Any]:
    k = t["k"]
    if k == "prim":
        return {"k": "prim", "name": t["name"]}
    if k == "lit":
        return {"k": "lit", "value": _scalar_to_ir(t["v"])}
    if k == "range":
        return {
            "k": "range",
            "lo": _bound_to_ir(t["lo"], False),
            "hi": _bound_to_ir(t["hi"], False),
            "excl": bool(t["excl"]),
        }
    if k == "pattern":
        return {"k": "pattern", "re": t["re"]}
    if k == "record":
        return {
            "k": "record",
            "members": [_member_to_ir(m, source) for m in t["members"]],
            "open": bool(t["open"]),
        }
    if k == "map":
        return {
            "k": "map",
            "key": _type_to_ir(t["key"], source),
            "val": _type_to_ir(t["val"], source),
        }
    if k == "array":
        out: dict[str, Any] = {"k": "array", "elem": _type_to_ir(t["elem"], source)}
        if t.get("lo") is not None:
            out["lo"] = _bound_to_ir(t["lo"], True)
        if t.get("hi") is not None:
            out["hi"] = _bound_to_ir(t["hi"], True)
        if t.get("excl"):
            out["excl"] = True
        return out
    if k == "union":
        return {"k": "union", "arms": [_type_to_ir(a, source) for a in t["arms"]]}
    if k == "isect":
        return {"k": "isect", "arms": [_type_to_ir(a, source) for a in t["arms"]]}
    if k == "func":
        return {
            "k": "func",
            "params": [_type_to_ir(p, source) for p in t["params"]],
            "ret": _type_to_ir(t["ret"], source),
        }
    if k == "named":
        out = {
            "k": "named",
            "name": t["name"],
            "args": [_type_to_ir(a, source) for a in t.get("args") or []],
        }
        if t.get("preds"):
            out["preds"] = [_expr_to_ir(p) for p in t["preds"]]
        if t.get("ext") is not None:
            out["ext"] = _type_to_ir(t["ext"], source)
        return out
    raise ValueError(f"unsupported AST type kind: {k!r}")


def _type_to_ast(t: dict[str, Any]) -> dict[str, Any]:
    k = t["k"]
    if k == "prim":
        return {"k": "prim", "name": t["name"]}
    if k == "lit":
        return {"k": "lit", "v": _scalar_to_ast(t["value"])}
    if k == "range":
        return {
            "k": "range",
            "lo": _bound_to_ast(t["lo"]),
            "hi": _bound_to_ast(t["hi"]),
            "excl": bool(t["excl"]),
        }
    if k == "pattern":
        return {"k": "pattern", "re": t["re"]}
    if k == "record":
        return {
            "k": "record",
            "members": [_member_to_ast(m) for m in t["members"]],
            "open": bool(t["open"]),
        }
    if k == "map":
        return {"k": "map", "key": _type_to_ast(t["key"]), "val": _type_to_ast(t["val"])}
    if k == "array":
        out: dict[str, Any] = {"k": "array", "elem": _type_to_ast(t["elem"])}
        if t.get("lo") is not None:
            out["lo"] = _bound_to_ast(t["lo"])
        if t.get("hi") is not None:
            out["hi"] = _bound_to_ast(t["hi"])
        if t.get("excl"):
            out["excl"] = True
        return out
    if k == "union":
        return {"k": "union", "arms": [_type_to_ast(a) for a in t["arms"]]}
    if k == "isect":
        return {"k": "isect", "arms": [_type_to_ast(a) for a in t["arms"]]}
    if k == "func":
        return {
            "k": "func",
            "params": [_type_to_ast(p) for p in t["params"]],
            "ret": _type_to_ast(t["ret"]),
        }
    if k == "named":
        return {
            "k": "named",
            "name": t["name"],
            "args": [_type_to_ast(a) for a in t.get("args") or []],
            "preds": [_expr_to_ast(p) for p in t["preds"]] if t.get("preds") else None,
            "ext": _type_to_ast(t["ext"]) if t.get("ext") is not None else None,
        }
    raise ValueError(f"unsupported IR type kind: {k!r}")


def _decl_to_ir(
    decl: dict[str, Any],
    source: str | None,
    import_rewrites: dict[str, str] | None,
) -> dict[str, Any]:
    k = decl["d"]
    if k == "type":
        out: dict[str, Any] = {"d": "type", "name": decl["name"]}
        if decl.get("params"):
            params: list[dict[str, Any]] = []
            for p in decl["params"]:
                tp: dict[str, Any] = {"name": p["name"]}
                if p.get("type") is not None:
                    tp["type"] = _type_to_ir(p["type"], source)
                params.append(tp)
            out["params"] = params
        out["type"] = _type_to_ir(decl["type"], source)
        if decl.get("tail") is not None:
            out["tail"] = _tail_to_ir(decl["tail"])
    elif k == "const":
        out = {"d": "const", "name": decl["name"]}
        if decl.get("type") is not None:
            out["type"] = _type_to_ir(decl["type"], source)
        out["expr"] = _expr_to_ir(decl["expr"])
    elif k == "func":
        out = {
            "d": "func",
            "name": decl["name"],
            "params": [
                {"name": p["name"], "type": _type_to_ir(p["type"], source)} for p in decl["params"]
            ],
        }
        if decl.get("ret") is not None:
            out["ret"] = _type_to_ir(decl["ret"], source)
        out["body"] = _expr_to_ir(decl["body"])
    elif k == "output":
        out = {
            "d": "output",
            "name": decl["name"],
            "type": _type_to_ir(decl["type"], source),
            "expr": _expr_to_ir(decl["expr"]),
        }
    elif k == "input":
        out = {"d": "input", "name": decl["name"], "type": _type_to_ir(decl["type"], source)}
        if decl.get("fallback") is not None:
            out["fallback"] = _expr_to_ir(decl["fallback"])
    elif k == "diagnostic":
        out = {
            "d": "diagnostic",
            "name": decl["name"],
            "params": [
                {"name": p["name"], "type": _type_to_ir(p["type"], source)} for p in decl["params"]
            ],
            "severity": decl["severity"],
            "template": _template_to_ir(decl["template"]),
        }
    elif k == "dimension":
        out = {"d": "dimension", "name": decl["name"]}
        if decl.get("terms") is not None:
            out["terms"] = [{"name": tm["name"], "exp": int(tm["exp"])} for tm in decl["terms"]]
    elif k == "unit":
        out = {"d": "unit", "name": decl["name"]}
        if decl.get("dim") is not None:
            out["dim"] = decl["dim"]
        if decl.get("factor") is not None:
            out["factor"] = _expr_to_ir(decl["factor"])
        if decl.get("base") is not None:
            out["base"] = decl["base"]
    elif k == "import":
        spec = decl["from"]
        rewritten = import_rewrites.get(spec, spec) if import_rewrites else spec
        out = {"d": "import", "from": rewritten}
        if decl.get("names") is not None:
            items: list[dict[str, Any]] = []
            for it in decl["names"]:
                entry: dict[str, Any] = {"name": it["name"]}
                if it.get("as") is not None:
                    entry["as"] = it["as"]
                items.append(entry)
            out["names"] = items
        if decl.get("ns") is not None:
            out["ns"] = decl["ns"]
    elif k == "re_export":
        spec = decl["from"]
        rewritten = import_rewrites.get(spec, spec) if import_rewrites else spec
        items = []
        for it in decl["names"]:
            entry = {"name": it["name"]}
            if it.get("as") is not None:
                entry["as"] = it["as"]
            items.append(entry)
        out = {"d": "re_export", "from": rewritten, "names": items}
    else:
        raise ValueError(f"unsupported AST declaration kind: {k!r}")

    if decl.get("exported"):
        out["exported"] = True
    anns = _anns_to_ir(decl.get("annotations"), source)
    if anns:
        out["annotations"] = anns
    origin = _loc_to_origin(decl.get("loc"), source)
    if origin is not None:
        out["origin"] = origin
    return out


def _decl_to_ast(decl: dict[str, Any]) -> dict[str, Any]:
    k = decl["d"]
    if k == "type":
        params = (
            [
                {
                    "name": p["name"],
                    "type": _type_to_ast(p["type"]) if p.get("type") is not None else None,
                }
                for p in decl["params"]
            ]
            if decl.get("params")
            else None
        )
        out: dict[str, Any] = {
            "d": "type",
            "name": decl["name"],
            "params": params,
            "type": _type_to_ast(decl["type"]),
            "tail": _tail_to_ast(decl["tail"]) if decl.get("tail") is not None else None,
        }
    elif k == "const":
        out = {
            "d": "const",
            "name": decl["name"],
            "type": _type_to_ast(decl["type"]) if decl.get("type") is not None else None,
            "expr": _expr_to_ast(decl["expr"]),
        }
    elif k == "func":
        out = {
            "d": "func",
            "name": decl["name"],
            "params": [
                {"name": p["name"], "type": _type_to_ast(p["type"])} for p in decl["params"]
            ],
            "ret": _type_to_ast(decl["ret"]) if decl.get("ret") is not None else None,
            "body": _expr_to_ast(decl["body"]),
        }
    elif k == "output":
        out = {
            "d": "output",
            "name": decl["name"],
            "type": _type_to_ast(decl["type"]),
            "expr": _expr_to_ast(decl["expr"]),
        }
    elif k == "input":
        out = {
            "d": "input",
            "name": decl["name"],
            "type": _type_to_ast(decl["type"]),
            "fallback": _expr_to_ast(decl["fallback"])
            if decl.get("fallback") is not None
            else None,
        }
    elif k == "diagnostic":
        out = {
            "d": "diagnostic",
            "name": decl["name"],
            "params": [
                {"name": p["name"], "type": _type_to_ast(p["type"])} for p in decl["params"]
            ],
            "severity": decl["severity"],
            "template": _template_to_ast(decl["template"]),
        }
    elif k == "dimension":
        out = {
            "d": "dimension",
            "name": decl["name"],
            "terms": [{"name": tm["name"], "exp": int(tm["exp"])} for tm in decl["terms"]]
            if decl.get("terms") is not None
            else None,
        }
    elif k == "unit":
        out = {"d": "unit", "name": decl["name"]}
        if decl.get("dim") is not None:
            out["dim"] = decl["dim"]
        if decl.get("factor") is not None:
            out["factor"] = _expr_to_ast(decl["factor"])
        if decl.get("base") is not None:
            out["base"] = decl["base"]
    elif k == "import":
        out = {"d": "import", "from": decl["from"]}
        if decl.get("names") is not None:
            out["names"] = [{"name": it["name"], "as": it.get("as")} for it in decl["names"]]
        if decl.get("ns") is not None:
            out["ns"] = decl["ns"]
    elif k == "re_export":
        out = {
            "d": "re_export",
            "from": decl["from"],
            "names": [{"name": it["name"], "as": it.get("as")} for it in decl["names"]],
        }
    else:
        raise ValueError(f"unsupported IR declaration kind: {k!r}")

    if decl.get("exported"):
        out["exported"] = True
    anns = _anns_to_ast(decl.get("annotations"))
    if anns:
        out["annotations"] = anns
    loc = _origin_to_loc(decl.get("origin"))
    if loc is not None:
        out["loc"] = loc
    return out


def ast_to_ir_module(
    module_id: str,
    decls: list[dict[str, Any]],
    source_name: str | None = None,
    import_rewrites: dict[str, str] | None = None,
) -> dict[str, Any]:
    """Lower parsed AST declarations into a syntax-free ``IrModule``."""
    out: dict[str, Any] = {
        "id": module_id,
        "declarations": [_decl_to_ir(d, source_name, import_rewrites) for d in decls],
    }
    if source_name is not None:
        out["origin"] = {"source": source_name}
    return out


def ir_to_decls(mod: dict[str, Any]) -> list[dict[str, Any]]:
    """Lower an ``IrModule`` directly into core AST declarations in memory."""
    return [_decl_to_ast(d) for d in mod["declarations"]]


# ---------------- origin stripping ----------------


def _strip_anns(anns: list[dict[str, Any]] | None) -> list[dict[str, Any]] | None:
    if not anns:
        return None
    return [{"name": a["name"], "args": list(a["args"])} for a in anns]


def _strip_member_origin(mem: dict[str, Any]) -> dict[str, Any]:
    out = dict(mem)
    out.pop("origin", None)
    if out.get("m") == "when":
        out["body"] = [_strip_member_origin(b) for b in out["body"]]
    elif out.get("m") in ("required", "optional", "defaulted", "context") or (
        out.get("m") in ("derived", "hidden") and out.get("type") is not None
    ):
        out["type"] = _strip_type_origin(out["type"])
    anns = _strip_anns(out.get("annotations"))
    if anns:
        out["annotations"] = anns
    else:
        out.pop("annotations", None)
    return out


def _strip_type_origin(t: dict[str, Any]) -> dict[str, Any]:
    k = t["k"]
    if k == "record":
        return {
            "k": "record",
            "members": [_strip_member_origin(m) for m in t["members"]],
            "open": bool(t["open"]),
        }
    if k == "map":
        return {
            "k": "map",
            "key": _strip_type_origin(t["key"]),
            "val": _strip_type_origin(t["val"]),
        }
    if k == "array":
        out: dict[str, Any] = {"k": "array", "elem": _strip_type_origin(t["elem"])}
        if t.get("lo") is not None:
            out["lo"] = dict(t["lo"])
        if t.get("hi") is not None:
            out["hi"] = dict(t["hi"])
        if t.get("excl"):
            out["excl"] = True
        return out
    if k in ("union", "isect"):
        return {"k": k, "arms": [_strip_type_origin(a) for a in t["arms"]]}
    if k == "func":
        return {
            "k": "func",
            "params": [_strip_type_origin(p) for p in t["params"]],
            "ret": _strip_type_origin(t["ret"]),
        }
    if k == "named":
        out = {"k": "named", "name": t["name"], "args": [_strip_type_origin(a) for a in t["args"]]}
        if t.get("preds"):
            out["preds"] = list(t["preds"])
        if t.get("ext") is not None:
            out["ext"] = _strip_type_origin(t["ext"])
        return out
    return dict(t)


def _strip_decl_origin(decl: dict[str, Any]) -> dict[str, Any]:
    out = dict(decl)
    out.pop("origin", None)
    anns = _strip_anns(out.get("annotations"))
    if anns:
        out["annotations"] = anns
    else:
        out.pop("annotations", None)
    k = out["d"]
    if k == "type":
        if out.get("params"):
            out["params"] = [
                {"name": p["name"], "type": _strip_type_origin(p["type"])}
                if p.get("type") is not None
                else {"name": p["name"]}
                for p in out["params"]
            ]
        out["type"] = _strip_type_origin(out["type"])
    elif k == "const" and out.get("type") is not None:
        out["type"] = _strip_type_origin(out["type"])
    elif k == "func":
        out["params"] = [
            {"name": p["name"], "type": _strip_type_origin(p["type"])} for p in out["params"]
        ]
        if out.get("ret") is not None:
            out["ret"] = _strip_type_origin(out["ret"])
    elif k in ("output", "input"):
        out["type"] = _strip_type_origin(out["type"])
    elif k == "diagnostic":
        out["params"] = [
            {"name": p["name"], "type": _strip_type_origin(p["type"])} for p in out["params"]
        ]
    return out


def strip_ir_origins(envelope: dict[str, Any]) -> dict[str, Any]:
    """Return a deep copy of ``envelope`` with all ``origin`` metadata removed."""
    return {
        "ir_version": envelope["ir_version"],
        "entry": envelope["entry"],
        "modules": [
            {"id": m["id"], "declarations": [_strip_decl_origin(d) for d in m["declarations"]]}
            for m in envelope["modules"]
        ],
        "extensions": list(envelope.get("extensions") or []),
    }


# ---------------- validation and decoding ----------------


def _to_plain_json_obj(v: Any) -> Any:
    if isinstance(v, JObj):
        return {k: _to_plain_json_obj(val) for k, val in v.entries}
    if isinstance(v, list):
        return [_to_plain_json_obj(x) for x in v]
    return v


def _as_dict(v: Any) -> dict[str, Any] | None:
    if isinstance(v, JObj):
        return dict(v.entries)
    if isinstance(v, dict):
        return v
    return None


def _is_finite_float_lexeme(s: Any) -> bool:
    if not isinstance(s, str) or not _FLOAT_LEX_RE.match(s):
        return False
    try:
        return math.isfinite(float(s))
    except ValueError:
        return False


def _is_finite_num_lexeme(s: Any) -> bool:
    if not isinstance(s, str) or not _NUM_LEX_RE.match(s):
        return False
    try:
        return math.isfinite(float(s))
    except ValueError:
        return False


def _fmt_tok(v: Any) -> str:
    if v is None:
        return "undefined"
    if is_bool(v):
        return "true" if v else "false"
    return str(v)


class _IrDecoder:
    def __init__(self, file: str) -> None:
        self.file = file
        self.diags: list[dict[str, Any]] = []

    def err(self, code: str, message: str, path: str) -> None:
        self.diags.append(make_core_diagnostic(self.file, "error", message, path, code=code))

    def read_origin(self, v: Any, path: str) -> dict[str, Any] | None:
        m = _as_dict(v)
        if m is None:
            self.err("E1001", "origin must be an object", path)
            return None
        source = m.get("source")
        if not _is_non_empty_str(source):
            self.err("E1001", "origin.source must be a non-empty string", f"{path}.source")
            return None
        out: dict[str, Any] = {"source": source}
        for key in ("line", "col", "end_line", "end_col"):
            if key in m and m[key] is not None:
                raw = m[key]
                if not _is_pos_int(raw):
                    self.err("E1001", f"origin.{key} must be a positive integer", f"{path}.{key}")
                else:
                    out[key] = raw
        return out

    def read_scalar(self, v: Any, path: str) -> dict[str, Any] | None:
        m = _as_dict(v)
        if m is None:
            self.err("E1001", "scalar must be an object", path)
            return None
        k = m.get("k")
        if k == "null":
            return {"k": "null"}
        if k == "bool":
            if not is_bool(m.get("v")):
                self.err("E1001", "bool scalar value must be boolean", f"{path}.v")
                return None
            return {"k": "bool", "v": m["v"]}
        if k == "string":
            if not is_str(m.get("v")):
                self.err("E1001", "string scalar value must be string", f"{path}.v")
                return None
            return {"k": "string", "v": m["v"]}
        if k == "int":
            s = m.get("v")
            if not isinstance(s, str) or not _INT_LEX_RE.match(s):
                self.err("E1001", f"invalid canonical integer scalar: {_fmt_tok(s)}", f"{path}.v")
                return None
            return {"k": "int", "v": s}
        if k == "float":
            s = m.get("v")
            if not _is_finite_float_lexeme(s):
                self.err("E1001", f"invalid canonical float scalar: {_fmt_tok(s)}", f"{path}.v")
                return None
            return {"k": "float", "v": s}
        self.err("E1001", f"unknown scalar kind: {_fmt_tok(k)}", f"{path}.k")
        return None

    def read_bound(self, v: Any, path: str) -> dict[str, Any] | None:
        m = _as_dict(v)
        if m is None:
            self.err("E1001", "bound must be an object", path)
            return None
        k = m.get("k")
        if k in ("int", "float"):
            return self.read_scalar(v, path)
        if k == "const":
            name = m.get("name")
            if not _is_non_empty_str(name):
                self.err("E1001", "const bound name must be a non-empty string", f"{path}.name")
                return None
            return {"k": "const", "name": name}
        self.err("E1001", f"unknown bound kind: {_fmt_tok(k)}", f"{path}.k")
        return None

    def read_template(self, v: Any, path: str) -> list[dict[str, Any]]:
        if not isinstance(v, list):
            self.err("E1001", "template parts must be an array", path)
            return []
        parts: list[dict[str, Any]] = []
        for i, raw in enumerate(v):
            ip = f"{path}[{i}]"
            m = _as_dict(raw)
            if m is None:
                self.err("E1001", "template part must be an object", ip)
                continue
            k = m.get("k")
            if k == "text":
                val = m.get("v")
                if not isinstance(val, str):
                    self.err("E1001", "text template part requires string v", f"{ip}.v")
                else:
                    parts.append({"k": "text", "v": val})
            elif k == "expr":
                ex = self.read_expr(m.get("expr"), f"{ip}.expr")
                if ex is not None:
                    parts.append({"k": "expr", "expr": ex})
            else:
                self.err("E1001", f"unknown template part kind: {_fmt_tok(k)}", f"{ip}.k")
        return parts

    def read_tail(self, v: Any, path: str) -> dict[str, Any] | None:
        m = _as_dict(v)
        if m is None:
            self.err("E1001", "else tail must be an object", path)
            return None
        t = m.get("t")
        if t == "inline":
            sev = m.get("severity")
            if not isinstance(sev, str) or sev not in _SEVERITIES:
                self.err("E1001", f"invalid severity: {_fmt_tok(sev)}", f"{path}.severity")
                return None
            return {
                "t": "inline",
                "severity": sev,
                "template": self.read_template(m.get("template"), f"{path}.template"),
            }
        if t == "ref":
            name = m.get("name")
            args = m.get("args")
            if not _is_non_empty_str(name) or not isinstance(args, list):
                self.err("E1001", "ref tail requires name and args array", path)
                return None
            parsed_args: list[dict[str, Any]] = []
            for i, a in enumerate(args):
                ex = self.read_expr(a, f"{path}.args[{i}]")
                if ex is not None:
                    parsed_args.append(ex)
            return {"t": "ref", "name": name, "args": parsed_args}
        self.err("E1001", f"unknown tail kind: {_fmt_tok(t)}", f"{path}.t")
        return None

    def read_anns(self, v: Any, path: str) -> list[dict[str, Any]]:
        if not isinstance(v, list):
            self.err("E1001", "annotations must be an array", path)
            return []
        anns: list[dict[str, Any]] = []
        for i, raw in enumerate(v):
            ap = f"{path}[{i}]"
            m = _as_dict(raw)
            if m is None:
                self.err("E1001", "annotation must be an object", ap)
                continue
            name = m.get("name")
            raw_args = m.get("args")
            if not _is_non_empty_str(name) or not isinstance(raw_args, list):
                self.err("E1001", "annotation requires name and args array", ap)
                continue
            args: list[dict[str, Any]] = []
            for j, a in enumerate(raw_args):
                ex = self.read_expr(a, f"{ap}.args[{j}]")
                if ex is not None:
                    args.append(ex)
            item: dict[str, Any] = {"name": name, "args": args}
            if m.get("origin") is not None:
                orig = self.read_origin(m["origin"], f"{ap}.origin")
                if orig is not None:
                    item["origin"] = orig
            anns.append(item)
        return anns

    def read_clauses(self, v: Any, path: str) -> list[dict[str, Any]]:
        if not isinstance(v, list):
            self.err("E1001", "clauses must be an array", path)
            return []
        out: list[dict[str, Any]] = []
        for i, raw in enumerate(v):
            cp = f"{path}[{i}]"
            m = _as_dict(raw)
            if m is None:
                self.err("E1001", "for clause must be an object", cp)
                continue
            vn = m.get("v")
            if not _is_non_empty_str(vn):
                self.err("E1001", "clause variable must be non-empty string", f"{cp}.v")
            it = self.read_expr(m.get("iter"), f"{cp}.iter")
            raw_filters = m.get("filters")
            if not isinstance(raw_filters, list):
                self.err("E1001", "clause filters must be an array", f"{cp}.filters")
                continue
            filters: list[dict[str, Any]] = []
            for j, rf in enumerate(raw_filters):
                ex = self.read_expr(rf, f"{cp}.filters[{j}]")
                if ex is not None:
                    filters.append(ex)
            if _is_non_empty_str(vn) and it is not None:
                out.append({"v": vn, "iter": it, "filters": filters})
        return out

    def read_expr(self, v: Any, path: str) -> dict[str, Any] | None:
        m = _as_dict(v)
        if m is None:
            self.err("E1001", "expression must be an object", path)
            return None
        kind = m.get("e")
        if kind == "lit":
            sc = self.read_scalar(m.get("value"), f"{path}.value")
            return {"e": "lit", "value": sc} if sc is not None else None
        if kind == "quantity":
            num = m.get("num")
            if not _is_finite_num_lexeme(num):
                self.err(
                    "E1001", f"invalid quantity numeric literal: {_fmt_tok(num)}", f"{path}.num"
                )
                return None
            unit = m.get("unit")
            if not _is_non_empty_str(unit):
                self.err("E1001", "quantity unit must be non-empty string", f"{path}.unit")
                return None
            return {"e": "quantity", "num": num, "unit": unit}
        if kind == "template":
            return {"e": "template", "parts": self.read_template(m.get("parts"), f"{path}.parts")}
        if kind == "name":
            name = m.get("name")
            if not _is_non_empty_str(name):
                self.err("E1001", "name expression requires non-empty name", f"{path}.name")
                return None
            return {"e": "name", "name": name}
        if kind == "ctx":
            name = m.get("name")
            if not isinstance(name, str) or name not in _CTX_NAMES:
                self.err("E1001", f"invalid context variable: {_fmt_tok(name)}", f"{path}.name")
                return None
            return {"e": "ctx", "name": name}
        if kind == "referrers":
            ty = m.get("type")
            mem = m.get("member")
            if not _is_non_empty_str(ty) or not _is_non_empty_str(mem):
                self.err("E1001", "referrers requires type and member", path)
                return None
            return {"e": "referrers", "type": ty, "member": mem}
        if kind == "obj":
            raw_entries = m.get("entries")
            if not isinstance(raw_entries, list):
                self.err("E1001", "obj entries must be an array", f"{path}.entries")
                return None
            entries: list[dict[str, Any]] = []
            for i, item in enumerate(raw_entries):
                ep = f"{path}.entries[{i}]"
                em = _as_dict(item)
                if em is None:
                    self.err("E1001", "obj entry must be an object", ep)
                    continue
                ek = em.get("kind")
                if ek == "kv":
                    key = em.get("key")
                    if not is_str(key):
                        self.err("E1001", "kv key must be string", f"{ep}.key")
                    val = self.read_expr(em.get("val"), f"{ep}.val")
                    if is_str(key) and val is not None:
                        entries.append({"kind": "kv", "key": key, "val": val})
                elif ek == "spread":
                    ex = self.read_expr(em.get("expr"), f"{ep}.expr")
                    if ex is not None:
                        entries.append({"kind": "spread", "expr": ex})
                else:
                    self.err("E1001", f"unknown obj entry kind: {_fmt_tok(ek)}", f"{ep}.kind")
            return {"e": "obj", "entries": entries}
        if kind == "arr":
            raw_items = m.get("items")
            if not isinstance(raw_items, list):
                self.err("E1001", "arr items must be an array", f"{path}.items")
                return None
            items: list[dict[str, Any]] = []
            for i, item in enumerate(raw_items):
                ip = f"{path}.items[{i}]"
                im = _as_dict(item)
                if im is None:
                    self.err("E1001", "arr item must be an object", ip)
                    continue
                spread = im.get("spread")
                if not is_bool(spread):
                    self.err("E1001", "arr item spread must be boolean", f"{ip}.spread")
                ex = self.read_expr(im.get("expr"), f"{ip}.expr")
                if is_bool(spread) and ex is not None:
                    items.append({"spread": spread, "expr": ex})
            return {"e": "arr", "items": items}
        if kind == "comp":
            head = self.read_expr(m.get("head"), f"{path}.head")
            clauses = self.read_clauses(m.get("clauses"), f"{path}.clauses")
            return {"e": "comp", "head": head, "clauses": clauses} if head is not None else None
        if kind == "mapcomp":
            key = self.read_expr(m.get("key"), f"{path}.key")
            val = self.read_expr(m.get("val"), f"{path}.val")
            clauses = self.read_clauses(m.get("clauses"), f"{path}.clauses")
            return (
                {"e": "mapcomp", "key": key, "val": val, "clauses": clauses}
                if key is not None and val is not None
                else None
            )
        if kind == "bin":
            op = m.get("op")
            if not _is_non_empty_str(op):
                self.err("E1001", "bin op must be non-empty string", f"{path}.op")
            l = self.read_expr(m.get("l"), f"{path}.l")
            r = self.read_expr(m.get("r"), f"{path}.r")
            return (
                {"e": "bin", "op": op, "l": l, "r": r}
                if _is_non_empty_str(op) and l and r
                else None
            )
        if kind == "un":
            op = m.get("op")
            if not _is_non_empty_str(op):
                self.err("E1001", "un op must be non-empty string", f"{path}.op")
            x = self.read_expr(m.get("x"), f"{path}.x")
            return {"e": "un", "op": op, "x": x} if _is_non_empty_str(op) and x else None
        if kind == "if":
            c = self.read_expr(m.get("c"), f"{path}.c")
            t = self.read_expr(m.get("t"), f"{path}.t")
            f = self.read_expr(m.get("f"), f"{path}.f")
            return {"e": "if", "c": c, "t": t, "f": f} if c and t and f else None
        if kind == "lambda":
            params = m.get("params")
            if not isinstance(params, list) or not all(_is_non_empty_str(p) for p in params):
                self.err("E1001", "lambda params must be non-empty strings", f"{path}.params")
            body = self.read_expr(m.get("body"), f"{path}.body")
            return (
                {"e": "lambda", "params": list(params), "body": body}
                if isinstance(params, list) and all(_is_non_empty_str(p) for p in params) and body
                else None
            )
        if kind == "call":
            fn = self.read_expr(m.get("fn"), f"{path}.fn")
            raw_args = m.get("args")
            if not isinstance(raw_args, list):
                self.err("E1001", "call args must be an array", f"{path}.args")
                return None
            args: list[dict[str, Any]] = []
            for i, a in enumerate(raw_args):
                ex = self.read_expr(a, f"{path}.args[{i}]")
                if ex is not None:
                    args.append(ex)
            return {"e": "call", "fn": fn, "args": args} if fn else None
        if kind == "member":
            x = self.read_expr(m.get("x"), f"{path}.x")
            name = m.get("name")
            if not _is_non_empty_str(name):
                self.err("E1001", "member access requires non-empty name", f"{path}.name")
            safe = m.get("safe")
            if safe is not None and not is_bool(safe):
                self.err("E1001", "member safe must be boolean", f"{path}.safe")
            if x is None or not _is_non_empty_str(name):
                return None
            out: dict[str, Any] = {"e": "member", "x": x, "name": name}
            if safe:
                out["safe"] = True
            return out
        if kind == "index":
            x = self.read_expr(m.get("x"), f"{path}.x")
            idx = self.read_expr(m.get("i"), f"{path}.i")
            return {"e": "index", "x": x, "i": idx} if x and idx else None
        if kind == "with":
            base = self.read_expr(m.get("base"), f"{path}.base")
            patch = self.read_expr(m.get("patch"), f"{path}.patch")
            return {"e": "with", "base": base, "patch": patch} if base and patch else None
        if kind == "pattern":
            re_src = m.get("re")
            if not is_str(re_src):
                self.err("E1001", "pattern re must be string", f"{path}.re")
                return None
            return {"e": "pattern", "re": re_src}
        if kind == "match":
            subject = self.read_expr(m.get("subject"), f"{path}.subject")
            raw_arms = m.get("arms")
            if not isinstance(raw_arms, list):
                self.err("E1001", "match arms must be an array", f"{path}.arms")
                return None
            arms: list[dict[str, Any]] = []
            for i, raw in enumerate(raw_arms):
                ap = f"{path}.arms[{i}]"
                am = _as_dict(raw)
                if am is None:
                    self.err("E1001", "match arm must be an object", ap)
                    continue
                av = am.get("v")
                if not _is_non_empty_str(av):
                    self.err("E1001", "match arm variable must be non-empty string", f"{ap}.v")
                ty = (
                    self.read_type(am["type"], f"{ap}.type") if am.get("type") is not None else None
                )
                body = self.read_expr(am.get("body"), f"{ap}.body")
                if _is_non_empty_str(av) and body is not None:
                    arm: dict[str, Any] = {"v": av}
                    if ty is not None:
                        arm["type"] = ty
                    arm["body"] = body
                    arms.append(arm)
            return {"e": "match", "subject": subject, "arms": arms} if subject else None

        self.err("E1001", f"unknown expression kind: {_fmt_tok(kind)}", f"{path}.e")
        return None

    def read_member(self, v: Any, path: str) -> dict[str, Any] | None:
        m = _as_dict(v)
        if m is None:
            self.err("E1001", "member must be an object", path)
            return None
        mk = m.get("m")
        if mk in ("required", "optional"):
            name = m.get("name")
            if not _is_non_empty_str(name):
                self.err("E1001", "member name must be non-empty string", f"{path}.name")
            ty = self.read_type(m.get("type"), f"{path}.type")
            out: dict[str, Any] | None = (
                {"m": mk, "name": name, "type": ty} if _is_non_empty_str(name) and ty else None
            )
        elif mk == "defaulted":
            name = m.get("name")
            if not _is_non_empty_str(name):
                self.err("E1001", "member name must be non-empty string", f"{path}.name")
            ty = self.read_type(m.get("type"), f"{path}.type")
            ex = self.read_expr(m.get("expr"), f"{path}.expr")
            out = (
                {"m": "defaulted", "name": name, "type": ty, "expr": ex}
                if _is_non_empty_str(name) and ty and ex
                else None
            )
        elif mk in ("derived", "hidden"):
            name = m.get("name")
            if not _is_non_empty_str(name):
                self.err("E1001", "member name must be non-empty string", f"{path}.name")
            ty = self.read_type(m["type"], f"{path}.type") if m.get("type") is not None else None
            ex = self.read_expr(m.get("expr"), f"{path}.expr")
            if _is_non_empty_str(name) and ex is not None:
                out = {"m": mk, "name": name}
                if ty is not None:
                    out["type"] = ty
                out["expr"] = ex
            else:
                out = None
        elif mk == "context":
            var_name = m.get("variable")
            if not isinstance(var_name, str) or var_name not in _DECL_CTX_VARS:
                self.err(
                    "E1001",
                    f"invalid context member variable: {_fmt_tok(var_name)}",
                    f"{path}.variable",
                )
            ty = self.read_type(m.get("type"), f"{path}.type")
            out = (
                {"m": "context", "variable": var_name, "type": ty}
                if isinstance(var_name, str) and var_name in _DECL_CTX_VARS and ty
                else None
            )
        elif mk == "assert":
            name = m.get("name")
            if not _is_non_empty_str(name):
                self.err("E1001", "assert name must be non-empty string", f"{path}.name")
            cond = self.read_expr(m.get("cond"), f"{path}.cond")
            tail = self.read_tail(m["tail"], f"{path}.tail") if m.get("tail") is not None else None
            if _is_non_empty_str(name) and cond is not None:
                out = {"m": "assert", "name": name, "cond": cond}
                if tail is not None:
                    out["tail"] = tail
            else:
                out = None
        elif mk == "when":
            cond = self.read_expr(m.get("cond"), f"{path}.cond")
            raw_body = m.get("body")
            if not isinstance(raw_body, list):
                self.err("E1001", "when body must be an array", f"{path}.body")
                return None
            body: list[dict[str, Any]] = []
            for i, rm in enumerate(raw_body):
                parsed = self.read_member(rm, f"{path}.body[{i}]")
                if parsed is not None:
                    body.append(parsed)
            out = {"m": "when", "cond": cond, "body": body} if cond else None
        else:
            self.err("E1001", f"unknown member kind: {_fmt_tok(mk)}", f"{path}.m")
            return None

        if out is None:
            return None
        if m.get("annotations") is not None:
            anns = self.read_anns(m["annotations"], f"{path}.annotations")
            if anns:
                out["annotations"] = anns
        if m.get("origin") is not None:
            orig = self.read_origin(m["origin"], f"{path}.origin")
            if orig is not None:
                out["origin"] = orig
        return out

    def read_type(self, v: Any, path: str) -> dict[str, Any] | None:
        m = _as_dict(v)
        if m is None:
            self.err("E1001", "type must be an object", path)
            return None
        tk = m.get("k")
        if tk == "prim":
            name = m.get("name")
            if not isinstance(name, str) or name not in _PRIM_NAMES:
                self.err("E1001", f"unknown primitive type: {_fmt_tok(name)}", f"{path}.name")
                return None
            return {"k": "prim", "name": name}
        if tk == "lit":
            sc = self.read_scalar(m.get("value"), f"{path}.value")
            return {"k": "lit", "value": sc} if sc else None
        if tk == "range":
            lo = self.read_bound(m.get("lo"), f"{path}.lo")
            hi = self.read_bound(m.get("hi"), f"{path}.hi")
            excl = m.get("excl")
            if not is_bool(excl):
                self.err("E1001", "range excl must be boolean", f"{path}.excl")
            return (
                {"k": "range", "lo": lo, "hi": hi, "excl": excl}
                if lo and hi and is_bool(excl)
                else None
            )
        if tk == "pattern":
            re_src = m.get("re")
            if not is_str(re_src):
                self.err("E1001", "pattern re must be string", f"{path}.re")
                return None
            return {"k": "pattern", "re": re_src}
        if tk == "record":
            raw_mems = m.get("members")
            if not isinstance(raw_mems, list):
                self.err("E1001", "record members must be an array", f"{path}.members")
                return None
            open_ = m.get("open")
            if not is_bool(open_):
                self.err("E1001", "record open must be boolean", f"{path}.open")
            members: list[dict[str, Any]] = []
            for i, rm in enumerate(raw_mems):
                parsed = self.read_member(rm, f"{path}.members[{i}]")
                if parsed is not None:
                    members.append(parsed)
            return {"k": "record", "members": members, "open": open_} if is_bool(open_) else None
        if tk == "map":
            key = self.read_type(m.get("key"), f"{path}.key")
            val = self.read_type(m.get("val"), f"{path}.val")
            return {"k": "map", "key": key, "val": val} if key and val else None
        if tk == "array":
            elem = self.read_type(m.get("elem"), f"{path}.elem")
            lo = self.read_bound(m["lo"], f"{path}.lo") if m.get("lo") is not None else None
            hi = self.read_bound(m["hi"], f"{path}.hi") if m.get("hi") is not None else None
            excl = m.get("excl")
            if excl is not None and not is_bool(excl):
                self.err("E1001", "array excl must be boolean", f"{path}.excl")
            if elem is None:
                return None
            out: dict[str, Any] = {"k": "array", "elem": elem}
            if lo is not None:
                out["lo"] = lo
            if hi is not None:
                out["hi"] = hi
            if excl:
                out["excl"] = True
            return out
        if tk in ("union", "isect"):
            raw_arms = m.get("arms")
            if not isinstance(raw_arms, list):
                self.err("E1001", f"{tk} arms must be an array", f"{path}.arms")
                return None
            arms: list[dict[str, Any]] = []
            for i, ra in enumerate(raw_arms):
                parsed = self.read_type(ra, f"{path}.arms[{i}]")
                if parsed is not None:
                    arms.append(parsed)
            return {"k": tk, "arms": arms}
        if tk == "func":
            raw_params = m.get("params")
            if not isinstance(raw_params, list):
                self.err("E1001", "func params must be an array", f"{path}.params")
                return None
            params: list[dict[str, Any]] = []
            for i, rp in enumerate(raw_params):
                parsed = self.read_type(rp, f"{path}.params[{i}]")
                if parsed is not None:
                    params.append(parsed)
            ret = self.read_type(m.get("ret"), f"{path}.ret")
            return {"k": "func", "params": params, "ret": ret} if ret else None
        if tk == "named":
            name = m.get("name")
            if not _is_non_empty_str(name):
                self.err("E1001", "named type requires non-empty name", f"{path}.name")
            raw_args = m.get("args")
            if not isinstance(raw_args, list):
                self.err("E1001", "named args must be an array", f"{path}.args")
                return None
            args: list[dict[str, Any]] = []
            for i, ra in enumerate(raw_args):
                parsed = self.read_type(ra, f"{path}.args[{i}]")
                if parsed is not None:
                    args.append(parsed)
            preds: list[dict[str, Any]] | None = None
            if m.get("preds") is not None:
                if not isinstance(m["preds"], list):
                    self.err("E1001", "named preds must be an array", f"{path}.preds")
                else:
                    preds = []
                    for i, rp in enumerate(m["preds"]):
                        ex = self.read_expr(rp, f"{path}.preds[{i}]")
                        if ex is not None:
                            preds.append(ex)
            ext = self.read_type(m["ext"], f"{path}.ext") if m.get("ext") is not None else None
            if not _is_non_empty_str(name):
                return None
            out = {"k": "named", "name": name, "args": args}
            if preds:
                out["preds"] = preds
            if ext is not None:
                out["ext"] = ext
            return out

        self.err("E1001", f"unknown type kind: {_fmt_tok(tk)}", f"{path}.k")
        return None

    def read_import_items(self, v: Any, path: str) -> list[dict[str, Any]]:
        if not isinstance(v, list):
            self.err("E1001", "import items must be an array", path)
            return []
        out: list[dict[str, Any]] = []
        for i, raw in enumerate(v):
            ip = f"{path}[{i}]"
            im = _as_dict(raw)
            if im is None:
                self.err("E1001", "import item must be an object", ip)
                continue
            name = im.get("name")
            if not _is_non_empty_str(name):
                self.err("E1001", "import item name must be non-empty string", f"{ip}.name")
                continue
            item: dict[str, Any] = {"name": name}
            alias = im.get("as")
            if alias is not None:
                if not _is_non_empty_str(alias):
                    self.err("E1001", "import item alias must be non-empty string", f"{ip}.as")
                else:
                    item["as"] = alias
            out.append(item)
        return out

    def read_decl(self, v: Any, path: str) -> dict[str, Any] | None:
        m = _as_dict(v)
        if m is None:
            self.err("E1001", "declaration must be an object", path)
            return None
        dk = m.get("d")
        out: dict[str, Any] | None = None
        if dk == "type":
            name = m.get("name")
            if not _is_non_empty_str(name):
                self.err("E1001", "type declaration requires non-empty name", f"{path}.name")
            params: list[dict[str, Any]] | None = None
            if m.get("params") is not None:
                if not isinstance(m["params"], list):
                    self.err("E1001", "type params must be an array", f"{path}.params")
                else:
                    params = []
                    for i, raw in enumerate(m["params"]):
                        pp = f"{path}.params[{i}]"
                        pm = _as_dict(raw)
                        if pm is None:
                            self.err("E1001", "type param must be an object", pp)
                            continue
                        pn = pm.get("name")
                        if not _is_non_empty_str(pn):
                            self.err("E1001", "type param name must be non-empty", f"{pp}.name")
                            continue
                        tp: dict[str, Any] = {"name": pn}
                        if pm.get("type") is not None:
                            pt = self.read_type(pm["type"], f"{pp}.type")
                            if pt is not None:
                                tp["type"] = pt
                        params.append(tp)
            ty = self.read_type(m.get("type"), f"{path}.type")
            tail = self.read_tail(m["tail"], f"{path}.tail") if m.get("tail") is not None else None
            if not _is_non_empty_str(name) or ty is None:
                return None
            type_decl: dict[str, Any] = {"d": "type", "name": name}
            if params:
                type_decl["params"] = params
            type_decl["type"] = ty
            if tail is not None:
                type_decl["tail"] = tail
            out = type_decl
        elif dk == "const":
            name = m.get("name")
            if not _is_non_empty_str(name):
                self.err("E1001", "const declaration requires non-empty name", f"{path}.name")
            ty = self.read_type(m["type"], f"{path}.type") if m.get("type") is not None else None
            ex = self.read_expr(m.get("expr"), f"{path}.expr")
            if _is_non_empty_str(name) and ex is not None:
                out = {"d": "const", "name": name}
                if ty is not None:
                    out["type"] = ty
                out["expr"] = ex
            else:
                out = None
        elif dk == "func":
            name = m.get("name")
            raw_params = m.get("params")
            if not _is_non_empty_str(name) or not isinstance(raw_params, list):
                self.err("E1001", "func requires name and params array", path)
                return None
            params_fn: list[dict[str, Any]] = []
            for i, raw in enumerate(raw_params):
                pp = f"{path}.params[{i}]"
                pm = _as_dict(raw)
                if pm is None:
                    self.err("E1001", "func param must be an object", pp)
                    continue
                pn = pm.get("name")
                pt = self.read_type(pm.get("type"), f"{pp}.type")
                if not _is_non_empty_str(pn) or pt is None:
                    self.err("E1001", "func param requires name and type", pp)
                else:
                    params_fn.append({"name": pn, "type": pt})
            ret = self.read_type(m["ret"], f"{path}.ret") if m.get("ret") is not None else None
            body = self.read_expr(m.get("body"), f"{path}.body")
            if body is not None:
                out = {"d": "func", "name": name, "params": params_fn}
                if ret is not None:
                    out["ret"] = ret
                out["body"] = body
            else:
                out = None
        elif dk == "output":
            name = m.get("name")
            if not _is_non_empty_str(name):
                self.err("E1001", "output requires non-empty name", f"{path}.name")
            ty = self.read_type(m.get("type"), f"{path}.type")
            ex = self.read_expr(m.get("expr"), f"{path}.expr")
            out = (
                {"d": "output", "name": name, "type": ty, "expr": ex}
                if _is_non_empty_str(name) and ty and ex
                else None
            )
        elif dk == "input":
            name = m.get("name")
            if not _is_non_empty_str(name):
                self.err("E1001", "input requires non-empty name", f"{path}.name")
            ty = self.read_type(m.get("type"), f"{path}.type")
            fb = (
                self.read_expr(m["fallback"], f"{path}.fallback")
                if m.get("fallback") is not None
                else None
            )
            if _is_non_empty_str(name) and ty is not None:
                out = {"d": "input", "name": name, "type": ty}
                if fb is not None:
                    out["fallback"] = fb
            else:
                out = None
        elif dk == "diagnostic":
            name = m.get("name")
            raw_params = m.get("params")
            sev = m.get("severity")
            if (
                not _is_non_empty_str(name)
                or not isinstance(raw_params, list)
                or sev not in _SEVERITIES
            ):
                self.err("E1001", "invalid diagnostic declaration", path)
                return None
            params_diag: list[dict[str, Any]] = []
            for i, raw in enumerate(raw_params):
                pp = f"{path}.params[{i}]"
                pm = _as_dict(raw)
                pn = pm.get("name") if pm else None
                pt = self.read_type(pm.get("type"), f"{pp}.type") if pm else None
                if not _is_non_empty_str(pn) or pt is None:
                    self.err("E1001", "diagnostic param requires name and type", pp)
                else:
                    params_diag.append({"name": pn, "type": pt})
            tpl = self.read_template(m.get("template"), f"{path}.template")
            out = {
                "d": "diagnostic",
                "name": name,
                "params": params_diag,
                "severity": sev,
                "template": tpl,
            }
        elif dk == "dimension":
            name = m.get("name")
            if not _is_non_empty_str(name):
                self.err("E1001", "dimension name must be non-empty", f"{path}.name")
                return None
            terms: list[dict[str, Any]] | None = None
            if m.get("terms") is not None:
                if not isinstance(m["terms"], list):
                    self.err("E1001", "dimension terms must be an array", f"{path}.terms")
                else:
                    terms = []
                    for i, raw in enumerate(m["terms"]):
                        tp_path = f"{path}.terms[{i}]"
                        tm = _as_dict(raw)
                        tn = tm.get("name") if tm else None
                        texp = tm.get("exp") if tm else None
                        if not _is_non_empty_str(tn) or not is_int(texp):
                            self.err(
                                "E1001", "dimension term requires name and integer exp", tp_path
                            )
                        else:
                            terms.append({"name": tn, "exp": texp})
            out = {"d": "dimension", "name": name}
            if terms is not None:
                out["terms"] = terms
        elif dk == "unit":
            name = m.get("name")
            if not _is_non_empty_str(name):
                self.err("E1001", "unit name must be non-empty", f"{path}.name")
                return None
            out = {"d": "unit", "name": name}
            if m.get("dim") is not None:
                if not _is_non_empty_str(m["dim"]):
                    self.err("E1001", "unit dim must be non-empty string", f"{path}.dim")
                else:
                    out["dim"] = m["dim"]
            if m.get("factor") is not None:
                fac = self.read_expr(m["factor"], f"{path}.factor")
                if fac is not None:
                    out["factor"] = fac
            if m.get("base") is not None:
                if not _is_non_empty_str(m["base"]):
                    self.err("E1001", "unit base must be non-empty string", f"{path}.base")
                else:
                    out["base"] = m["base"]
        elif dk == "import":
            from_id = m.get("from")
            if not _is_non_empty_str(from_id):
                self.err("E1001", "import from must be non-empty string", f"{path}.from")
                return None
            out = {"d": "import", "from": from_id}
            if m.get("names") is not None:
                out["names"] = self.read_import_items(m["names"], f"{path}.names")
            if m.get("ns") is not None:
                if not _is_non_empty_str(m["ns"]):
                    self.err("E1001", "import ns must be non-empty string", f"{path}.ns")
                else:
                    out["ns"] = m["ns"]
            if m.get("ns") is None and m.get("names") is None:
                self.err("E1001", "import requires names or ns", path)
        elif dk == "re_export":
            from_id = m.get("from")
            if not _is_non_empty_str(from_id):
                self.err("E1001", "re_export from must be non-empty string", f"{path}.from")
                return None
            out = {
                "d": "re_export",
                "from": from_id,
                "names": self.read_import_items(m.get("names"), f"{path}.names"),
            }
        else:
            self.err("E1001", f"unknown declaration kind: {_fmt_tok(dk)}", f"{path}.d")
            return None

        if out is None:
            return None
        if "exported" in m and m["exported"] is not None:
            if not is_bool(m["exported"]):
                self.err("E1001", "exported must be boolean", f"{path}.exported")
            elif m["exported"]:
                out["exported"] = True
        if m.get("annotations") is not None:
            anns = self.read_anns(m["annotations"], f"{path}.annotations")
            if anns:
                out["annotations"] = anns
        if m.get("origin") is not None:
            orig = self.read_origin(m["origin"], f"{path}.origin")
            if orig is not None:
                out["origin"] = orig
        return out

    def read_envelope(self, v: Any) -> dict[str, Any] | None:
        m = _as_dict(v)
        if m is None:
            self.err("E1001", "IR root must be an object", "$")
            return None
        ver = m.get("ir_version")
        if ver == IR_VERSION:
            pass
        elif isinstance(ver, str):
            self.err(
                "E1002", f'unsupported IR version "{ver}" (expected "{IR_VERSION}")', "$.ir_version"
            )
        else:
            self.err("E1001", "missing ir_version string", "$.ir_version")

        entry = m.get("entry")
        if not _is_non_empty_str(entry):
            self.err("E1001", "entry must be a non-empty string", "$.entry")

        raw_mods = m.get("modules")
        if not isinstance(raw_mods, list) or len(raw_mods) == 0:
            self.err("E1001", "modules must be a non-empty array", "$.modules")

        extensions: list[str] = []
        if "extensions" in m and m["extensions"] is not None:
            if not isinstance(m["extensions"], list):
                self.err("E1001", "extensions must be an array", "$.extensions")
            else:
                for i, item in enumerate(m["extensions"]):
                    if not _is_non_empty_str(item):
                        self.err(
                            "E1001",
                            "extension identifier must be non-empty string",
                            f"$.extensions[{i}]",
                        )
                    else:
                        extensions.append(item)

        modules: list[dict[str, Any]] = []
        ids: set[str] = set()
        if isinstance(raw_mods, list):
            for i, raw_mod in enumerate(raw_mods):
                mp = f"$.modules[{i}]"
                mm = _as_dict(raw_mod)
                if mm is None:
                    self.err("E1001", "module must be an object", mp)
                    continue
                mod_id = mm.get("id")
                if not _is_non_empty_str(mod_id):
                    self.err("E1001", "module id must be non-empty string", f"{mp}.id")
                    continue
                if mod_id in ids:
                    self.err("E1001", f'duplicate module id "{mod_id}"', f"{mp}.id")
                    continue
                ids.add(mod_id)
                raw_decls = mm.get("declarations")
                if not isinstance(raw_decls, list):
                    self.err("E1001", "module declarations must be an array", f"{mp}.declarations")
                    continue
                decls: list[dict[str, Any]] = []
                for j, rd in enumerate(raw_decls):
                    parsed = self.read_decl(rd, f"{mp}.declarations[{j}]")
                    if parsed is not None:
                        decls.append(parsed)
                mod_out: dict[str, Any] = {"id": mod_id, "declarations": decls}
                if mm.get("origin") is not None:
                    orig = self.read_origin(mm["origin"], f"{mp}.origin")
                    if orig is not None:
                        mod_out["origin"] = orig
                modules.append(mod_out)

        if _is_non_empty_str(entry) and modules and entry not in ids:
            self.err("E1001", f'entry module "{entry}" not found in modules', "$.entry")

        for i, mod in enumerate(modules):
            for j, decl in enumerate(mod["declarations"]):
                if decl["d"] in ("import", "re_export") and decl["from"] not in ids:
                    self.err(
                        "E1001",
                        f'module "{mod["id"]}" references unknown module "{decl["from"]}"',
                        f"$.modules[{i}].declarations[{j}].from",
                    )

        if self.diags:
            return None
        return {
            "ir_version": IR_VERSION,
            "entry": entry,
            "modules": modules,
            "extensions": extensions,
        }


# ---------------- canonical wire serialization ----------------


def _enc_origin(o: dict[str, Any]) -> str:
    parts = [f'"source":{json_str(o["source"])}']
    for key in ("line", "col", "end_line", "end_col"):
        if key in o and o[key] is not None:
            parts.append(f'"{key}":{int(o[key])}')
    return "{" + ",".join(parts) + "}"


def _enc_scalar(s: dict[str, Any]) -> str:
    k = s["k"]
    if k == "null":
        return '{"k":"null"}'
    if k == "bool":
        return '{"k":"bool","v":' + ("true" if s["v"] else "false") + "}"
    if k in ("int", "float", "string"):
        return f'{{"k":{json_str(k)},"v":{json_str(s["v"])}}}'
    raise ValueError(f"unsupported scalar kind: {k!r}")


def _enc_bound(b: dict[str, Any]) -> str:
    if b["k"] == "const":
        return f'{{"k":"const","name":{json_str(b["name"])}}}'
    return _enc_scalar(b)


def _enc_template(parts: list[dict[str, Any]]) -> str:
    items = [
        f'{{"k":"text","v":{json_str(p["v"])}}}'
        if p["k"] == "text"
        else f'{{"k":"expr","expr":{_enc_expr(p["expr"])}}}'
        for p in parts
    ]
    return "[" + ",".join(items) + "]"


def _enc_tail(t: dict[str, Any]) -> str:
    if t["t"] == "inline":
        return (
            f'{{"t":"inline","severity":{json_str(t["severity"])},'
            f'"template":{_enc_template(t["template"])}}}'
        )
    return (
        f'{{"t":"ref","name":{json_str(t["name"])},'
        f'"args":[{",".join(_enc_expr(a) for a in t["args"])}]}}'
    )


def _enc_anns(anns: list[dict[str, Any]]) -> str:
    items: list[str] = []
    for a in anns:
        p = [
            f'"name":{json_str(a["name"])}',
            f'"args":[{",".join(_enc_expr(x) for x in a["args"])}]',
        ]
        if a.get("origin") is not None:
            p.append(f'"origin":{_enc_origin(a["origin"])}')
        items.append("{" + ",".join(p) + "}")
    return "[" + ",".join(items) + "]"


def _enc_clauses(cs: list[dict[str, Any]]) -> str:
    items = [
        f'{{"v":{json_str(c["v"])},"iter":{_enc_expr(c["iter"])},'
        f'"filters":[{",".join(_enc_expr(f) for f in c["filters"])}]}}'
        for c in cs
    ]
    return "[" + ",".join(items) + "]"


def _enc_expr(x: dict[str, Any]) -> str:
    k = x["e"]
    if k == "lit":
        return f'{{"e":"lit","value":{_enc_scalar(x["value"])}}}'
    if k == "quantity":
        return f'{{"e":"quantity","num":{json_str(x["num"])},"unit":{json_str(x["unit"])}}}'
    if k == "template":
        return f'{{"e":"template","parts":{_enc_template(x["parts"])}}}'
    if k in ("name", "ctx"):
        return f'{{"e":{json_str(k)},"name":{json_str(x["name"])}}}'
    if k == "referrers":
        return f'{{"e":"referrers","type":{json_str(x["type"])},"member":{json_str(x["member"])}}}'
    if k == "obj":
        entries = [
            f'{{"kind":"spread","expr":{_enc_expr(en["expr"])}}}'
            if en["kind"] == "spread"
            else f'{{"kind":"kv","key":{json_str(en["key"])},"val":{_enc_expr(en["val"])}}}'
            for en in x["entries"]
        ]
        return '{"e":"obj","entries":[' + ",".join(entries) + "]}"
    if k == "arr":
        items = [
            f'{{"spread":{"true" if it["spread"] else "false"},"expr":{_enc_expr(it["expr"])}}}'
            for it in x["items"]
        ]
        return '{"e":"arr","items":[' + ",".join(items) + "]}"
    if k == "comp":
        return (
            f'{{"e":"comp","head":{_enc_expr(x["head"])},"clauses":{_enc_clauses(x["clauses"])}}}'
        )
    if k == "mapcomp":
        return (
            f'{{"e":"mapcomp","key":{_enc_expr(x["key"])},"val":{_enc_expr(x["val"])},'
            f'"clauses":{_enc_clauses(x["clauses"])}}}'
        )
    if k == "bin":
        return (
            f'{{"e":"bin","op":{json_str(x["op"])},'
            f'"l":{_enc_expr(x["l"])},"r":{_enc_expr(x["r"])}}}'
        )
    if k == "un":
        return f'{{"e":"un","op":{json_str(x["op"])},"x":{_enc_expr(x["x"])}}}'
    if k == "if":
        return (
            f'{{"e":"if","c":{_enc_expr(x["c"])},"t":{_enc_expr(x["t"])},"f":{_enc_expr(x["f"])}}}'
        )
    if k == "lambda":
        params = ",".join(json_str(p) for p in x["params"])
        return f'{{"e":"lambda","params":[{params}],"body":{_enc_expr(x["body"])}}}'
    if k == "call":
        args = ",".join(_enc_expr(a) for a in x["args"])
        return f'{{"e":"call","fn":{_enc_expr(x["fn"])},"args":[{args}]}}'
    if k == "member":
        p = ['"e":"member"', f'"x":{_enc_expr(x["x"])}', f'"name":{json_str(x["name"])}']
        if x.get("safe"):
            p.append('"safe":true')
        return "{" + ",".join(p) + "}"
    if k == "index":
        return f'{{"e":"index","x":{_enc_expr(x["x"])},"i":{_enc_expr(x["i"])}}}'
    if k == "with":
        return f'{{"e":"with","base":{_enc_expr(x["base"])},"patch":{_enc_expr(x["patch"])}}}'
    if k == "pattern":
        return f'{{"e":"pattern","re":{json_str(x["re"])}}}'
    if k == "match":
        arms: list[str] = []
        for a in x["arms"]:
            p = [f'"v":{json_str(a["v"])}']
            if a.get("type") is not None:
                p.append(f'"type":{_enc_type(a["type"])}')
            p.append(f'"body":{_enc_expr(a["body"])}')
            arms.append("{" + ",".join(p) + "}")
        return f'{{"e":"match","subject":{_enc_expr(x["subject"])},"arms":[{",".join(arms)}]}}'
    raise ValueError(f"unsupported expr kind in serializer: {k!r}")


def _enc_member(m: dict[str, Any]) -> str:
    k = m["m"]
    p: list[str] = []
    if k in ("required", "optional"):
        p.extend(
            [
                f'"m":{json_str(k)}',
                f'"name":{json_str(m["name"])}',
                f'"type":{_enc_type(m["type"])}',
            ]
        )
    elif k == "defaulted":
        p.extend(
            [
                '"m":"defaulted"',
                f'"name":{json_str(m["name"])}',
                f'"type":{_enc_type(m["type"])}',
                f'"expr":{_enc_expr(m["expr"])}',
            ]
        )
    elif k in ("derived", "hidden"):
        p.extend([f'"m":{json_str(k)}', f'"name":{json_str(m["name"])}'])
        if m.get("type") is not None:
            p.append(f'"type":{_enc_type(m["type"])}')
        p.append(f'"expr":{_enc_expr(m["expr"])}')
    elif k == "context":
        p.extend(
            [
                '"m":"context"',
                f'"variable":{json_str(m["variable"])}',
                f'"type":{_enc_type(m["type"])}',
            ]
        )
    elif k == "assert":
        p.extend(
            ['"m":"assert"', f'"name":{json_str(m["name"])}', f'"cond":{_enc_expr(m["cond"])}']
        )
        if m.get("tail") is not None:
            p.append(f'"tail":{_enc_tail(m["tail"])}')
    elif k == "when":
        p.extend(
            [
                '"m":"when"',
                f'"cond":{_enc_expr(m["cond"])}',
                f'"body":[{",".join(_enc_member(b) for b in m["body"])}]',
            ]
        )
    else:
        raise ValueError(f"unsupported member kind in serializer: {k!r}")
    if m.get("annotations"):
        p.append(f'"annotations":{_enc_anns(m["annotations"])}')
    if m.get("origin") is not None:
        p.append(f'"origin":{_enc_origin(m["origin"])}')
    return "{" + ",".join(p) + "}"


def _enc_type(t: dict[str, Any]) -> str:
    k = t["k"]
    if k == "prim":
        return f'{{"k":"prim","name":{json_str(t["name"])}}}'
    if k == "lit":
        return f'{{"k":"lit","value":{_enc_scalar(t["value"])}}}'
    if k == "range":
        return (
            f'{{"k":"range","lo":{_enc_bound(t["lo"])},"hi":{_enc_bound(t["hi"])},'
            f'"excl":{"true" if t["excl"] else "false"}}}'
        )
    if k == "pattern":
        return f'{{"k":"pattern","re":{json_str(t["re"])}}}'
    if k == "record":
        return (
            f'{{"k":"record","members":[{",".join(_enc_member(m) for m in t["members"])}],'
            f'"open":{"true" if t["open"] else "false"}}}'
        )
    if k == "map":
        return f'{{"k":"map","key":{_enc_type(t["key"])},"val":{_enc_type(t["val"])}}}'
    if k == "array":
        p = ['"k":"array"', f'"elem":{_enc_type(t["elem"])}']
        if t.get("lo") is not None:
            p.append(f'"lo":{_enc_bound(t["lo"])}')
        if t.get("hi") is not None:
            p.append(f'"hi":{_enc_bound(t["hi"])}')
        if t.get("excl"):
            p.append('"excl":true')
        return "{" + ",".join(p) + "}"
    if k in ("union", "isect"):
        return f'{{"k":{json_str(k)},"arms":[{",".join(_enc_type(a) for a in t["arms"])}]}}'
    if k == "func":
        params = ",".join(_enc_type(p) for p in t["params"])
        return f'{{"k":"func","params":[{params}],"ret":{_enc_type(t["ret"])}}}'
    if k == "named":
        p = [
            '"k":"named"',
            f'"name":{json_str(t["name"])}',
            f'"args":[{",".join(_enc_type(a) for a in t["args"])}]',
        ]
        if t.get("preds"):
            p.append(f'"preds":[{",".join(_enc_expr(x) for x in t["preds"])}]')
        if t.get("ext") is not None:
            p.append(f'"ext":{_enc_type(t["ext"])}')
        return "{" + ",".join(p) + "}"
    raise ValueError(f"unsupported type kind in serializer: {k!r}")


def _enc_import_items(items: list[dict[str, Any]]) -> str:
    xs = [
        f'{{"name":{json_str(it["name"])},"as":{json_str(it["as"])}}}'
        if it.get("as") is not None
        else f'{{"name":{json_str(it["name"])}}}'
        for it in items
    ]
    return "[" + ",".join(xs) + "]"


def _enc_decl(d: dict[str, Any]) -> str:
    k = d["d"]
    p: list[str] = []
    if k == "type":
        p.extend(['"d":"type"', f'"name":{json_str(d["name"])}'])
        if d.get("params"):
            ps = [
                f'{{"name":{json_str(tp["name"])},"type":{_enc_type(tp["type"])}}}'
                if tp.get("type") is not None
                else f'{{"name":{json_str(tp["name"])}}}'
                for tp in d["params"]
            ]
            p.append(f'"params":[{",".join(ps)}]')
        p.append(f'"type":{_enc_type(d["type"])}')
        if d.get("tail") is not None:
            p.append(f'"tail":{_enc_tail(d["tail"])}')
    elif k == "const":
        p.extend(['"d":"const"', f'"name":{json_str(d["name"])}'])
        if d.get("type") is not None:
            p.append(f'"type":{_enc_type(d["type"])}')
        p.append(f'"expr":{_enc_expr(d["expr"])}')
    elif k == "func":
        ps = [
            f'{{"name":{json_str(fp["name"])},"type":{_enc_type(fp["type"])}}}'
            for fp in d["params"]
        ]
        p.extend(['"d":"func"', f'"name":{json_str(d["name"])}', f'"params":[{",".join(ps)}]'])
        if d.get("ret") is not None:
            p.append(f'"ret":{_enc_type(d["ret"])}')
        p.append(f'"body":{_enc_expr(d["body"])}')
    elif k == "output":
        p.extend(
            [
                '"d":"output"',
                f'"name":{json_str(d["name"])}',
                f'"type":{_enc_type(d["type"])}',
                f'"expr":{_enc_expr(d["expr"])}',
            ]
        )
    elif k == "input":
        p.extend(['"d":"input"', f'"name":{json_str(d["name"])}', f'"type":{_enc_type(d["type"])}'])
        if d.get("fallback") is not None:
            p.append(f'"fallback":{_enc_expr(d["fallback"])}')
    elif k == "diagnostic":
        ps = [
            f'{{"name":{json_str(dp["name"])},"type":{_enc_type(dp["type"])}}}'
            for dp in d["params"]
        ]
        p.extend(
            [
                '"d":"diagnostic"',
                f'"name":{json_str(d["name"])}',
                f'"params":[{",".join(ps)}]',
                f'"severity":{json_str(d["severity"])}',
                f'"template":{_enc_template(d["template"])}',
            ]
        )
    elif k == "dimension":
        p.extend(['"d":"dimension"', f'"name":{json_str(d["name"])}'])
        if d.get("terms") is not None:
            ts = [f'{{"name":{json_str(tm["name"])},"exp":{int(tm["exp"])}}}' for tm in d["terms"]]
            p.append(f'"terms":[{",".join(ts)}]')
    elif k == "unit":
        p.extend(['"d":"unit"', f'"name":{json_str(d["name"])}'])
        if d.get("dim") is not None:
            p.append(f'"dim":{json_str(d["dim"])}')
        if d.get("factor") is not None:
            p.append(f'"factor":{_enc_expr(d["factor"])}')
        if d.get("base") is not None:
            p.append(f'"base":{json_str(d["base"])}')
    elif k == "import":
        p.extend(['"d":"import"', f'"from":{json_str(d["from"])}'])
        if d.get("names") is not None:
            p.append(f'"names":{_enc_import_items(d["names"])}')
        if d.get("ns") is not None:
            p.append(f'"ns":{json_str(d["ns"])}')
    elif k == "re_export":
        p.extend(
            [
                '"d":"re_export"',
                f'"from":{json_str(d["from"])}',
                f'"names":{_enc_import_items(d["names"])}',
            ]
        )
    else:
        raise ValueError(f"unsupported decl kind in serializer: {k!r}")

    if d.get("exported"):
        p.append('"exported":true')
    if d.get("annotations"):
        p.append(f'"annotations":{_enc_anns(d["annotations"])}')
    if d.get("origin") is not None:
        p.append(f'"origin":{_enc_origin(d["origin"])}')
    return "{" + ",".join(p) + "}"


def _enc_envelope_raw(envelope: dict[str, Any]) -> str:
    mods: list[str] = []
    for m in envelope["modules"]:
        mp = [
            f'"id":{json_str(m["id"])}',
            f'"declarations":[{",".join(_enc_decl(d) for d in m["declarations"])}]',
        ]
        if m.get("origin") is not None:
            mp.append(f'"origin":{_enc_origin(m["origin"])}')
        mods.append("{" + ",".join(mp) + "}")
    exts = "[" + ",".join(json_str(x) for x in envelope.get("extensions") or []) + "]"
    return (
        f'{{"ir_version":{json_str(envelope["ir_version"])},"entry":{json_str(envelope["entry"])},'
        f'"modules":[{",".join(mods)}],"extensions":{exts}}}'
    )


def validate_ir_envelope(envelope: Any, fallback_file: str = "<ir>") -> list[dict[str, Any]]:
    """Validate an in-memory ``IrEnvelope``, returning ``E1001``/``E1002`` diagnostics."""
    dec = _IrDecoder(fallback_file)
    dec.read_envelope(envelope)
    return dec.diags


def parse_ir(json_text: str, file: str = "<ir>") -> dict[str, Any]:
    """Parse and validate ``decl-ir/v1`` wire JSON losslessly, failing closed on invalid input."""
    try:
        raw = parse_json_lossless(json_text)
    except Exception as err:
        return {
            "ok": False,
            "envelope": None,
            "diagnostics": [
                make_core_diagnostic(file, "error", f"invalid IR JSON: {err}", "$", code="E1001")
            ],
        }
    dec = _IrDecoder(file)
    envelope = dec.read_envelope(_to_plain_json_obj(raw))
    if dec.diags or envelope is None:
        return {
            "ok": False,
            "envelope": None,
            "diagnostics": dec.diags
            if dec.diags
            else [make_core_diagnostic(file, "error", "invalid IR envelope", "$", code="E1001")],
        }
    return {"ok": True, "envelope": envelope, "diagnostics": []}


def serialize_ir(envelope: dict[str, Any]) -> str:
    """Validate and serialize ``envelope`` into canonical single-line ``decl-ir/v1`` UTF-8 JSON."""
    diags = validate_ir_envelope(envelope)
    if diags:
        raise ValueError(diags[0]["message"])
    return _enc_envelope_raw(envelope)


# ---------------- frontend bridges (.decl -> IrEnvelope) ----------------


def source_to_ir(source: str, module_id: str = "<source>") -> dict[str, Any]:
    """Parse ``.decl`` source text, run surface checks (``E4052``), and lower to ``IrEnvelope``."""
    from .parse import parse_source

    pr = parse_source(source)
    if pr["errors"]:
        e = pr["errors"][0]
        return {
            "ok": False,
            "envelope": None,
            "diagnostics": [
                make_core_diagnostic(
                    module_id,
                    "error",
                    f"{module_id}: {len(pr['errors'])} parse error(s)",
                    "",
                    code="E2001",
                    location={
                        "file": module_id,
                        "line": int(e["row"]) + 1,
                        "col": int(e["col"]) + 1,
                    },
                )
            ],
        }
    surf = sort_diags(check_surface(pr["decls"]))
    if surf:
        return {
            "ok": False,
            "envelope": None,
            "diagnostics": [diag_to_core_diagnostic(module_id, d) for d in surf],
        }
    mod_ir = ast_to_ir_module(module_id, pr["decls"], module_id)
    return {
        "ok": True,
        "envelope": {
            "ir_version": IR_VERSION,
            "entry": module_id,
            "modules": [mod_ir],
            "extensions": [],
        },
        "diagnostics": [],
    }


def _relative_posix(base_dir: str, target_path: str) -> str:
    rel = os.path.relpath(target_path, base_dir).replace(os.sep, "/")
    return os.path.basename(target_path) if rel in ("", ".") else rel


def universe_to_ir(
    entry_path: str,
    resolve_package: Callable[[str, str], Any] | None = None,
) -> dict[str, Any]:
    """Load a file-backed ``.decl`` universe and its imports/packages into a self-contained IR."""
    entry_abs = os.path.normpath(os.path.abspath(entry_path))
    pkg = open_package_universe(entry_abs) if resolve_package is None else None
    if pkg is not None:
        pre = pkg["diags"] + verify_lock(pkg)
        if any(d.get("severity") == "error" for d in pre):
            return {
                "ok": False,
                "envelope": None,
                "diagnostics": [diag_to_core_diagnostic(entry_path, d) for d in sort_diags(pre)],
            }
    resolver = (
        resolve_package if resolve_package is not None else (pkg["resolver"] if pkg else None)
    )
    loaded = load_modules(entry_abs, None, resolver)
    entry_mod = loaded.get("entry")
    if entry_mod is None or loaded["diags"]:
        return {
            "ok": False,
            "envelope": None,
            "diagnostics": [
                diag_to_core_diagnostic(entry_path, d) for d in sort_diags(loaded["diags"])
            ],
        }

    base_dir = (
        os.path.normpath(pkg["root_dir"])
        if pkg is not None
        else (os.path.dirname(entry_abs) or ".")
    )
    path_to_id: dict[str, str] = {}
    used_ids: set[str] = set()
    for m in loaded["modules"]:
        norm_m = os.path.normpath(m.path)
        rel = _relative_posix(base_dir, norm_m)
        while rel in used_ids:
            rel = f"{rel}#{len(used_ids)}"
        used_ids.add(rel)
        path_to_id[norm_m] = rel

    surf_diags: list[dict[str, Any]] = []
    for m in loaded["modules"]:
        mid = path_to_id[os.path.normpath(m.path)]
        for d in check_surface(m.decls):
            surf_diags.append(diag_to_core_diagnostic(mid, d))
    if surf_diags:
        return {"ok": False, "envelope": None, "diagnostics": surf_diags}

    ir_modules: list[dict[str, Any]] = []
    for m in loaded["modules"]:
        norm_m = os.path.normpath(m.path)
        mid = path_to_id[norm_m]
        rewrites: dict[str, str] = {}
        from_dir = os.path.dirname(norm_m) or "."
        for decl in m.decls:
            if decl["d"] not in ("import", "re_export"):
                continue
            spec = decl["from"]
            if spec.startswith("./") or spec.startswith("../"):
                target: str | None = os.path.normpath(os.path.join(from_dir, spec))
            elif resolver is not None:
                res = resolver(spec, from_dir)
                target = os.path.normpath(res) if isinstance(res, str) else None
            else:
                target = None
            if target is not None and target in path_to_id:
                rewrites[spec] = path_to_id[target]
        ir_modules.append(ast_to_ir_module(mid, m.decls, mid, rewrites))

    entry_id = path_to_id[os.path.normpath(entry_mod.path)]
    return {
        "ok": True,
        "envelope": {
            "ir_version": IR_VERSION,
            "entry": entry_id,
            "modules": ir_modules,
            "extensions": [],
        },
        "diagnostics": [],
    }
