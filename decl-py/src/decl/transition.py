"""Stage 3 portable state-transition contract compiler, verifier, simulator,
merge checker, and host adapters (``transition-ir/v1``).

Mirrors ``decl-ts/src/transition.ts`` and ``decl-rs/src/transition.rs`` 1:1 on
wire format, diagnostics, phase ordering, canonical SHA-256 hashing, structural
diffs, views, incremental invariant evaluation, trace verification, and 3-way
merge conflict handling, while remaining completely isolated from ``decl.parse``
and ``decl._tree_sitter``.
"""

from __future__ import annotations

import dataclasses
import functools
import hashlib
import inspect
import math
from collections.abc import Callable, Mapping, Sequence
from typing import Any, Literal, cast

from .core_model import (
    CompiledModel,
    compile_model,
    core_input_value,
    core_value_to_json,
    cv,
    json_to_core_value,
    normalize_path_segments,
)
from .ir import (
    IR_VERSION,
    _as_dict,
    _enc_anns,
    _enc_decl,
    _enc_origin,
    _enc_scalar,
    _enc_type,
    _IrDecoder,
    canonical_float,
    parse_json_lossless,
    serialize_ir,
    validate_ir_envelope,
)
from .schema import (
    UNSET,
    Assert,
    AssertRule,
    DiagnosticDef,
    Expr,
    QuantityValue,
    RefPath,
    SchemaError,
    SchemaType,
    When,
    WhenRule,
    _build_schema_ir_bundle,
    _host_to_core_value,
    _instantiate_target,
    schema_from_type,
    to_ir_expr,
)
from .semantics import (
    JObj,
    Key,
    cmp_path,
    dot_spellable,
    is_bool,
    is_float,
    is_int,
    is_str,
    js_num_str,
    json_str,
    path_str,
    seg_text,
)

TRANSITION_IR_VERSION = "1.0"

_JS_MAX_SAFE_INT = 9_007_199_254_740_991
_JS_MIN_SAFE_INT = -9_007_199_254_740_991
_MAX_CACHE_ENTRIES = 4096

_PHASE_ORDER: dict[str, int] = {
    "ir": 0,
    "compile": 1,
    "before_state": 2,
    "event": 3,
    "precondition": 4,
    "compute": 5,
    "after_state": 6,
    "identity": 7,
    "frame": 8,
    "entity_invariant": 9,
    "postcondition": 10,
    "state_invariant": 11,
}

_SEVERITY_ORDER: dict[str, int] = {"error": 0, "warn": 1, "info": 2}
_VALID_DIRECTIONS = frozenset(
    {"non_decreasing", "strictly_increasing", "non_increasing", "strictly_decreasing"}
)
_VALID_FRAME_POLICIES = frozenset({"preserve_unmentioned", "allow_all"})
_VALID_MERGE_POLICIES = frozenset(
    {"disjoint_entity_merge", "optimistic_serialize", "custom_domain_resolver"}
)
_PRIMITIVE_TYPE_NAMES = frozenset({"string", "int", "uint", "float", "bool", "null"})


# ---------------- Errors, Issues & Deterministic Sorting ----------------


class TransitionError(Exception):
    """Exception raised by fail-closed builders, adapters, or compilers on Stage 3 errors."""

    def __init__(self, issues: Sequence[dict[str, Any]]) -> None:
        sorted_iss = _sort_transition_issues(issues)
        self.issues: list[dict[str, Any]] = sorted_iss
        primary = next((i for i in sorted_iss if i.get("severity") == "error"), None)
        if primary is None and sorted_iss:
            primary = sorted_iss[0]
        msg = (
            f"[{primary['phase']}] {primary['path']}: {primary['message']}"
            if primary is not None
            else "transition error"
        )
        super().__init__(msg)


def _make_issue(
    phase: str,
    severity: str,
    message: str,
    path: str,
    decl_path: str = "$",
    *,
    code: str | None = None,
    issue_id: str | None = None,
    before_path: str | None = None,
    after_path: str | None = None,
    event_path: str | None = None,
    entity: dict[str, str] | None = None,
) -> dict[str, Any]:
    out: dict[str, Any] = {"phase": phase}
    if code is not None:
        out["code"] = code
    if issue_id is not None:
        out["id"] = issue_id
    out["severity"] = severity
    out["message"] = message
    out["path"] = path
    out["decl_path"] = decl_path or "$"
    if before_path is not None:
        out["before_path"] = before_path
    if after_path is not None:
        out["after_path"] = after_path
    if event_path is not None:
        out["event_path"] = event_path
    if entity is not None:
        out["entity"] = {"type": entity["type"], "key": entity["key"]}
    return out


def _parse_issue_segs(raw: str) -> list[Any]:
    if not raw or raw == "$":
        return ["$"]
    if raw.startswith("$"):
        root = "$"
        rest = raw[1:]
    elif raw in ("before", "after", "event", "merged", "left", "right", "base"):
        return [raw]
    elif raw.startswith(("before.", "before[")):
        root = "before"
        rest = raw[len("before") :]
    elif raw.startswith(("after.", "after[")):
        root = "after"
        rest = raw[len("after") :]
    elif raw.startswith(("event.", "event[")):
        root = "event"
        rest = raw[len("event") :]
    elif raw.startswith(("merged.", "merged[")):
        root = "merged"
        rest = raw[len("merged") :]
    else:
        return [raw]
    try:
        segs = normalize_path_segments("$" + rest)
        return [root, *segs]
    except Exception:
        return [raw]


def _cmp_issues(a: Mapping[str, Any], b: Mapping[str, Any]) -> int:
    pa = _PHASE_ORDER.get(str(a.get("phase", "")), 99)
    pb = _PHASE_ORDER.get(str(b.get("phase", "")), 99)
    if pa != pb:
        return -1 if pa < pb else 1
    pcmp = cmp_path(
        _parse_issue_segs(str(a.get("path", ""))), _parse_issue_segs(str(b.get("path", "")))
    )
    if pcmp != 0:
        return pcmp
    ida = str(a.get("id") or "")
    idb = str(b.get("id") or "")
    if ida != idb:
        return -1 if ida < idb else 1
    ma = str(a.get("message", ""))
    mb = str(b.get("message", ""))
    if ma != mb:
        return -1 if ma < mb else 1
    return 0


_ISSUE_SORT_KEY = functools.cmp_to_key(_cmp_issues)


def _issue_dedup_key(i: Mapping[str, Any]) -> str:
    ent = i.get("entity")
    ek = f"{ent.get('type')}:{ent.get('key')}" if isinstance(ent, Mapping) else ""
    return "\0".join(
        [
            str(i.get("phase", "")),
            str(i.get("code") or ""),
            str(i.get("id") or ""),
            str(i.get("severity", "")),
            str(i.get("path", "")),
            str(i.get("decl_path", "")),
            str(i.get("before_path") or ""),
            str(i.get("after_path") or ""),
            str(i.get("event_path") or ""),
            ek,
            str(i.get("message", "")),
        ]
    )


def _sort_transition_issues(issues: Sequence[Mapping[str, Any]]) -> list[dict[str, Any]]:
    seen: set[str] = set()
    deduped: list[dict[str, Any]] = []
    for iss in issues:
        k = _issue_dedup_key(iss)
        if k not in seen:
            seen.add(k)
            deduped.append(dict(iss))
    deduped.sort(key=_ISSUE_SORT_KEY)
    return deduped


def _has_error_issues(issues: Sequence[Mapping[str, Any]]) -> bool:
    return any(i.get("severity") == "error" for i in issues)


def _slice_issues(
    issues: Sequence[Mapping[str, Any]],
) -> dict[str, list[dict[str, Any]]]:
    sorted_iss = _sort_transition_issues(issues)
    errors = [i for i in sorted_iss if i.get("severity") == "error"]
    warnings = [i for i in sorted_iss if i.get("severity") == "warn"]
    infos = [i for i in sorted_iss if i.get("severity") == "info"]
    return {"issues": sorted_iss, "errors": errors, "warnings": warnings, "infos": infos}


def _format_path_member(base: str, field: str) -> str:
    if dot_spellable(field):
        return f"{base}.{field}"
    return f"{base}[{json_str(field)}]"


def _scope_path_from_decl_path(scope: str | None, decl_path: str) -> str:
    if not decl_path or decl_path == "$":
        return scope if scope else "$"
    if not scope:
        return decl_path if decl_path.startswith("$") else f"$.{decl_path}"
    if decl_path.startswith("$."):
        return f"{scope}.{decl_path[2:]}"
    if decl_path.startswith("$["):
        return f"{scope}{decl_path[1:]}"
    return f"{scope}.{decl_path}"


def _normalize_model_decl_path(raw: str, strip_root: str | None) -> str:
    if not raw or raw == "$":
        return "$"
    if strip_root and (
        raw == strip_root or raw.startswith(f"{strip_root}.") or raw.startswith(f"{strip_root}[")
    ):
        rest = raw[len(strip_root) :]
        return "$" + rest if rest else "$"
    if strip_root:
        pref = f"$.{strip_root}"
        if raw == pref or raw.startswith(f"{pref}.") or raw.startswith(f"{pref}["):
            rest = raw[len(pref) :]
            return "$" + rest if rest else "$"
    if raw.startswith("$"):
        return raw
    return f"$.{raw}" if dot_spellable(raw) else f"$[{json_str(raw)}]"


def _normalize_assert_diag_id(
    diag: Mapping[str, Any], scope_prefix: str, diag_names: set[str]
) -> str | None:
    raw_id = diag.get("id")
    if not isinstance(raw_id, str) or not raw_id:
        return None
    colon_idx = raw_id.find(":")
    raw_after = raw_id[colon_idx + 1 :] if colon_idx >= 0 else raw_id
    if raw_after in diag_names:
        return raw_after
    dot_idx = raw_after.find(".")
    assert_part = raw_after[dot_idx + 1 :] if dot_idx >= 0 else raw_after
    return f"{scope_prefix}.{assert_part}"


def _core_diag_to_phase_issue(
    d: Mapping[str, Any],
    phase: str,
    strip_root: str | None,
    scope: str | None,
    id_override: str | None = None,
    entity: dict[str, str] | None = None,
) -> dict[str, Any]:
    decl_path = _normalize_model_decl_path(str(d.get("path", "")), strip_root)
    path = _scope_path_from_decl_path(scope, decl_path)
    return _make_issue(
        phase,
        str(d.get("severity", "error")),
        str(d.get("message", "")),
        path,
        decl_path,
        code=d.get("code"),
        issue_id=id_override if id_override is not None else d.get("id"),
        before_path=decl_path if scope == "before" else None,
        after_path=decl_path if scope == "after" else None,
        event_path=decl_path if scope == "event" else None,
        entity=entity,
    )


def _schema_issue_to_transition_issue(
    si: Mapping[str, Any],
    phase: str,
) -> dict[str, Any]:
    decl_path = str(si.get("decl_path") or "")
    if not decl_path:
        segs = si.get("path") or ()
        decl_path = path_str(["$", *[Key(s) if isinstance(s, str) else s for s in segs]])
    scope = "before" if phase == "before_state" else ("event" if phase == "event" else "after")
    return _make_issue(
        phase,
        str(si.get("severity", "error")),
        str(si.get("message", "")),
        _scope_path_from_decl_path(scope, decl_path),
        decl_path,
        code=si.get("code") or "E5008",
        issue_id=si.get("id"),
        before_path=decl_path if scope == "before" else None,
        after_path=decl_path if scope == "after" else None,
        event_path=decl_path if scope == "event" else None,
    )


# ---------------- Canonical JSON & State Hashing ----------------


def _canonical_core_value_to_json(val: Mapping[str, Any]) -> str:
    k = val["k"]
    if k == "null":
        return "null"
    if k == "bool":
        return "true" if val["v"] else "false"
    if k == "int":
        return str(int(val["v"]))
    if k == "float":
        f = float(val["v"])
        if not math.isfinite(f):
            raise ValueError("non-finite float cannot be hashed")
        return canonical_float(0.0 if f == 0.0 else f)
    if k == "string":
        return json_str(str(val["v"]))
    if k == "array":
        return "[" + ",".join(_canonical_core_value_to_json(it) for it in val["items"]) + "]"
    if k == "object":
        sorted_entries = sorted(val["entries"], key=lambda kv: str(kv[0]))
        parts = [
            f"{json_str(str(ek))}:{_canonical_core_value_to_json(ev)}" for ek, ev in sorted_entries
        ]
        return "{" + ",".join(parts) + "}"
    raise ValueError(f"unsupported CoreValue kind in canonical json: {k!r}")


def _sha256_hex(text: str) -> str:
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def _core_equal(a: Mapping[str, Any], b: Mapping[str, Any]) -> bool:
    ak = a["k"]
    if ak != b["k"]:
        return False
    if ak == "null":
        return True
    if ak in ("bool", "int", "string"):
        return bool(a["v"] == b["v"])
    if ak == "float":
        fa = 0.0 if float(a["v"]) == 0.0 else float(a["v"])
        fb = 0.0 if float(b["v"]) == 0.0 else float(b["v"])
        return fa == fb
    if ak == "array":
        ia, ib = a["items"], b["items"]
        return len(ia) == len(ib) and all(_core_equal(x, y) for x, y in zip(ia, ib, strict=False))
    if ak == "object":
        ea = sorted(a["entries"], key=lambda kv: str(kv[0]))
        eb = sorted(b["entries"], key=lambda kv: str(kv[0]))
        return len(ea) == len(eb) and all(
            str(ka) == str(kb) and _core_equal(va, vb)
            for (ka, va), (kb, vb) in zip(ea, eb, strict=False)
        )
    return False


def _core_scalar_text(val: Mapping[str, Any]) -> str | None:
    k = val["k"]
    if k == "string":
        return str(val["v"])
    if k == "int":
        return str(int(val["v"]))
    if k == "bool":
        return "true" if val["v"] else "false"
    if k == "float":
        f = float(val["v"])
        return js_num_str(0.0 if f == 0.0 else f) if math.isfinite(f) else None
    return None


def _raw_to_core_value(raw: Any) -> dict[str, Any]:
    if raw is None:
        return cv.null()
    if is_bool(raw):
        return cv.bool(raw)
    if is_int(raw):
        return cv.int(int(raw))
    if is_float(raw):
        return cv.float(0.0 if raw == 0.0 else float(raw))
    if isinstance(raw, str):
        return cv.str(str(raw))
    if isinstance(raw, JObj):
        return cv.obj([(k, _raw_to_core_value(v)) for k, v in raw.entries])
    if isinstance(raw, list):
        return cv.arr([_raw_to_core_value(x) for x in raw])
    if isinstance(raw, Mapping):
        return cv.obj([(str(k), _raw_to_core_value(v)) for k, v in raw.items()])
    raise TypeError(f"unsupported raw JSON AST value: {raw!r}")


# ---------------- Wire Serialization (`transition-ir/v1`) ----------------


def _enc_str_list(xs: Sequence[str]) -> str:
    return "[" + ",".join(json_str(x) for x in xs) + "]"


def _enc_identity(spec: Mapping[str, Any]) -> str:
    parts = [
        f'"type":{json_str(spec["type"])}',
        f'"key":{_enc_str_list(spec["key"])}',
        f'"scope":{json_str(spec["scope"])}',
    ]
    if spec.get("separator") is not None:
        parts.append(f'"separator":{json_str(spec["separator"])}')
    return "{" + ",".join(parts) + "}"


def _enc_tr_template(parts: Sequence[Mapping[str, Any]]) -> str:
    items = [
        f'{{"k":"text","v":{json_str(p["v"])}}}'
        if p["k"] == "text"
        else f'{{"k":"expr","expr":{_enc_tr_expr(p["expr"])}}}'
        for p in parts
    ]
    return "[" + ",".join(items) + "]"


def _enc_tr_tail(t: Mapping[str, Any]) -> str:
    if t["t"] == "inline":
        return (
            f'{{"t":"inline","severity":{json_str(t["severity"])},'
            f'"template":{_enc_tr_template(t["template"])}}}'
        )
    return (
        f'{{"t":"ref","name":{json_str(t["name"])},'
        f'"args":[{",".join(_enc_tr_expr(a) for a in t["args"])}]}}'
    )


def _enc_tr_clauses(cs: Sequence[Mapping[str, Any]]) -> str:
    items = [
        f'{{"v":{json_str(c["v"])},"iter":{_enc_tr_expr(c["iter"])},'
        f'"filters":[{",".join(_enc_tr_expr(f) for f in c["filters"])}]}}'
        for c in cs
    ]
    return "[" + ",".join(items) + "]"


def _enc_tr_expr(x: Mapping[str, Any]) -> str:
    k = x["e"]
    if k == "lit":
        return f'{{"e":"lit","value":{_enc_scalar(x["value"])}}}'
    if k == "quantity":
        return f'{{"e":"quantity","num":{json_str(x["num"])},"unit":{json_str(x["unit"])}}}'
    if k == "template":
        return f'{{"e":"template","parts":{_enc_tr_template(x["parts"])}}}'
    if k in ("name", "ctx"):
        return f'{{"e":{json_str(k)},"name":{json_str(x["name"])}}}'
    if k == "referrers":
        return f'{{"e":"referrers","type":{json_str(x["type"])},"member":{json_str(x["member"])}}}'
    if k == "obj":
        entries = [
            f'{{"kind":"spread","expr":{_enc_tr_expr(en["expr"])}}}'
            if en["kind"] == "spread"
            else f'{{"kind":"kv","key":{json_str(en["key"])},"val":{_enc_tr_expr(en["val"])}}}'
            for en in x["entries"]
        ]
        return '{"e":"obj","entries":[' + ",".join(entries) + "]}"
    if k == "arr":
        items = [
            f'{{"spread":{"true" if it["spread"] else "false"},"expr":{_enc_tr_expr(it["expr"])}}}'
            for it in x["items"]
        ]
        return '{"e":"arr","items":[' + ",".join(items) + "]}"
    if k == "comp":
        return (
            f'{{"e":"comp","head":{_enc_tr_expr(x["head"])},'
            f'"clauses":{_enc_tr_clauses(x["clauses"])}}}'
        )
    if k == "mapcomp":
        return (
            f'{{"e":"mapcomp","key":{_enc_tr_expr(x["key"])},"val":{_enc_tr_expr(x["val"])},'
            f'"clauses":{_enc_tr_clauses(x["clauses"])}}}'
        )
    if k == "bin":
        return (
            f'{{"e":"bin","op":{json_str(x["op"])},'
            f'"l":{_enc_tr_expr(x["l"])},"r":{_enc_tr_expr(x["r"])}}}'
        )
    if k == "un":
        return f'{{"e":"un","op":{json_str(x["op"])},"x":{_enc_tr_expr(x["x"])}}}'
    if k == "if":
        return (
            f'{{"e":"if","c":{_enc_tr_expr(x["c"])},'
            f'"t":{_enc_tr_expr(x["t"])},"f":{_enc_tr_expr(x["f"])}}}'
        )
    if k == "lambda":
        params = ",".join(json_str(p) for p in x["params"])
        return f'{{"e":"lambda","params":[{params}],"body":{_enc_tr_expr(x["body"])}}}'
    if k == "call":
        args = ",".join(_enc_tr_expr(a) for a in x["args"])
        return f'{{"e":"call","fn":{_enc_tr_expr(x["fn"])},"args":[{args}]}}'
    if k == "member":
        p = ['"e":"member"', f'"x":{_enc_tr_expr(x["x"])}', f'"name":{json_str(x["name"])}']
        if x.get("safe") is not None:
            p.append('"safe":true' if x["safe"] else '"safe":false')
        return "{" + ",".join(p) + "}"
    if k == "index":
        return f'{{"e":"index","x":{_enc_tr_expr(x["x"])},"i":{_enc_tr_expr(x["i"])}}}'
    if k == "with":
        return f'{{"e":"with","base":{_enc_tr_expr(x["base"])},"patch":{_enc_tr_expr(x["patch"])}}}'
    if k == "pattern":
        return f'{{"e":"pattern","re":{json_str(x["re"])}}}'
    if k == "match":
        arms: list[str] = []
        for a in x["arms"]:
            ap = [f'"v":{json_str(a["v"])}']
            if a.get("type") is not None:
                ap.append(f'"type":{_enc_type(a["type"])}')
            ap.append(f'"body":{_enc_tr_expr(a["body"])}')
            arms.append("{" + ",".join(ap) + "}")
        return f'{{"e":"match","subject":{_enc_tr_expr(x["subject"])},"arms":[{",".join(arms)}]}}'
    raise ValueError(f"unsupported expr kind in transition serializer: {k!r}")


def _enc_tr_member(m: Mapping[str, Any]) -> str:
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
                f'"expr":{_enc_tr_expr(m["expr"])}',
            ]
        )
    elif k in ("derived", "hidden"):
        p.extend([f'"m":{json_str(k)}', f'"name":{json_str(m["name"])}'])
        if m.get("type") is not None:
            p.append(f'"type":{_enc_type(m["type"])}')
        p.append(f'"expr":{_enc_tr_expr(m["expr"])}')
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
            ['"m":"assert"', f'"name":{json_str(m["name"])}', f'"cond":{_enc_tr_expr(m["cond"])}']
        )
        if m.get("tail") is not None:
            p.append(f'"tail":{_enc_tr_tail(m["tail"])}')
    elif k == "when":
        p.extend(
            [
                '"m":"when"',
                f'"cond":{_enc_tr_expr(m["cond"])}',
                f'"body":[{",".join(_enc_tr_member(b) for b in m["body"])}]',
            ]
        )
    else:
        raise ValueError(f"unsupported member kind in transition serializer: {k!r}")
    if m.get("annotations"):
        p.append(f'"annotations":{_enc_anns(m["annotations"])}')
    if m.get("origin") is not None:
        p.append(f'"origin":{_enc_origin(m["origin"])}')
    return "{" + ",".join(p) + "}"


def _enc_entity_invariant(inv: Mapping[str, Any]) -> str:
    kind = inv["kind"]
    parts = [
        f'"kind":{json_str(kind)}',
        f'"name":{json_str(inv["name"])}',
        f'"type":{json_str(inv["type"])}',
    ]
    if kind == "immutable":
        parts.append(f'"fields":{_enc_str_list(inv["fields"])}')
    elif kind == "monotonic":
        parts.append(f'"field":{json_str(inv["field"])}')
        parts.append(f'"direction":{json_str(inv["direction"])}')
    else:
        parts.append(f'"cond":{_enc_tr_expr(inv["cond"])}')
    if inv.get("severity") is not None:
        parts.append(f'"severity":{json_str(inv["severity"])}')
    if inv.get("tail") is not None:
        parts.append(f'"tail":{_enc_tr_tail(inv["tail"])}')
    return "{" + ",".join(parts) + "}"


def _enc_mutable_entity_frame(m: Mapping[str, Any]) -> str:
    parts = [f'"type":{json_str(m["type"])}']
    if m.get("keys_expr") is not None:
        parts.append(f'"keys_expr":{_enc_tr_expr(m["keys_expr"])}')
    if m.get("fields") is not None:
        parts.append(f'"fields":{_enc_str_list(m["fields"])}')
    return "{" + ",".join(parts) + "}"


def _enc_frame(frame: Mapping[str, Any]) -> str:
    parts = [f'"default":{json_str(frame["default"])}']
    if frame.get("mutable_entities") is not None:
        muts = ",".join(_enc_mutable_entity_frame(m) for m in frame["mutable_entities"])
        parts.append(f'"mutable_entities":[{muts}]')
    if frame.get("allow_add") is not None:
        parts.append(f'"allow_add":{_enc_str_list(frame["allow_add"])}')
    if frame.get("forbid_add") is not None:
        parts.append(f'"forbid_add":{_enc_str_list(frame["forbid_add"])}')
    if frame.get("allow_remove") is not None:
        parts.append(f'"allow_remove":{_enc_str_list(frame["allow_remove"])}')
    if frame.get("forbid_remove") is not None:
        parts.append(f'"forbid_remove":{_enc_str_list(frame["forbid_remove"])}')
    return "{" + ",".join(parts) + "}"


def _enc_transition_rule(tr: Mapping[str, Any]) -> str:
    pre = ",".join(_enc_tr_member(m) for m in tr["preconditions"])
    post = ",".join(_enc_tr_member(m) for m in tr["postconditions"])
    parts = [
        f'"name":{json_str(tr["name"])}',
        f'"kind":{json_str(tr["kind"])}',
    ]
    if tr.get("tag_field") is not None:
        parts.append(f'"tag_field":{json_str(tr["tag_field"])}')
    if tr.get("tag_value") is not None:
        parts.append(f'"tag_value":{_enc_scalar(tr["tag_value"])}')
    if tr.get("event_type") is not None:
        parts.append(f'"event_type":{_enc_type(tr["event_type"])}')
    parts.append(f'"preconditions":[{pre}]')
    if tr.get("compute") is not None:
        parts.append(f'"compute":{_enc_tr_expr(tr["compute"])}')
    if tr.get("frame") is not None:
        parts.append(f'"frame":{_enc_frame(tr["frame"])}')
    parts.append(f'"postconditions":[{post}]')
    return "{" + ",".join(parts) + "}"


def _enc_tr_diag_decl(d: Mapping[str, Any]) -> str:
    if d.get("d") != "diagnostic":
        return _enc_decl(dict(d))
    params = ",".join(
        f'{{"name":{json_str(p["name"])},"type":{_enc_type(p["type"])}}}' for p in d["params"]
    )
    parts = [
        '"d":"diagnostic"',
        f'"name":{json_str(d["name"])}',
        f'"params":[{params}]',
        f'"severity":{json_str(d["severity"])}',
        f'"template":{_enc_tr_template(d["template"])}',
    ]
    if d.get("exported") is not None:
        parts.append('"exported":true' if d["exported"] else '"exported":false')
    return "{" + ",".join(parts) + "}"


def serialize_transition_ir(envelope: Mapping[str, Any]) -> str:
    """Validate and serialize a ``TransitionIrEnvelope`` into single-line UTF-8 wire JSON."""
    sm = serialize_ir(envelope["state_model"])
    em = serialize_ir(envelope["event_model"]) if envelope.get("event_model") is not None else None
    parts = [
        f'"transition_ir_version":{json_str(envelope["transition_ir_version"])}',
        f'"name":{json_str(envelope["name"])}',
        f'"state_model":{sm}',
        f'"state_type":{json_str(envelope["state_type"])}',
    ]
    if em is not None:
        parts.append(f'"event_model":{em}')
    ids = ",".join(_enc_identity(i) for i in envelope["identities"])
    einvs = ",".join(_enc_entity_invariant(e) for e in envelope["entity_invariants"])
    sinvs = ",".join(_enc_tr_member(m) for m in envelope["state_invariants"])
    trs = ",".join(_enc_transition_rule(t) for t in envelope["transitions"])
    diags = ",".join(_enc_tr_diag_decl(d) for d in envelope["diagnostics"])
    parts.append(f'"identities":[{ids}]')
    parts.append(f'"entity_invariants":[{einvs}]')
    parts.append(f'"state_invariants":[{sinvs}]')
    parts.append(f'"transitions":[{trs}]')
    parts.append(f'"diagnostics":[{diags}]')
    parts.append(f'"extensions":{_enc_str_list(envelope["extensions"])}')
    return "{" + ",".join(parts) + "}"


serializeTransitionIr = serialize_transition_ir


# ---------------- Wire Decoding & Validation (E1001-E1003) ----------------


def _raw_preview(v: Any) -> str:
    if v is None:
        return "null"
    if is_bool(v):
        return "true" if v else "false"
    if is_int(v):
        return str(int(v))
    if is_float(v):
        return js_num_str(0.0 if v == 0.0 else float(v))
    if isinstance(v, str):
        return json_str(v)
    if isinstance(v, JObj):
        return "{" + ",".join(f"{json_str(k)}:{_raw_preview(vv)}" for k, vv in v.entries) + "}"
    if isinstance(v, list):
        return "[" + ",".join(_raw_preview(x) for x in v) + "]"
    return "null"


def _is_non_empty_str(v: Any) -> bool:
    return isinstance(v, str) and len(v) > 0


def _decode_nested_ir_model(
    raw: Any,
    field_path: str,
    allowed_ext: set[str],
    issues: list[dict[str, Any]],
) -> dict[str, Any] | None:
    m = _as_dict(raw)
    if m is None:
        issues.append(
            _make_issue(
                "ir", "error", f"{field_path} must be an IrEnvelope", field_path, code="E1002"
            )
        )
        return None
    exts_raw = m.get("extensions")
    if isinstance(exts_raw, list):
        for ext_val in exts_raw:
            if isinstance(ext_val, str) and ext_val not in allowed_ext:
                issues.append(
                    _make_issue(
                        "ir",
                        "error",
                        f"{field_path}: unsupported IR extension '{ext_val}'",
                        field_path,
                        code="E1003",
                    )
                )
    dec = _IrDecoder(field_path)
    env = dec.read_envelope(raw)
    for d in dec.diags:
        dcode = d.get("code")
        msg = str(d.get("message", ""))
        if dcode == "E1003" and any(f"'{a}'" in msg for a in allowed_ext):
            continue
        code = dcode if dcode in ("E1001", "E1003") else "E1002"
        issues.append(_make_issue("ir", "error", f"{field_path}: {msg}", field_path, code=code))
    if env is None:
        return None
    if allowed_ext:
        env["extensions"] = [e for e in (env.get("extensions") or []) if e not in allowed_ext]
    for d in validate_ir_envelope(env, field_path):
        dcode = d.get("code")
        code = dcode if dcode in ("E1001", "E1003") else "E1002"
        issues.append(
            _make_issue("ir", "error", f"{field_path}: {d['message']}", field_path, code=code)
        )
    return env


def _read_non_empty_str_list(
    raw: Any, path: str, label: str, issues: list[dict[str, Any]]
) -> list[str] | None:
    if not isinstance(raw, list) or not raw:
        issues.append(
            _make_issue("ir", "error", f"{path} must be a non-empty {label}", path, code="E1002")
        )
        return None
    out: list[str] = []
    for item in raw:
        if not _is_non_empty_str(item):
            issues.append(
                _make_issue(
                    "ir", "error", f"{path} must be a non-empty {label}", path, code="E1002"
                )
            )
            return None
        out.append(str(item))
    return out


def _read_optional_str_list(raw: Any, path: str, issues: list[dict[str, Any]]) -> list[str] | None:
    if raw is None:
        return None
    if not isinstance(raw, list):
        issues.append(
            _make_issue("ir", "error", f"{path} must be an array of strings", path, code="E1002")
        )
        return None
    out: list[str] = []
    for i, item in enumerate(raw):
        if not isinstance(item, str):
            issues.append(
                _make_issue(
                    "ir", "error", f"{path}[{i}] must be a string", f"{path}[{i}]", code="E1002"
                )
            )
            return None
        out.append(item)
    return out


class _TransitionIrDecoder(_IrDecoder):
    def read_expr(self, v: Any, path: str) -> dict[str, Any] | None:
        res = super().read_expr(v, path)
        if res is not None and res.get("e") == "member":
            m = _as_dict(v)
            if m is not None and m.get("safe") is False:
                res["safe"] = False
        return res


def _decode_and_validate_transition_value(
    raw: Any, allow_extensions: Sequence[str] = ()
) -> tuple[dict[str, Any] | None, list[dict[str, Any]]]:
    issues: list[dict[str, Any]] = []
    top = _as_dict(raw)
    if top is None:
        issues.append(
            _make_issue(
                "ir", "error", "transition IR envelope must be a JSON object", "$", code="E1001"
            )
        )
        return None, _sort_transition_issues(issues)

    ver = top.get("transition_ir_version")
    if ver != TRANSITION_IR_VERSION:
        preview = "undefined" if "transition_ir_version" not in top else _raw_preview(ver)
        issues.append(
            _make_issue(
                "ir",
                "error",
                f"unsupported or missing transition_ir_version: {preview}",
                "$.transition_ir_version",
                code="E1001",
            )
        )

    raw_name = top.get("name")
    name = str(raw_name) if _is_non_empty_str(raw_name) else ""
    if not name:
        issues.append(
            _make_issue(
                "ir", "error", "envelope.name must be a non-empty string", "$.name", code="E1002"
            )
        )

    raw_st = top.get("state_type")
    state_type = str(raw_st) if _is_non_empty_str(raw_st) else ""
    if not state_type:
        issues.append(
            _make_issue(
                "ir",
                "error",
                "envelope.state_type must be a non-empty string",
                "$.state_type",
                code="E1002",
            )
        )

    allowed_ext = set(allow_extensions)
    extensions: list[str] = []
    raw_exts = top.get("extensions")
    if not isinstance(raw_exts, list):
        issues.append(
            _make_issue("ir", "error", "extensions must be an array", "$.extensions", code="E1002")
        )
    else:
        for i, item in enumerate(raw_exts):
            if isinstance(item, str):
                if item not in allowed_ext:
                    issues.append(
                        _make_issue(
                            "ir",
                            "error",
                            f"unsupported transition IR extension '{item}'",
                            f"$.extensions[{i}]",
                            code="E1003",
                        )
                    )
                extensions.append(item)
            else:
                issues.append(
                    _make_issue(
                        "ir",
                        "error",
                        "extension entry must be a string",
                        f"$.extensions[{i}]",
                        code="E1002",
                    )
                )

    state_model = _decode_nested_ir_model(
        top.get("state_model"), "$.state_model", allowed_ext, issues
    )
    event_model: dict[str, Any] | None = None
    if top.get("event_model") is not None:
        event_model = _decode_nested_ir_model(
            top.get("event_model"), "$.event_model", allowed_ext, issues
        )

    dec = _TransitionIrDecoder("<transition>")
    diagnostics: list[dict[str, Any]] = []
    raw_diags = top.get("diagnostics")
    if not isinstance(raw_diags, list):
        issues.append(
            _make_issue(
                "ir", "error", "diagnostics must be an array", "$.diagnostics", code="E1002"
            )
        )
    else:
        for i, item in enumerate(raw_diags):
            d = dec.read_decl(item, f"$.diagnostics[{i}]")
            if d is not None:
                diagnostics.append(d)

    identities: list[dict[str, Any]] = []
    raw_ids = top.get("identities")
    if not isinstance(raw_ids, list):
        issues.append(
            _make_issue("ir", "error", "identities must be an array", "$.identities", code="E1002")
        )
    else:
        for i, item in enumerate(raw_ids):
            p = f"$.identities[{i}]"
            im = _as_dict(item)
            if im is None:
                issues.append(_make_issue("ir", "error", f"{p} must be an object", p, code="E1002"))
                continue
            et = im.get("type")
            if not _is_non_empty_str(et):
                issues.append(
                    _make_issue(
                        "ir",
                        "error",
                        f"{p}.type must be a non-empty string",
                        f"{p}.type",
                        code="E1002",
                    )
                )
            key = _read_non_empty_str_list(im.get("key"), f"{p}.key", "string[]", issues)
            sc = im.get("scope")
            if sc not in ("universe", "parent"):
                issues.append(
                    _make_issue(
                        "ir",
                        "error",
                        f"{p}.scope must be 'universe' or 'parent'",
                        f"{p}.scope",
                        code="E1002",
                    )
                )
            sep = im.get("separator")
            if sep is not None and not isinstance(sep, str):
                issues.append(
                    _make_issue(
                        "ir",
                        "error",
                        f"{p}.separator must be a string",
                        f"{p}.separator",
                        code="E1002",
                    )
                )
                sep = None
            if _is_non_empty_str(et) and key is not None:
                id_entry: dict[str, Any] = {
                    "type": str(et),
                    "key": key,
                    "scope": sc if sc in ("universe", "parent") else "universe",
                }
                if sep is not None:
                    id_entry["separator"] = sep
                identities.append(id_entry)

    entity_invariants: list[dict[str, Any]] = []
    raw_einvs = top.get("entity_invariants")
    if not isinstance(raw_einvs, list):
        issues.append(
            _make_issue(
                "ir",
                "error",
                "entity_invariants must be an array",
                "$.entity_invariants",
                code="E1002",
            )
        )
    else:
        for i, item in enumerate(raw_einvs):
            p = f"$.entity_invariants[{i}]"
            em = _as_dict(item)
            if em is None:
                issues.append(_make_issue("ir", "error", f"{p} must be an object", p, code="E1002"))
                continue
            inv_name = em.get("name")
            if not _is_non_empty_str(inv_name):
                issues.append(
                    _make_issue(
                        "ir",
                        "error",
                        f"{p}.name must be a non-empty string",
                        f"{p}.name",
                        code="E1002",
                    )
                )
            inv_type = em.get("type")
            if not _is_non_empty_str(inv_type):
                issues.append(
                    _make_issue(
                        "ir",
                        "error",
                        f"{p}.type must be a non-empty string",
                        f"{p}.type",
                        code="E1002",
                    )
                )
            sev = em.get("severity")
            if sev is not None and sev not in ("error", "warn", "info"):
                issues.append(
                    _make_issue(
                        "ir",
                        "error",
                        f"{p}.severity must be error | warn | info",
                        f"{p}.severity",
                        code="E1002",
                    )
                )
                sev = None
            tail = (
                dec.read_tail(em.get("tail"), f"{p}.tail") if em.get("tail") is not None else None
            )
            kind_str = em.get("kind")
            if kind_str == "immutable":
                fields = _read_non_empty_str_list(
                    em.get("fields"), f"{p}.fields", "string[]", issues
                )
                if (
                    _is_non_empty_str(inv_name)
                    and _is_non_empty_str(inv_type)
                    and fields is not None
                ):
                    rec: dict[str, Any] = {
                        "kind": "immutable",
                        "name": str(inv_name),
                        "type": str(inv_type),
                        "fields": fields,
                    }
                    if sev is not None:
                        rec["severity"] = sev
                    if tail is not None:
                        rec["tail"] = tail
                    entity_invariants.append(rec)
            elif kind_str == "monotonic":
                fld = em.get("field")
                if not _is_non_empty_str(fld):
                    issues.append(
                        _make_issue(
                            "ir",
                            "error",
                            f"{p}.field must be a non-empty string",
                            f"{p}.field",
                            code="E1002",
                        )
                    )
                direction = em.get("direction")
                if direction not in _VALID_DIRECTIONS:
                    msg = (
                        f"{p}.direction must be non_decreasing | strictly_increasing"
                        " | non_increasing | strictly_decreasing"
                    )
                    issues.append(
                        _make_issue(
                            "ir",
                            "error",
                            msg,
                            f"{p}.direction",
                            code="E1002",
                        )
                    )
                if (
                    _is_non_empty_str(inv_name)
                    and _is_non_empty_str(inv_type)
                    and _is_non_empty_str(fld)
                    and direction in _VALID_DIRECTIONS
                ):
                    rec = {
                        "kind": "monotonic",
                        "name": str(inv_name),
                        "type": str(inv_type),
                        "field": str(fld),
                        "direction": direction,
                    }
                    if sev is not None:
                        rec["severity"] = sev
                    if tail is not None:
                        rec["tail"] = tail
                    entity_invariants.append(rec)
            elif kind_str in ("on_matched", "on_added", "on_removed"):
                if "cond" not in em or em.get("cond") is None:
                    issues.append(
                        _make_issue(
                            "ir", "error", f"{p}.cond is required", f"{p}.cond", code="E1002"
                        )
                    )
                    continue
                cond = dec.read_expr(em.get("cond"), f"{p}.cond")
                if cond is not None and _is_non_empty_str(inv_name) and _is_non_empty_str(inv_type):
                    rec = {
                        "kind": kind_str,
                        "name": str(inv_name),
                        "type": str(inv_type),
                        "cond": cond,
                    }
                    if sev is not None:
                        rec["severity"] = sev
                    if tail is not None:
                        rec["tail"] = tail
                    entity_invariants.append(rec)
            else:
                issues.append(
                    _make_issue(
                        "ir",
                        "error",
                        (
                            f"{p}.kind must be immutable | monotonic"
                            " | on_matched | on_added | on_removed"
                        ),
                        f"{p}.kind",
                        code="E1002",
                    )
                )

    state_invariants: list[dict[str, Any]] = []
    raw_sinvs = top.get("state_invariants")
    if not isinstance(raw_sinvs, list):
        issues.append(
            _make_issue(
                "ir",
                "error",
                "state_invariants must be an array",
                "$.state_invariants",
                code="E1002",
            )
        )
    else:
        for i, item in enumerate(raw_sinvs):
            mem = dec.read_member(item, f"$.state_invariants[{i}]")
            if mem is not None:
                state_invariants.append(mem)

    transitions: list[dict[str, Any]] = []
    raw_trs = top.get("transitions")
    if not isinstance(raw_trs, list):
        issues.append(
            _make_issue(
                "ir", "error", "transitions must be an array", "$.transitions", code="E1002"
            )
        )
    else:
        for i, item in enumerate(raw_trs):
            p = f"$.transitions[{i}]"
            tm = _as_dict(item)
            if tm is None:
                issues.append(_make_issue("ir", "error", f"{p} must be an object", p, code="E1002"))
                continue
            tr_name = tm.get("name")
            if not _is_non_empty_str(tr_name):
                issues.append(
                    _make_issue(
                        "ir",
                        "error",
                        f"{p}.name must be a non-empty string",
                        f"{p}.name",
                        code="E1002",
                    )
                )
            kind = tm.get("kind")
            raw_comp = tm.get("compute")
            compute: dict[str, Any] | None = None
            if kind == "function":
                if raw_comp is not None:
                    compute = dec.read_expr(raw_comp, f"{p}.compute")
                else:
                    issues.append(
                        _make_issue(
                            "ir",
                            "error",
                            f"functional transition '{tr_name or ''}' requires compute",
                            f"{p}.compute",
                            code="E1002",
                        )
                    )
            elif kind == "relation":
                if raw_comp is not None:
                    issues.append(
                        _make_issue(
                            "ir",
                            "error",
                            f"relational transition '{tr_name or ''}' must not define compute",
                            f"{p}.compute",
                            code="E1002",
                        )
                    )
            else:
                issues.append(
                    _make_issue(
                        "ir",
                        "error",
                        f"{p}.kind must be 'function' or 'relation'",
                        f"{p}.kind",
                        code="E1002",
                    )
                )

            tag_field = tm.get("tag_field")
            if tag_field is not None and not isinstance(tag_field, str):
                issues.append(
                    _make_issue(
                        "ir",
                        "error",
                        f"{p}.tag_field must be a string",
                        f"{p}.tag_field",
                        code="E1002",
                    )
                )
                tag_field = None
            tag_value = (
                dec.read_scalar(tm.get("tag_value"), f"{p}.tag_value")
                if tm.get("tag_value") is not None
                else None
            )
            event_type = (
                dec.read_type(tm.get("event_type"), f"{p}.event_type")
                if tm.get("event_type") is not None
                else None
            )

            preconditions: list[dict[str, Any]] = []
            raw_pre = tm.get("preconditions")
            if not isinstance(raw_pre, list):
                issues.append(
                    _make_issue(
                        "ir",
                        "error",
                        f"{p}.preconditions must be an array",
                        f"{p}.preconditions",
                        code="E1002",
                    )
                )
            else:
                for mi, mv in enumerate(raw_pre):
                    mem = dec.read_member(mv, f"{p}.preconditions[{mi}]")
                    if mem is not None:
                        preconditions.append(mem)

            frame: dict[str, Any] | None = None
            if tm.get("frame") is not None:
                fp = f"{p}.frame"
                fm = _as_dict(tm.get("frame"))
                if fm is None:
                    issues.append(
                        _make_issue("ir", "error", f"{fp} must be an object", fp, code="E1002")
                    )
                else:
                    def_pol = fm.get("default")
                    if def_pol not in _VALID_FRAME_POLICIES:
                        issues.append(
                            _make_issue(
                                "ir",
                                "error",
                                f"{fp}.default must be 'preserve_unmentioned' or 'allow_all'",
                                f"{fp}.default",
                                code="E1002",
                            )
                        )
                        def_pol = "preserve_unmentioned"
                    mut_ents: list[dict[str, Any]] | None = None
                    if fm.get("mutable_entities") is not None:
                        raw_muts = fm.get("mutable_entities")
                        if not isinstance(raw_muts, list):
                            issues.append(
                                _make_issue(
                                    "ir",
                                    "error",
                                    f"{fp}.mutable_entities must be an array",
                                    f"{fp}.mutable_entities",
                                    code="E1002",
                                )
                            )
                        else:
                            mut_ents = []
                            for mi, rm in enumerate(raw_muts):
                                mp = f"{fp}.mutable_entities[{mi}]"
                                mm = _as_dict(rm)
                                if mm is None:
                                    issues.append(
                                        _make_issue(
                                            "ir",
                                            "error",
                                            f"{mp} must be an object",
                                            mp,
                                            code="E1002",
                                        )
                                    )
                                    continue
                                et_m = mm.get("type")
                                if not _is_non_empty_str(et_m):
                                    issues.append(
                                        _make_issue(
                                            "ir",
                                            "error",
                                            f"{mp}.type must be a non-empty string",
                                            f"{mp}.type",
                                            code="E1002",
                                        )
                                    )
                                    et_m = ""
                                ke = (
                                    dec.read_expr(mm.get("keys_expr"), f"{mp}.keys_expr")
                                    if mm.get("keys_expr") is not None
                                    else None
                                )
                                flds = _read_optional_str_list(
                                    mm.get("fields"), f"{mp}.fields", issues
                                )
                                if et_m:
                                    entry_m: dict[str, Any] = {"type": str(et_m)}
                                    if ke is not None:
                                        entry_m["keys_expr"] = ke
                                    if flds is not None:
                                        entry_m["fields"] = flds
                                    mut_ents.append(entry_m)
                    frame = {"default": def_pol}
                    if mut_ents is not None:
                        frame["mutable_entities"] = mut_ents
                    for fk in ("allow_add", "forbid_add", "allow_remove", "forbid_remove"):
                        lst = _read_optional_str_list(fm.get(fk), f"{fp}.{fk}", issues)
                        if lst is not None:
                            frame[fk] = lst

            postconditions: list[dict[str, Any]] = []
            raw_post = tm.get("postconditions")
            if not isinstance(raw_post, list):
                issues.append(
                    _make_issue(
                        "ir",
                        "error",
                        f"{p}.postconditions must be an array",
                        f"{p}.postconditions",
                        code="E1002",
                    )
                )
            else:
                for mi, mv in enumerate(raw_post):
                    mem = dec.read_member(mv, f"{p}.postconditions[{mi}]")
                    if mem is not None:
                        postconditions.append(mem)

            if kind in ("function", "relation") and _is_non_empty_str(tr_name):
                tr_out: dict[str, Any] = {
                    "name": str(tr_name),
                    "kind": kind,
                    "preconditions": preconditions,
                    "postconditions": postconditions,
                }
                if tag_field is not None:
                    tr_out["tag_field"] = tag_field
                if tag_value is not None:
                    tr_out["tag_value"] = tag_value
                if event_type is not None:
                    tr_out["event_type"] = event_type
                if compute is not None:
                    tr_out["compute"] = compute
                if frame is not None:
                    tr_out["frame"] = frame
                transitions.append(tr_out)

    for d in dec.diags:
        issues.append(
            _make_issue(
                "ir",
                "error",
                str(d.get("message", "")),
                str(d.get("path", "$")),
                code=d.get("code") or "E1002",
            )
        )

    sorted_iss = _sort_transition_issues(issues)
    if _has_error_issues(sorted_iss) or state_model is None:
        return None, sorted_iss
    env_out: dict[str, Any] = {
        "transition_ir_version": TRANSITION_IR_VERSION,
        "name": name,
        "state_model": state_model,
        "state_type": state_type,
        "identities": identities,
        "entity_invariants": entity_invariants,
        "state_invariants": state_invariants,
        "transitions": transitions,
        "diagnostics": diagnostics,
        "extensions": extensions,
    }
    if event_model is not None:
        env_out["event_model"] = event_model
    return env_out, sorted_iss


def parse_transition_ir(json_text: str, *, allow_extensions: Sequence[str] = ()) -> dict[str, Any]:
    """Parse and validate ``transition-ir/v1`` JSON losslessly, failing closed on errors."""
    try:
        raw = parse_json_lossless(json_text)
    except Exception:
        return {
            "ok": False,
            "envelope": None,
            "diagnostics": [
                _make_issue("ir", "error", "invalid transition IR JSON", "$", code="E1001")
            ],
        }
    env, diags = _decode_and_validate_transition_value(raw, allow_extensions)
    if env is None or _has_error_issues(diags):
        return {"ok": False, "envelope": None, "diagnostics": diags}
    return {"ok": True, "envelope": env, "diagnostics": diags}


parseTransitionIr = parse_transition_ir


def validate_transition_ir(
    envelope: Mapping[str, Any], *, allow_extensions: Sequence[str] = ()
) -> list[dict[str, Any]]:
    """Validate an in-memory ``TransitionIrEnvelope`` and return deterministic IR issues."""
    try:
        serialized = serialize_transition_ir(envelope)
        raw = parse_json_lossless(serialized)
    except Exception as err:
        return [_make_issue("ir", "error", str(err), "$", code="E1002")]
    _env, diags = _decode_and_validate_transition_value(raw, allow_extensions)
    return diags


validateTransitionIr = validate_transition_ir


# ---------------- IR Types, Coercion, Precision, and Rewrite Helpers ----------------


def _resolve_base_ir_type(
    ty: dict[str, Any], types: Mapping[str, dict[str, Any]], seen: set[str] | None = None
) -> dict[str, Any] | None:
    cur: dict[str, Any] = ty
    visited = set(seen) if seen is not None else set()
    while cur.get("k") == "named":
        nm = str(cur.get("name", ""))
        if nm in ("ref", "quantity"):
            return cur
        if cur.get("ext") is not None:
            return cur
        if nm in visited or nm not in types:
            return cur if nm in ("string", "int", "uint", "float", "bool", "null") else None
        visited.add(nm)
        cur = types[nm]
    return cur


def _collect_record_members_from_ir_type(
    ty: dict[str, Any], types: Mapping[str, dict[str, Any]], seen: set[str] | None = None
) -> tuple[bool, dict[str, dict[str, Any]], bool]:
    visited = set(seen) if seen is not None else set()
    tk = ty.get("k")
    if tk == "record":
        out: dict[str, dict[str, Any]] = {}
        for mem in ty.get("members", ()):
            mk = mem.get("m")
            if mk in ("required", "optional", "defaulted", "derived", "hidden"):
                mname = str(mem["name"])
                out[mname] = {
                    "kind": mk,
                    "type": mem.get("type"),
                }
        return True, out, bool(ty.get("open"))
    if tk == "named":
        nm = str(ty.get("name", ""))
        ext = ty.get("ext")
        if nm in visited:
            return False, {}, False
        visited.add(nm)
        base_ok = False
        base_mems: dict[str, dict[str, Any]] = {}
        base_open = False
        if nm in types:
            base_ok, base_mems, base_open = _collect_record_members_from_ir_type(
                types[nm], types, visited
            )
        if ext is not None:
            ext_ok, ext_mems, ext_open = _collect_record_members_from_ir_type(ext, types, visited)
            if not base_ok and not ext_ok:
                return False, {}, False
            base_mems.update(ext_mems)
            return True, base_mems, base_open or ext_open
        return base_ok, base_mems, base_open
    if tk == "isect":
        arms = ty.get("arms", ())
        merged: dict[str, dict[str, Any]] = {}
        any_rec = False
        all_open = bool(arms)
        for arm in arms:
            ok, amems, aopen = _collect_record_members_from_ir_type(arm, types, visited)
            if ok:
                any_rec = True
                merged.update(amems)
                all_open = all_open and aopen
            else:
                all_open = False
        return any_rec, merged, all_open
    return False, {}, False


def _is_int_like_ir(
    ty: dict[str, Any], types: Mapping[str, dict[str, Any]], seen: set[str] | None = None
) -> bool:
    visited = seen if seen is not None else set()
    tk = ty.get("k")
    if tk == "prim":
        return ty.get("name") in ("int", "uint")
    if tk == "lit":
        return ty.get("value", {}).get("k") == "int"
    if tk == "range":
        lo_k = ty.get("lo", {}).get("k")
        hi_k = ty.get("hi", {}).get("k")
        return lo_k == "int" or hi_k == "int"
    if tk == "named":
        nm = str(ty.get("name", ""))
        if nm in ("int", "uint"):
            return True
        if nm in ("ref", "quantity") or nm in visited:
            return False
        visited.add(nm)
        target = types.get(nm)
        return target is not None and _is_int_like_ir(target, types, visited)
    if tk == "union":
        arms = ty.get("arms", ())
        return bool(arms) and all(_is_int_like_ir(a, types, visited) for a in arms)
    return False


def _is_float_like_ir(
    ty: dict[str, Any], types: Mapping[str, dict[str, Any]], seen: set[str] | None = None
) -> bool:
    visited = seen if seen is not None else set()
    tk = ty.get("k")
    if tk == "prim":
        return ty.get("name") == "float"
    if tk == "lit":
        return ty.get("value", {}).get("k") == "float"
    if tk == "range":
        lo_k = ty.get("lo", {}).get("k")
        hi_k = ty.get("hi", {}).get("k")
        return lo_k == "float" or hi_k == "float"
    if tk == "named":
        nm = str(ty.get("name", ""))
        if nm == "float":
            return True
        if nm in ("ref", "quantity") or nm in visited:
            return False
        visited.add(nm)
        target = types.get(nm)
        return target is not None and _is_float_like_ir(target, types, visited)
    if tk == "union":
        arms = ty.get("arms", ())
        return bool(arms) and all(_is_float_like_ir(a, types, visited) for a in arms)
    return False


def _is_string_like_ir(
    ty: dict[str, Any], types: Mapping[str, dict[str, Any]], seen: set[str] | None = None
) -> bool:
    visited = seen if seen is not None else set()
    tk = ty.get("k")
    if tk == "prim":
        return ty.get("name") == "string"
    if tk == "pattern":
        return True
    if tk == "lit":
        return ty.get("value", {}).get("k") == "string"
    if tk == "named":
        nm = str(ty.get("name", ""))
        if nm == "string":
            return True
        if nm in ("ref", "quantity") or nm in visited:
            return False
        visited.add(nm)
        target = types.get(nm)
        return target is not None and _is_string_like_ir(target, types, visited)
    if tk == "union":
        arms = ty.get("arms", ())
        return bool(arms) and all(_is_string_like_ir(a, types, visited) for a in arms)
    return False


def _is_prim_ir(
    ty: dict[str, Any],
    prim_name: str,
    types: Mapping[str, dict[str, Any]],
    seen: set[str] | None = None,
) -> bool:
    visited = seen if seen is not None else set()
    tk = ty.get("k")
    if tk == "prim":
        return ty.get("name") == prim_name
    if tk == "lit" and prim_name == "bool":
        return ty.get("value", {}).get("k") == "bool"
    if tk == "named":
        nm = str(ty.get("name", ""))
        if nm == prim_name:
            return True
        if nm in visited:
            return False
        visited.add(nm)
        target = types.get(nm)
        return target is not None and _is_prim_ir(target, prim_name, types, visited)
    return False


def _is_array_ir(
    ty: dict[str, Any], types: Mapping[str, dict[str, Any]], seen: set[str] | None = None
) -> bool:
    visited = seen if seen is not None else set()
    tk = ty.get("k")
    if tk == "array":
        return True
    if tk == "named":
        nm = str(ty.get("name", ""))
        if nm in visited:
            return False
        visited.add(nm)
        target = types.get(nm)
        return target is not None and _is_array_ir(target, types, visited)
    return False


def _scalar_matches_core_value(scalar: Mapping[str, Any], val: Mapping[str, Any]) -> bool:
    sk = scalar.get("k")
    vk = val.get("k")
    if sk == "null" and vk == "null":
        return True
    if sk == "bool" and vk == "bool":
        return bool(scalar.get("v")) == bool(val.get("v"))
    if sk == "string" and vk == "string":
        return str(scalar.get("v")) == str(val.get("v"))
    if sk == "int" and vk == "int":
        return int(str(scalar.get("v"))) == int(val["v"])
    if sk == "float" and vk == "float":
        try:
            return float(str(scalar.get("v"))) == float(val["v"])
        except Exception:
            return False
    return False


def _matches_record_or_map_arm(
    val: Mapping[str, Any], arm: dict[str, Any], types: Mapping[str, dict[str, Any]]
) -> bool:
    if val.get("k") != "object":
        return False
    base = _resolve_base_ir_type(arm, types)
    if base is None:
        return False
    if base.get("k") == "map":
        return True
    ok, members, is_open = _collect_record_members_from_ir_type(arm, types)
    if not ok:
        return False
    obj_map = {str(ek): ev for ek, ev in val.get("entries", ())}
    for ek in obj_map:
        if not is_open and ek not in members:
            return False
    for mk, mspec in members.items():
        if mspec["kind"] == "required" and mk not in obj_map:
            return False
        mty = mspec.get("type")
        if mty is not None and mk in obj_map:
            mbase = _resolve_base_ir_type(mty, types)
            if (
                mbase is not None
                and mbase.get("k") == "lit"
                and not _scalar_matches_core_value(mbase["value"], obj_map[mk])
            ):
                return False
    return True


def _unwrap_union_for_value(
    val: Mapping[str, Any], ty: dict[str, Any], types: Mapping[str, dict[str, Any]]
) -> dict[str, Any] | None:
    base = _resolve_base_ir_type(ty, types) or ty
    if base.get("k") != "union":
        return base
    arms: list[dict[str, Any]] = list(base.get("arms", ()))
    vk = val.get("k")
    if vk == "null":
        for a in arms:
            if _is_prim_ir(a, "null", types):
                return a
        return None
    if vk == "bool":
        for a in arms:
            ab = _resolve_base_ir_type(a, types) or a
            if (
                ab.get("k") == "lit"
                and ab["value"].get("k") == "bool"
                and _scalar_matches_core_value(ab["value"], val)
            ):
                return a
        for a in arms:
            if _is_prim_ir(a, "bool", types):
                return a
        return None
    if vk == "int":
        for a in arms:
            ab = _resolve_base_ir_type(a, types) or a
            if ab.get("k") == "lit" and _scalar_matches_core_value(ab["value"], val):
                return a
        for a in arms:
            if _is_int_like_ir(a, types):
                return a
        for a in arms:
            if _is_float_like_ir(a, types):
                return a
        return None
    if vk == "float":
        for a in arms:
            ab = _resolve_base_ir_type(a, types) or a
            if ab.get("k") == "lit" and _scalar_matches_core_value(ab["value"], val):
                return a
        for a in arms:
            if _is_float_like_ir(a, types):
                return a
        for a in arms:
            if _is_int_like_ir(a, types):
                return a
        return None
    if vk == "string":
        for a in arms:
            ab = _resolve_base_ir_type(a, types) or a
            if ab.get("k") == "lit" and _scalar_matches_core_value(ab["value"], val):
                return a
        for a in arms:
            ab = _resolve_base_ir_type(a, types) or a
            if ab.get("k") == "named" and ab.get("name") == "ref":
                return a
        for a in arms:
            if _is_string_like_ir(a, types):
                return a
        return None
    if vk == "array":
        for a in arms:
            if _is_array_ir(a, types):
                return a
        return None
    if vk == "object":
        for a in arms:
            if _matches_record_or_map_arm(val, a, types):
                return a
    return None


def _find_ref_target_type_name(
    ty: dict[str, Any], types: Mapping[str, dict[str, Any]], seen: set[str] | None = None
) -> str | None:
    visited = seen if seen is not None else set()
    if ty.get("k") == "named":
        nm = str(ty.get("name", ""))
        if nm == "ref":
            args = ty.get("args", ())
            if args and args[0].get("k") == "named":
                return str(args[0].get("name", ""))
            return None
        if nm not in visited:
            visited.add(nm)
            target = types.get(nm)
            if target is not None:
                return _find_ref_target_type_name(target, types, visited)
    return None


def _ir_type_has_ref(
    ty: dict[str, Any], types: Mapping[str, dict[str, Any]], seen: set[str] | None = None
) -> bool:
    visited = seen if seen is not None else set()
    tk = ty.get("k")
    if tk == "named":
        nm = str(ty.get("name", ""))
        if nm == "ref":
            return True
        if nm in visited:
            return False
        visited.add(nm)
        target = types.get(nm)
        if target is not None and _ir_type_has_ref(target, types, visited):
            return True
        if any(_ir_type_has_ref(a, types, visited) for a in ty.get("args", ())):
            return True
        ext = ty.get("ext")
        return ext is not None and _ir_type_has_ref(ext, types, visited)
    if tk == "array":
        return _ir_type_has_ref(ty["elem"], types, visited)
    if tk == "map":
        return _ir_type_has_ref(ty["key"], types, visited) or _ir_type_has_ref(
            ty["val"], types, visited
        )
    if tk in ("union", "isect"):
        return any(_ir_type_has_ref(a, types, visited) for a in ty.get("arms", ()))
    if tk == "record":
        return any(
            mem.get("m") in ("required", "optional", "defaulted")
            and _ir_type_has_ref(mem["type"], types, visited)
            for mem in ty.get("members", ())
        )
    return False


def _coerce_core_for_ir_type(
    val: dict[str, Any], ty: dict[str, Any] | None, types: Mapping[str, dict[str, Any]]
) -> dict[str, Any]:
    if ty is None:
        return val
    resolved = _resolve_base_ir_type(ty, types) or ty
    vk = val.get("k")
    if vk == "int":
        iv = int(val["v"])
        if resolved.get("k") == "union":
            arms = resolved.get("arms", ())
            wants_float = any(_is_float_like_ir(a, types) for a in arms) and not any(
                _is_int_like_ir(a, types) for a in arms
            )
        else:
            wants_float = _is_float_like_ir(resolved, types) and not _is_int_like_ir(
                resolved, types
            )
        if wants_float:
            f = float(iv)
            if math.isfinite(f):
                return {"k": "float", "v": 0.0 if f == 0.0 else f}
        return val
    if vk == "float":
        f = float(val["v"])
        norm = 0.0 if f == 0.0 else f
        wants_int = not _is_float_like_ir(resolved, types) and _is_int_like_ir(resolved, types)
        if wants_int and math.isfinite(norm) and norm.is_integer():
            if abs(norm) <= _JS_MAX_SAFE_INT:
                return {"k": "int", "v": int(norm)}
            return {"k": "int", "v": int(js_num_str(norm))}
        return {"k": "float", "v": norm}
    if vk == "array" and resolved.get("k") == "array":
        elem = resolved["elem"]
        return {
            "k": "array",
            "items": [_coerce_core_for_ir_type(it, elem, types) for it in val.get("items", ())],
        }
    if vk == "object":
        if resolved.get("k") == "map":
            mval = resolved["val"]
            return {
                "k": "object",
                "entries": [
                    (ek, _coerce_core_for_ir_type(ev, mval, types))
                    for ek, ev in val.get("entries", ())
                ],
            }
        if resolved.get("k") in ("record", "isect", "named"):
            ok, members, _ = _collect_record_members_from_ir_type(ty, types)
            if not ok:
                return val
            return {
                "k": "object",
                "entries": [
                    (
                        ek,
                        _coerce_core_for_ir_type(
                            ev, members[ek].get("type") if ek in members else None, types
                        ),
                    )
                    for ek, ev in val.get("entries", ())
                ],
            }
    if resolved.get("k") == "union":
        arm = _unwrap_union_for_value(val, ty, types)
        if arm is not None:
            return _coerce_core_for_ir_type(val, arm, types)
    return val


def _collect_bigint_paths(schema: SchemaType[Any]) -> set[str]:
    out: set[str] = set()
    visited: set[int] = set()

    def walk(sc: SchemaType[Any], path: str) -> None:
        if sc.meta.get("bigint"):
            out.add(path)
            return
        sid = id(sc)
        if sid in visited:
            return
        visited.add(sid)
        kind = sc.meta.get("kind")
        if kind == "nullable":
            inner = sc.meta.get("nullable_inner")
            if isinstance(inner, SchemaType):
                walk(inner, path)
        elif kind in ("optional", "default"):
            inner = sc.meta.get("inner_schema")
            if isinstance(inner, SchemaType):
                walk(inner, path)
        elif kind in ("ref", "reftype"):
            target = sc.meta.get("ref_target")
            if isinstance(target, SchemaType):
                walk(target, path)
        elif kind == "array":
            es = sc.meta.get("elem_schema")
            if isinstance(es, SchemaType):
                walk(es, f"{path}[*]")
        elif kind == "map":
            vs = sc.meta.get("val_schema")
            if isinstance(vs, SchemaType):
                walk(vs, f"{path}[*]")
        elif kind == "object":
            for pm in (sc.meta.get("prop_schemas") or {}, sc.meta.get("derived_types") or {}):
                for k, psc in pm.items():
                    if isinstance(psc, SchemaType):
                        nxt = f"{path}.{k}" if dot_spellable(k) else f"{path}[{json_str(k)}]"
                        walk(psc, nxt)
        elif kind in ("union", "isect"):
            for arm in sc.meta.get("arms") or ():
                if isinstance(arm, SchemaType):
                    walk(arm, path)

    walk(schema, "$")
    return out


def _check_core_precision_limits(
    val: dict[str, Any],
    ty: dict[str, Any] | None,
    types: Mapping[str, dict[str, Any]],
    bigint_paths: set[str],
    max_int_bits: int | None,
    phase: str,
    segs: list[Any],
    wild_path: str,
    issues: list[dict[str, Any]],
) -> None:
    if max_int_bits is None or val.get("k") == "null":
        return
    if wild_path in bigint_paths or (path_str(["$", *segs]) if segs else "$") in bigint_paths:
        return
    vk = val.get("k")
    if vk == "int":
        iv = int(val["v"])
        limit = (1 << max_int_bits) - 1
        if abs(iv) > limit:
            dpath = path_str(["$", *segs]) if segs else "$"
            issues.append(
                _make_issue(
                    phase,
                    "error",
                    f"integer {iv} exceeds {max_int_bits}-bit safe integer precision",
                    dpath,
                    code="E5008",
                )
            )
        return
    resolved = (_resolve_base_ir_type(ty, types) or ty) if ty is not None else None
    if resolved is not None and resolved.get("k") == "union":
        arm = _unwrap_union_for_value(val, ty or resolved, types)
        if arm is not None:
            _check_core_precision_limits(
                val, arm, types, bigint_paths, max_int_bits, phase, segs, wild_path, issues
            )
            return
    if vk == "array":
        elem_ty = (
            resolved.get("elem") if resolved is not None and resolved.get("k") == "array" else None
        )
        for idx, item in enumerate(val.get("items", ())):
            _check_core_precision_limits(
                item,
                elem_ty,
                types,
                bigint_paths,
                max_int_bits,
                phase,
                [*segs, idx],
                f"{wild_path}[*]",
                issues,
            )
    elif vk == "object":
        if resolved is not None and resolved.get("k") == "map":
            val_ty = resolved.get("val")
            for mk, mv in val.get("entries", ()):
                _check_core_precision_limits(
                    mv,
                    val_ty,
                    types,
                    bigint_paths,
                    max_int_bits,
                    phase,
                    [*segs, Key(str(mk))],
                    f"{wild_path}[*]",
                    issues,
                )
        else:
            ok, members, _ = (
                _collect_record_members_from_ir_type(ty or resolved, types)
                if resolved is not None
                else (False, {}, False)
            )
            for ek, ev in val.get("entries", ()):
                eks = str(ek)
                fty = members[eks].get("type") if ok and eks in members else None
                nxt_wild = (
                    f"{wild_path}.{eks}" if dot_spellable(eks) else f"{wild_path}[{json_str(eks)}]"
                )
                _check_core_precision_limits(
                    ev,
                    fty,
                    types,
                    bigint_paths,
                    max_int_bits,
                    phase,
                    [*segs, eks],
                    nxt_wild,
                    issues,
                )


def _rewrite_stage3_expr(ex: dict[str, Any]) -> dict[str, Any]:
    ek = ex.get("e")
    if ek in ("lit", "quantity", "name", "ctx", "referrers", "pattern"):
        return dict(ex)
    if ek == "template":
        parts = []
        for p in ex.get("parts", ()):
            if p.get("k") == "expr":
                parts.append({"k": "expr", "expr": _rewrite_stage3_expr(p["expr"])})
            else:
                parts.append(dict(p))
        return {"e": "template", "parts": parts}
    if ek == "obj":
        entries = []
        for ent in ex.get("entries", ()):
            if ent.get("kind") == "kv":
                entries.append(
                    {"kind": "kv", "key": ent["key"], "val": _rewrite_stage3_expr(ent["val"])}
                )
            else:
                entries.append({"kind": "spread", "expr": _rewrite_stage3_expr(ent["expr"])})
        return {"e": "obj", "entries": entries}
    if ek == "arr":
        return {
            "e": "arr",
            "items": [
                {"spread": bool(it["spread"]), "expr": _rewrite_stage3_expr(it["expr"])}
                for it in ex.get("items", ())
            ],
        }
    if ek in ("comp", "mapcomp"):
        clauses = [
            {
                "v": c["v"],
                "iter": _rewrite_stage3_expr(c["iter"]),
                "filters": [_rewrite_stage3_expr(f) for f in c.get("filters", ())],
            }
            for c in ex.get("clauses", ())
        ]
        if ek == "comp":
            return {"e": "comp", "head": _rewrite_stage3_expr(ex["head"]), "clauses": clauses}
        return {
            "e": "mapcomp",
            "key": _rewrite_stage3_expr(ex["key"]),
            "val": _rewrite_stage3_expr(ex["val"]),
            "clauses": clauses,
        }
    if ek == "bin":
        return {
            "e": "bin",
            "op": ex["op"],
            "l": _rewrite_stage3_expr(ex["l"]),
            "r": _rewrite_stage3_expr(ex["r"]),
        }
    if ek == "un":
        return {"e": "un", "op": ex["op"], "x": _rewrite_stage3_expr(ex["x"])}
    if ek == "if":
        return {
            "e": "if",
            "c": _rewrite_stage3_expr(ex["c"]),
            "t": _rewrite_stage3_expr(ex["t"]),
            "f": _rewrite_stage3_expr(ex["f"]),
        }
    if ek == "lambda":
        return {
            "e": "lambda",
            "params": list(ex["params"]),
            "body": _rewrite_stage3_expr(ex["body"]),
        }
    if ek == "call":
        return {
            "e": "call",
            "fn": _rewrite_stage3_expr(ex["fn"]),
            "args": [_rewrite_stage3_expr(a) for a in ex.get("args", ())],
        }
    if ek == "member":
        name = str(ex["name"])
        if name.endswith("$key"):
            name = f"{name[:-4]}__key"
        elif name.endswith("$keys"):
            name = f"{name[:-5]}__keys"
        return {
            "e": "member",
            "x": _rewrite_stage3_expr(ex["x"]),
            "name": name,
            "safe": bool(ex.get("safe")),
        }
    if ek == "index":
        return {
            "e": "index",
            "x": _rewrite_stage3_expr(ex["x"]),
            "i": _rewrite_stage3_expr(ex["i"]),
        }
    if ek == "with":
        return {
            "e": "with",
            "base": _rewrite_stage3_expr(ex["base"]),
            "patch": _rewrite_stage3_expr(ex["patch"]),
        }
    if ek == "match":
        arms = []
        for arm in ex.get("arms", ()):
            na = {"v": arm["v"], "body": _rewrite_stage3_expr(arm["body"])}
            if arm.get("type") is not None:
                na["type"] = arm["type"]
            arms.append(na)
        return {"e": "match", "subject": _rewrite_stage3_expr(ex["subject"]), "arms": arms}
    return dict(ex)


def _rewrite_stage3_tail(tail: Mapping[str, Any]) -> dict[str, Any]:
    t = tail.get("t")
    if t == "inline":
        parts = []
        for p in tail.get("template", ()):
            if p.get("k") == "expr":
                parts.append({"k": "expr", "expr": _rewrite_stage3_expr(p["expr"])})
            else:
                parts.append(dict(p))
        return {"t": "inline", "severity": tail["severity"], "template": parts}
    if t == "ref":
        return {
            "t": "ref",
            "name": tail["name"],
            "args": [_rewrite_stage3_expr(a) for a in tail.get("args", ())],
        }
    return dict(tail)


def _rewrite_stage3_members(members: Sequence[Mapping[str, Any]]) -> list[dict[str, Any]]:
    out: list[dict[str, Any]] = []
    for mem in members:
        nm = dict(mem)
        mk = nm.get("m")
        if mk in ("defaulted", "derived", "hidden"):
            if nm.get("expr") is not None:
                nm["expr"] = _rewrite_stage3_expr(nm["expr"])
        elif mk == "assert":
            nm["cond"] = _rewrite_stage3_expr(nm["cond"])
            if nm.get("tail") is not None:
                nm["tail"] = _rewrite_stage3_tail(nm["tail"])
        elif mk == "when":
            nm["cond"] = _rewrite_stage3_expr(nm["cond"])
            nm["body"] = _rewrite_stage3_members(nm.get("body", ()))
        out.append(nm)
    return out


def _rewrite_expr_qualify(
    ex: dict[str, Any],
    self_prefix: str | None,
    type_names: set[str],
    bound: set[str],
    allow_ctx_state: bool = True,
    state_prefix: str = "",
) -> dict[str, Any]:
    def qual_name(nm: str) -> str:
        if state_prefix and nm in type_names:
            return f"{state_prefix}{nm}"
        return nm

    ek = ex.get("e")
    if ek in ("lit", "quantity", "referrers", "pattern"):
        return dict(ex)
    if ek == "ctx":
        nm = ex.get("name")
        if allow_ctx_state and nm == "state":
            return {"e": "name", "name": "before"}
        return dict(ex)
    if ek == "name":
        nm = str(ex["name"])
        if nm in bound:
            return dict(ex)
        if self_prefix is not None and nm != "std":
            return {
                "e": "member",
                "x": {"e": "name", "name": self_prefix},
                "name": nm,
                "safe": False,
            }
        return {"e": "name", "name": qual_name(nm)}
    if ek == "template":
        parts = []
        for p in ex.get("parts", ()):
            if p.get("k") == "expr":
                parts.append(
                    {
                        "k": "expr",
                        "expr": _rewrite_expr_qualify(
                            p["expr"], self_prefix, type_names, bound, allow_ctx_state, state_prefix
                        ),
                    }
                )
            else:
                parts.append(dict(p))
        return {"e": "template", "parts": parts}
    if ek == "obj":
        entries = []
        for ent in ex.get("entries", ()):
            if ent.get("kind") == "kv":
                entries.append(
                    {
                        "kind": "kv",
                        "key": ent["key"],
                        "val": _rewrite_expr_qualify(
                            ent["val"],
                            self_prefix,
                            type_names,
                            bound,
                            allow_ctx_state,
                            state_prefix,
                        ),
                    }
                )
            else:
                entries.append(
                    {
                        "kind": "spread",
                        "expr": _rewrite_expr_qualify(
                            ent["expr"],
                            self_prefix,
                            type_names,
                            bound,
                            allow_ctx_state,
                            state_prefix,
                        ),
                    }
                )
        return {"e": "obj", "entries": entries}
    if ek == "arr":
        return {
            "e": "arr",
            "items": [
                {
                    "spread": bool(it["spread"]),
                    "expr": _rewrite_expr_qualify(
                        it["expr"], self_prefix, type_names, bound, allow_ctx_state, state_prefix
                    ),
                }
                for it in ex.get("items", ())
            ],
        }
    if ek in ("comp", "mapcomp"):
        inner_bound = set(bound)
        clauses = []
        for c in ex.get("clauses", ()):
            it = _rewrite_expr_qualify(
                c["iter"], self_prefix, type_names, inner_bound, allow_ctx_state, state_prefix
            )
            inner_bound.add(str(c["v"]))
            flt = [
                _rewrite_expr_qualify(
                    f, self_prefix, type_names, inner_bound, allow_ctx_state, state_prefix
                )
                for f in c.get("filters", ())
            ]
            clauses.append({"v": c["v"], "iter": it, "filters": flt})
        if ek == "comp":
            return {
                "e": "comp",
                "head": _rewrite_expr_qualify(
                    ex["head"], self_prefix, type_names, inner_bound, allow_ctx_state, state_prefix
                ),
                "clauses": clauses,
            }
        return {
            "e": "mapcomp",
            "key": _rewrite_expr_qualify(
                ex["key"], self_prefix, type_names, inner_bound, allow_ctx_state, state_prefix
            ),
            "val": _rewrite_expr_qualify(
                ex["val"], self_prefix, type_names, inner_bound, allow_ctx_state, state_prefix
            ),
            "clauses": clauses,
        }
    if ek == "bin":
        return {
            "e": "bin",
            "op": ex["op"],
            "l": _rewrite_expr_qualify(
                ex["l"], self_prefix, type_names, bound, allow_ctx_state, state_prefix
            ),
            "r": _rewrite_expr_qualify(
                ex["r"], self_prefix, type_names, bound, allow_ctx_state, state_prefix
            ),
        }
    if ek == "un":
        return {
            "e": "un",
            "op": ex["op"],
            "x": _rewrite_expr_qualify(
                ex["x"], self_prefix, type_names, bound, allow_ctx_state, state_prefix
            ),
        }
    if ek == "if":
        return {
            "e": "if",
            "c": _rewrite_expr_qualify(
                ex["c"], self_prefix, type_names, bound, allow_ctx_state, state_prefix
            ),
            "t": _rewrite_expr_qualify(
                ex["t"], self_prefix, type_names, bound, allow_ctx_state, state_prefix
            ),
            "f": _rewrite_expr_qualify(
                ex["f"], self_prefix, type_names, bound, allow_ctx_state, state_prefix
            ),
        }
    if ek == "lambda":
        inner_bound = set(bound)
        for p in ex.get("params", ()):
            inner_bound.add(str(p))
        return {
            "e": "lambda",
            "params": list(ex["params"]),
            "body": _rewrite_expr_qualify(
                ex["body"], self_prefix, type_names, inner_bound, allow_ctx_state, state_prefix
            ),
        }
    if ek == "call":
        return {
            "e": "call",
            "fn": _rewrite_expr_qualify(
                ex["fn"], self_prefix, type_names, bound, allow_ctx_state, state_prefix
            ),
            "args": [
                _rewrite_expr_qualify(
                    a, self_prefix, type_names, bound, allow_ctx_state, state_prefix
                )
                for a in ex.get("args", ())
            ],
        }
    if ek == "member":
        return {
            "e": "member",
            "x": _rewrite_expr_qualify(
                ex["x"], self_prefix, type_names, bound, allow_ctx_state, state_prefix
            ),
            "name": ex["name"],
            "safe": bool(ex.get("safe")),
        }
    if ek == "index":
        return {
            "e": "index",
            "x": _rewrite_expr_qualify(
                ex["x"], self_prefix, type_names, bound, allow_ctx_state, state_prefix
            ),
            "i": _rewrite_expr_qualify(
                ex["i"], self_prefix, type_names, bound, allow_ctx_state, state_prefix
            ),
        }
    if ek == "with":
        return {
            "e": "with",
            "base": _rewrite_expr_qualify(
                ex["base"], self_prefix, type_names, bound, allow_ctx_state, state_prefix
            ),
            "patch": _rewrite_expr_qualify(
                ex["patch"], self_prefix, type_names, bound, allow_ctx_state, state_prefix
            ),
        }
    if ek == "match":
        subj = _rewrite_expr_qualify(
            ex["subject"], self_prefix, type_names, bound, allow_ctx_state, state_prefix
        )
        arms = []
        for arm in ex.get("arms", ()):
            ib = set(bound)
            ib.add(str(arm["v"]))
            na: dict[str, Any] = {
                "v": arm["v"],
                "body": _rewrite_expr_qualify(
                    arm["body"], self_prefix, type_names, ib, allow_ctx_state, state_prefix
                ),
            }
            if arm.get("type") is not None:
                na["type"] = arm["type"]
            arms.append(na)
        return {"e": "match", "subject": subj, "arms": arms}
    return dict(ex)


def _collect_free_names(ex: dict[str, Any], bound: set[str], out: set[str]) -> None:
    ek = ex.get("e")
    if ek == "name":
        nm = str(ex["name"])
        if nm not in bound:
            out.add(nm)
    elif ek == "referrers":
        out.add("$referrers")
    elif ek == "template":
        for p in ex.get("parts", ()):
            if p.get("k") == "expr":
                _collect_free_names(p["expr"], bound, out)
    elif ek == "obj":
        for ent in ex.get("entries", ()):
            if ent.get("kind") == "kv":
                _collect_free_names(ent["val"], bound, out)
            else:
                _collect_free_names(ent["expr"], bound, out)
    elif ek == "arr":
        for it in ex.get("items", ()):
            _collect_free_names(it["expr"], bound, out)
    elif ek in ("comp", "mapcomp"):
        ib = set(bound)
        for c in ex.get("clauses", ()):
            _collect_free_names(c["iter"], ib, out)
            ib.add(str(c["v"]))
            for f in c.get("filters", ()):
                _collect_free_names(f, ib, out)
        if ek == "comp":
            _collect_free_names(ex["head"], ib, out)
        else:
            _collect_free_names(ex["key"], ib, out)
            _collect_free_names(ex["val"], ib, out)
    elif ek == "bin":
        _collect_free_names(ex["l"], bound, out)
        _collect_free_names(ex["r"], bound, out)
    elif ek == "un":
        _collect_free_names(ex["x"], bound, out)
    elif ek == "if":
        _collect_free_names(ex["c"], bound, out)
        _collect_free_names(ex["t"], bound, out)
        _collect_free_names(ex["f"], bound, out)
    elif ek == "lambda":
        ib = set(bound)
        for p in ex.get("params", ()):
            ib.add(str(p))
        _collect_free_names(ex["body"], ib, out)
    elif ek == "call":
        _collect_free_names(ex["fn"], bound, out)
        for a in ex.get("args", ()):
            _collect_free_names(a, bound, out)
    elif ek == "member":
        _collect_free_names(ex["x"], bound, out)
    elif ek == "index":
        _collect_free_names(ex["x"], bound, out)
        _collect_free_names(ex["i"], bound, out)
    elif ek == "with":
        _collect_free_names(ex["base"], bound, out)
        _collect_free_names(ex["patch"], bound, out)
    elif ek == "match":
        _collect_free_names(ex["subject"], bound, out)
        for arm in ex.get("arms", ()):
            ib = set(bound)
            ib.add(str(arm["v"]))
            _collect_free_names(arm["body"], ib, out)


def _members_free_names(members: Sequence[Mapping[str, Any]]) -> set[str]:
    out: set[str] = set()
    bound: set[str] = set()

    def walk_tail(tail: Mapping[str, Any] | None) -> None:
        if tail is None:
            return
        if tail.get("t") == "inline":
            for p in tail.get("template", ()):
                if p.get("k") == "expr":
                    _collect_free_names(p["expr"], bound, out)
        elif tail.get("t") == "ref":
            for arg in tail.get("args", ()):
                _collect_free_names(arg, bound, out)

    def walk(mems: Sequence[Mapping[str, Any]]) -> None:
        for mem in mems:
            mk = mem.get("m")
            if mk in ("defaulted", "derived", "hidden") and mem.get("expr") is not None:
                _collect_free_names(mem["expr"], bound, out)
            elif mk == "assert":
                _collect_free_names(mem["cond"], bound, out)
                walk_tail(mem.get("tail"))
            elif mk == "when":
                _collect_free_names(mem["cond"], bound, out)
                walk(mem.get("body", ()))

    walk(members)
    return out


def _rewrite_type_refs(ty: dict[str, Any], rename: Mapping[str, str]) -> dict[str, Any]:
    tk = ty.get("k")
    if tk == "array":
        out = dict(ty)
        out["elem"] = _rewrite_type_refs(ty["elem"], rename)
        return out
    if tk == "map":
        return {
            "k": "map",
            "key": _rewrite_type_refs(ty["key"], rename),
            "val": _rewrite_type_refs(ty["val"], rename),
        }
    if tk in ("union", "isect"):
        return {"k": tk, "arms": [_rewrite_type_refs(a, rename) for a in ty.get("arms", ())]}
    if tk == "func":
        return {
            "k": "func",
            "params": [_rewrite_type_refs(p, rename) for p in ty.get("params", ())],
            "ret": _rewrite_type_refs(ty["ret"], rename),
        }
    if tk == "record":
        return {
            "k": "record",
            "members": [_rewrite_member_type_refs(m, rename) for m in ty.get("members", ())],
            "open": bool(ty.get("open")),
        }
    if tk == "named":
        nm = str(ty["name"])
        out = {
            "k": "named",
            "name": rename.get(nm, nm),
            "args": [_rewrite_type_refs(a, rename) for a in ty.get("args", ())],
        }
        if ty.get("preds") is not None:
            out["preds"] = list(ty["preds"])
        if ty.get("ext") is not None:
            out["ext"] = _rewrite_type_refs(ty["ext"], rename)
        return out
    return dict(ty)


def _rewrite_member_type_refs(mem: dict[str, Any], rename: Mapping[str, str]) -> dict[str, Any]:
    out = dict(mem)
    mk = mem.get("m")
    if mk in ("required", "optional", "defaulted", "context"):
        out["type"] = _rewrite_type_refs(mem["type"], rename)
    elif mk in ("derived", "hidden"):
        if mem.get("type") is not None:
            out["type"] = _rewrite_type_refs(mem["type"], rename)
    elif mk == "when":
        out["body"] = [_rewrite_member_type_refs(b, rename) for b in mem.get("body", ())]
    return out


# ---------------- Identity Validation & Topological Ordering ----------------


def _is_eligible_key_scalar_ir(
    ty: dict[str, Any], types: Mapping[str, dict[str, Any]], seen: set[str] | None = None
) -> bool:
    visited = seen if seen is not None else set()
    tk = ty.get("k")
    if tk == "prim":
        return ty.get("name") in ("string", "int", "uint", "bool")
    if tk == "lit":
        return ty.get("value", {}).get("k") in ("string", "int", "bool")
    if tk == "pattern":
        return True
    if tk == "range":
        return ty.get("lo", {}).get("k") == "int" or ty.get("hi", {}).get("k") == "int"
    if tk == "union":
        arms = ty.get("arms", ())
        return bool(arms) and all(_is_eligible_key_scalar_ir(a, types, visited) for a in arms)
    if tk == "named":
        nm = str(ty.get("name", ""))
        if nm in ("ref", "quantity"):
            return False
        if nm in ("string", "int", "uint", "bool"):
            return True
        if nm in visited:
            return False
        visited.add(nm)
        target = types.get(nm)
        return target is not None and _is_eligible_key_scalar_ir(target, types, visited)
    return False


def _is_union_scalar_key(ty: dict[str, Any], types: Mapping[str, dict[str, Any]]) -> bool:
    base = _resolve_base_ir_type(ty, types)
    if base is None or base.get("k") != "union":
        return False
    kinds: set[str] = set()
    for a in base.get("arms", ()):
        if _is_int_like_ir(a, types):
            kinds.add("int")
        elif _is_string_like_ir(a, types):
            kinds.add("str")
        elif _is_prim_ir(a, "bool", types):
            kinds.add("bool")
    return len(kinds) > 1


def _is_numeric_or_quantity_ir(ty: dict[str, Any], types: Mapping[str, dict[str, Any]]) -> bool:
    if _is_int_like_ir(ty, types) or _is_float_like_ir(ty, types):
        return True
    base = _resolve_base_ir_type(ty, types)
    return base is not None and base.get("k") == "named" and base.get("name") == "quantity"


def _push_compile_err(issues: list[dict[str, Any]], msg: str, path: str) -> None:
    issues.append(_make_issue("compile", "error", msg, path, code="E4001"))


def _validate_and_order_identities(
    identities: Sequence[Mapping[str, Any]], types: Mapping[str, dict[str, Any]]
) -> tuple[dict[str, dict[str, Any]], list[str], list[dict[str, Any]]]:
    specs: dict[str, dict[str, Any]] = {}
    issues: list[dict[str, Any]] = []
    declared_types = {str(i["type"]) for i in identities}

    for idx, id_spec in enumerate(identities):
        et = str(id_spec["type"])
        if et in specs:
            _push_compile_err(
                issues,
                f"duplicate identity declaration for type '{et}'",
                f"$.identities[{idx}]",
            )
            continue
        target_ty = types.get(et)
        found, members, _ = (
            _collect_record_members_from_ir_type(target_ty, types)
            if target_ty is not None
            else (False, {}, False)
        )
        if target_ty is None or not found:
            _push_compile_err(
                issues,
                f"identity target '{et}' must name a record type in state_model",
                f"$.identities[{idx}].type",
            )
            continue

        ref_deps: dict[str, str] = {}
        scalar_tags_needed: dict[str, bool] = {}
        valid = True
        for kf in id_spec["key"]:
            mem = members.get(kf)
            if mem is None:
                _push_compile_err(
                    issues,
                    f"identity key field '{kf}' does not exist on '{et}'",
                    f"$.identities[{idx}].key",
                )
                valid = False
                continue
            if mem["kind"] not in ("required", "defaulted", "derived"):
                _push_compile_err(
                    issues,
                    f"identity key field '{et}.{kf}' cannot be {mem['kind']}",
                    f"$.identities[{idx}].key",
                )
                valid = False
                continue
            m_ty = mem.get("type")
            if m_ty is None:
                _push_compile_err(
                    issues,
                    f"identity key field '{et}.{kf}' must have an explicit scalar or ref type",
                    f"$.identities[{idx}].key",
                )
                valid = False
                continue
            ref_target = _find_ref_target_type_name(m_ty, types)
            if ref_target is not None:
                if ref_target not in declared_types:
                    _push_compile_err(
                        issues,
                        (
                            f"identity key ref '{et}.{kf}' targets '{ref_target}' "
                            "which has no declared identity"
                        ),
                        f"$.identities[{idx}].key",
                    )
                    valid = False
                else:
                    ref_deps[kf] = ref_target
            elif not _is_eligible_key_scalar_ir(m_ty, types):
                _push_compile_err(
                    issues,
                    (
                        f"identity key field '{et}.{kf}' must be a non-float, "
                        "non-nullable scalar or ref to a keyed entity"
                    ),
                    f"$.identities[{idx}].key",
                )
                valid = False
            else:
                scalar_tags_needed[kf] = _is_union_scalar_key(m_ty, types)

        if valid:
            sep = id_spec.get("separator")
            specs[et] = {
                "entity_type": et,
                "key_fields": list(id_spec["key"]),
                "scope": str(id_spec["scope"]),
                "separator": str(sep) if sep is not None else "/",
                "ref_deps": ref_deps,
                "scalar_tags_needed": scalar_tags_needed,
            }

    state: dict[str, int] = {}
    order: list[str] = []

    def visit(t_name: str, stack: list[str]) -> None:
        st = state.get(t_name, 0)
        if st == 2:
            return
        if st == 1:
            idx = stack.index(t_name) if t_name in stack else 0
            cyc = [*stack[idx:], t_name]
            _push_compile_err(
                issues,
                f"cyclic identity key dependency: {' -> '.join(cyc)}",
                "$.identities",
            )
            return
        state[t_name] = 1
        stack.append(t_name)
        spec = specs.get(t_name)
        if spec is not None:
            for dep in spec["ref_deps"].values():
                visit(dep, stack)
        stack.pop()
        state[t_name] = 2
        order.append(t_name)

    for nm in specs:
        visit(nm, [])

    return specs, order, issues


# ---------------- Snapshot Entity Indexing ----------------


def _encode_tagged_key_part(val: Mapping[str, Any]) -> str:
    vk = val.get("k")
    if vk == "string":
        return f"str:{val['v']}"
    if vk == "int":
        return f"int:{val['v']}"
    if vk == "bool":
        return f"bool:{'true' if val['v'] else 'false'}"
    if vk == "float":
        return f"flt:{canonical_float(float(val['v']))}"
    if vk == "null":
        return "null"
    return core_value_to_json(dict(val))


def _encode_bare_key_part(val: Mapping[str, Any]) -> str:
    vk = val.get("k")
    if vk == "string":
        return str(val["v"])
    if vk == "int":
        return str(val["v"])
    if vk == "bool":
        return "true" if val["v"] else "false"
    return _encode_tagged_key_part(val)


def _strip_synthetic_ref_root(raw_ref: str) -> str:
    for prefix in ("before", "after", "__next", "$.state", "$.__value"):
        if raw_ref == prefix:
            return "$"
        if raw_ref.startswith(f"{prefix}.") or raw_ref.startswith(f"{prefix}["):
            return "$" + raw_ref[len(prefix) :]
    return raw_ref


def _collect_entity_occurrences(
    val: dict[str, Any],
    ty: dict[str, Any] | None,
    types: Mapping[str, dict[str, Any]],
    id_types: set[str],
    segs: list[Any],
    parent_occ_path: str | None,
    parent_container_path: str,
    depth: int,
    out: list[dict[str, Any]],
) -> None:
    if ty is None:
        return
    tk = ty.get("k")
    if tk == "named":
        nm = str(ty["name"])
        if nm in ("ref", "quantity"):
            return
        cur_path = path_str(segs, None)
        next_parent = parent_occ_path
        if nm in id_types and val.get("k") == "object":
            out.append(
                {
                    "entity_type": nm,
                    "segs": list(segs),
                    "path": cur_path,
                    "val": val,
                    "ty": ty,
                    "parent_path": parent_occ_path,
                    "parent_fallback_path": parent_container_path,
                    "depth": depth,
                }
            )
            next_parent = cur_path
            target = types.get(nm)
            if target is not None:
                _collect_entity_occurrences(
                    val,
                    target,
                    types,
                    id_types,
                    segs,
                    next_parent,
                    parent_container_path,
                    depth + 1,
                    out,
                )
            return
        target = types.get(nm)
        if target is not None:
            _collect_entity_occurrences(
                val,
                target,
                types,
                id_types,
                segs,
                next_parent,
                parent_container_path,
                depth + 1,
                out,
            )
        return
    if tk == "union":
        arm = _unwrap_union_for_value(val, ty, types)
        if arm is not None:
            _collect_entity_occurrences(
                val,
                arm,
                types,
                id_types,
                segs,
                parent_occ_path,
                parent_container_path,
                depth,
                out,
            )
        return
    if tk in ("isect", "record"):
        if val.get("k") != "object":
            return
        found, members, _ = _collect_record_members_from_ir_type(ty, types)
        if not found:
            return
        cur_path = path_str(segs, None)
        for ek, ev in val.get("entries", ()):
            mem = members.get(ek)
            if mem is not None and mem.get("type") is not None:
                _collect_entity_occurrences(
                    ev,
                    mem["type"],
                    types,
                    id_types,
                    [*segs, str(ek)],
                    parent_occ_path,
                    cur_path,
                    depth + 1,
                    out,
                )
        return
    if tk == "array" and val.get("k") == "array":
        cur_path = path_str(segs, None)
        elem = ty["elem"]
        for i, item in enumerate(val.get("items", ())):
            _collect_entity_occurrences(
                item,
                elem,
                types,
                id_types,
                [*segs, i],
                parent_occ_path,
                cur_path,
                depth + 1,
                out,
            )
        return
    if tk == "map" and val.get("k") == "object":
        cur_path = path_str(segs, None)
        mval = ty["val"]
        for mk, mv in val.get("entries", ()):
            _collect_entity_occurrences(
                mv,
                mval,
                types,
                id_types,
                [*segs, Key(str(mk))],
                parent_occ_path,
                cur_path,
                depth + 1,
                out,
            )


def _index_entities(
    snapshot: dict[str, Any],
    root_type: dict[str, Any],
    types: Mapping[str, dict[str, Any]],
    specs: Mapping[str, Mapping[str, Any]],
    topo_order: Sequence[str],
    contract_name: str,
    phase: str,
) -> dict[str, Any]:
    by_type: dict[str, dict[str, dict[str, Any]]] = {t: {} for t in topo_order}
    by_path: dict[str, dict[str, Any]] = {}
    duplicates: list[dict[str, Any]] = []
    if not topo_order:
        return {"by_type": by_type, "by_path": by_path, "duplicates": duplicates}

    id_types = set(topo_order)
    raw_occs: list[dict[str, Any]] = []
    _collect_entity_occurrences(snapshot, root_type, types, id_types, ["$"], None, "$", 0, raw_occs)

    rank_map = {t: idx for idx, t in enumerate(topo_order)}

    def cmp_ranked(a: Mapping[str, Any], b: Mapping[str, Any]) -> int:
        ra = rank_map.get(str(a["entity_type"]), 0)
        rb = rank_map.get(str(b["entity_type"]), 0)
        if ra != rb:
            return -1 if ra < rb else 1
        if a["depth"] != b["depth"]:
            return -1 if a["depth"] < b["depth"] else 1
        return cmp_path(a["segs"], b["segs"])

    sorted_occs = sorted(raw_occs, key=functools.cmp_to_key(cmp_ranked))
    occ_by_path: dict[str, dict[str, Any]] = {}
    scope_prefix_for = "before" if phase == "before_state" else "after"

    for occ in sorted_occs:
        if occ["val"].get("k") != "object":
            continue
        t_name = str(occ["entity_type"])
        spec = specs.get(t_name)
        if spec is None:
            continue
        entry_map = {str(k): v for k, v in occ["val"].get("entries", ())}
        key_fields: Sequence[str] = spec["key_fields"]
        local_parts: list[str] = []

        if len(key_fields) == 1:
            kf = key_fields[0]
            kv = entry_map.get(kf)
            ref_target = spec["ref_deps"].get(kf)
            if ref_target and kv is not None and kv.get("k") == "string":
                raw_norm = _strip_synthetic_ref_root(str(kv["v"]))
                target_ent = occ_by_path.get(raw_norm)
                local_parts.append(target_ent["key"] if target_ent is not None else raw_norm)
            elif kv is not None:
                tagged = bool(spec["scalar_tags_needed"].get(kf, False))
                local_parts.append(
                    _encode_tagged_key_part(kv) if tagged else _encode_bare_key_part(kv)
                )
            else:
                local_parts.append("")
            local_key = local_parts[0]
        else:
            for kf in key_fields:
                kv = entry_map.get(kf)
                ref_target = spec["ref_deps"].get(kf)
                if ref_target and kv is not None and kv.get("k") == "string":
                    raw_norm = _strip_synthetic_ref_root(str(kv["v"]))
                    target_ent = occ_by_path.get(raw_norm)
                    local_parts.append(
                        f"ref:{target_ent['key'] if target_ent is not None else raw_norm}"
                    )
                elif kv is not None:
                    local_parts.append(_encode_tagged_key_part(kv))
                else:
                    local_parts.append("")
            local_key = "[" + ",".join(json_str(p) for p in local_parts) + "]"

        effective_key = local_key
        scope_key = "__universe__"
        if spec["scope"] == "parent":
            pp = occ["parent_path"]
            parent_indexed = occ_by_path.get(pp) if pp is not None else None
            parent_prefix = (
                parent_indexed["key"]
                if parent_indexed is not None
                else str(occ["parent_fallback_path"])
            )
            scope_key = parent_prefix
            effective_key = f"{parent_prefix}{spec['separator']}{local_key}"

        indexed = {
            "entity_type": t_name,
            "type": t_name,
            "key": effective_key,
            "local_key": local_key,
            "segs": occ["segs"],
            "path": occ["path"],
            "scope_key": scope_key,
            "raw_value": occ["val"],
            "ty": occ["ty"],
            "parent_path": occ["parent_path"],
        }

        t_map = by_type[t_name]
        existing = t_map.get(effective_key)
        if existing is not None:
            path_scoped = _scope_path_from_decl_path(scope_prefix_for, occ["path"])
            duplicates.append(
                _make_issue(
                    "identity",
                    "error",
                    (
                        f"duplicate entity identity for '{t_name}' key "
                        f"{json_str(effective_key)} (conflicts with {existing['path']})"
                    ),
                    path_scoped,
                    occ["path"],
                    code="E6001",
                    issue_id=f"{contract_name}.{t_name}.__unique_identity",
                    before_path=existing["path"],
                    after_path=occ["path"],
                    entity={"type": t_name, "key": effective_key},
                )
            )
        else:
            t_map[effective_key] = indexed
        by_path[occ["path"]] = indexed
        occ_by_path[occ["path"]] = indexed

    return {
        "by_type": by_type,
        "by_path": by_path,
        "duplicates": _sort_transition_issues(duplicates),
    }


# ---------------- Structural + Identity-Aware State Diff ----------------


def _semantic_core_eq(
    a: dict[str, Any],
    b: dict[str, Any],
    ty: dict[str, Any] | None,
    types: Mapping[str, dict[str, Any]],
    a_by_path: Mapping[str, dict[str, Any]],
    b_by_path: Mapping[str, dict[str, Any]],
) -> bool:
    if ty is not None:
        base = _resolve_base_ir_type(ty, types)
        if base is not None:
            if base.get("k") == "named" and base.get("name") == "ref":
                if a.get("k") == "string" and b.get("k") == "string":
                    ea = a_by_path.get(_strip_synthetic_ref_root(str(a["v"])))
                    eb = b_by_path.get(_strip_synthetic_ref_root(str(b["v"])))
                    if ea is not None and eb is not None:
                        return ea["entity_type"] == eb["entity_type"] and ea["key"] == eb["key"]
                    return a["v"] == b["v"]
                return a == b
            if base.get("k") == "union":
                arm_a = _unwrap_union_for_value(a, base, types)
                arm_b = _unwrap_union_for_value(b, base, types)
                if arm_a is not None and arm_b is not None:
                    return _semantic_core_eq(a, b, arm_a, types, a_by_path, b_by_path)
    ak = a.get("k")
    bk = b.get("k")
    if ak == "null" and bk == "null":
        return True
    if ak == "bool" and bk == "bool":
        return bool(a["v"]) == bool(b["v"])
    if ak == "int" and bk == "int":
        return int(a["v"]) == int(b["v"])
    if ak == "float" and bk == "float":
        return float(a["v"]) == float(b["v"])
    if ak == "string" and bk == "string":
        return str(a["v"]) == str(b["v"])
    if ak == "array" and bk == "array":
        ia = a.get("items", ())
        ib = b.get("items", ())
        if len(ia) != len(ib):
            return False
        elem_ty = None
        if ty is not None:
            base = _resolve_base_ir_type(ty, types)
            if base is not None and base.get("k") == "array":
                elem_ty = base["elem"]
        return all(
            _semantic_core_eq(xa, xb, elem_ty, types, a_by_path, b_by_path)
            for xa, xb in zip(ia, ib, strict=True)
        )
    if ak == "object" and bk == "object":
        ma = {str(k): v for k, v in a.get("entries", ())}
        mb = {str(k): v for k, v in b.get("entries", ())}
        if len(ma) != len(mb):
            return False
        m_val_ty: dict[str, Any] | None = None
        rec_members: dict[str, dict[str, Any]] | None = None
        if ty is not None:
            base = _resolve_base_ir_type(ty, types)
            if base is not None and base.get("k") == "map":
                m_val_ty = base["val"]
            else:
                ok, mems, _ = _collect_record_members_from_ir_type(ty, types)
                if ok:
                    rec_members = mems
        for k, va in ma.items():
            vb = mb.get(k)
            if vb is None:
                return False
            fty = (
                m_val_ty
                if m_val_ty is not None
                else (rec_members[k].get("type") if rec_members and k in rec_members else None)
            )
            if not _semantic_core_eq(va, vb, fty, types, a_by_path, b_by_path):
                return False
        return True
    return False


def _normalize_core_value_for_identity_diff(
    val: dict[str, Any],
    ty: dict[str, Any] | None,
    types: Mapping[str, dict[str, Any]],
    by_path: Mapping[str, Mapping[str, Any]],
    skip_derived: bool,
) -> dict[str, Any]:
    if ty is None:
        return val
    tk = ty.get("k")
    if tk == "named":
        nm = str(ty["name"])
        if nm == "ref":
            if val.get("k") == "string":
                norm = _strip_synthetic_ref_root(str(val["v"]))
                target = by_path.get(norm)
                if target is not None:
                    return {
                        "k": "object",
                        "entries": [
                            ("__id_ref", {"k": "bool", "v": True}),
                            ("type", {"k": "string", "v": target["entity_type"]}),
                            ("key", {"k": "string", "v": target["key"]}),
                        ],
                    }
                return {
                    "k": "object",
                    "entries": [
                        ("__raw_ref", {"k": "bool", "v": True}),
                        ("path", {"k": "string", "v": norm}),
                    ],
                }
            return val
        if nm == "quantity":
            return val
        return _normalize_core_value_for_identity_diff(
            val, types.get(nm), types, by_path, skip_derived
        )
    if tk == "union":
        if val.get("k") == "string":
            arms = ty.get("arms", ())
            has_ref = any(
                (a.get("k") == "named" and a.get("name") == "ref")
                or _find_ref_target_type_name(a, types) is not None
                for a in arms
            )
            if has_ref:
                norm = _strip_synthetic_ref_root(str(val["v"]))
                target = by_path.get(norm)
                if target is not None:
                    return {
                        "k": "object",
                        "entries": [
                            ("__id_ref", {"k": "bool", "v": True}),
                            ("type", {"k": "string", "v": target["entity_type"]}),
                            ("key", {"k": "string", "v": target["key"]}),
                        ],
                    }
        arm = _unwrap_union_for_value(val, ty, types)
        if arm is not None:
            return _normalize_core_value_for_identity_diff(val, arm, types, by_path, skip_derived)
        return val
    if tk == "array" and val.get("k") == "array":
        elem = ty["elem"]
        return {
            "k": "array",
            "items": [
                _normalize_core_value_for_identity_diff(it, elem, types, by_path, skip_derived)
                for it in val.get("items", ())
            ],
        }
    if tk == "map" and val.get("k") == "object":
        mval = ty["val"]
        return {
            "k": "object",
            "entries": [
                (k, _normalize_core_value_for_identity_diff(v, mval, types, by_path, skip_derived))
                for k, v in val.get("entries", ())
            ],
        }
    if tk in ("record", "isect") and val.get("k") == "object":
        ok, mems, _ = _collect_record_members_from_ir_type(ty, types)
        if not ok:
            return val
        entries: list[tuple[str, dict[str, Any]]] = []
        for k, v in val.get("entries", ()):
            ks = str(k)
            mem = mems.get(ks)
            kind = mem["kind"] if mem is not None else None
            if kind == "hidden" or (skip_derived and kind == "derived"):
                continue
            fty = mem.get("type") if mem is not None else None
            entries.append(
                (ks, _normalize_core_value_for_identity_diff(v, fty, types, by_path, skip_derived))
            )
        return {"k": "object", "entries": entries}
    return val


def _diff_entity_fields(
    b_ent: Mapping[str, Any],
    a_ent: Mapping[str, Any],
    types: Mapping[str, dict[str, Any]],
    b_by_path: Mapping[str, dict[str, Any]],
    a_by_path: Mapping[str, dict[str, Any]],
) -> list[str]:
    if b_ent["raw_value"].get("k") != "object" or a_ent["raw_value"].get("k") != "object":
        return []
    bm = {str(k): v for k, v in b_ent["raw_value"].get("entries", ())}
    am = {str(k): v for k, v in a_ent["raw_value"].get("entries", ())}
    ok, mems, _ = _collect_record_members_from_ir_type(b_ent["ty"], types)
    ordered_keys = list(bm.keys())
    for k in am:
        if k not in bm:
            ordered_keys.append(k)
    changed: list[str] = []
    for k in ordered_keys:
        if ok and k in mems and mems[k]["kind"] == "hidden":
            continue
        bv = bm.get(k)
        av = am.get(k)
        if bv is None and av is None:
            continue
        if bv is None or av is None:
            changed.append(k)
            continue
        fty = mems[k].get("type") if ok and k in mems else None
        nb = _normalize_core_value_for_identity_diff(bv, fty, types, b_by_path, False)
        na = _normalize_core_value_for_identity_diff(av, fty, types, a_by_path, False)
        if _canonical_core_value_to_json(nb) != _canonical_core_value_to_json(na):
            changed.append(k)
    return changed


def _compute_state_diff_from_indexed(
    before_hash: str,
    after_hash: str,
    before_idx: Mapping[str, Any],
    after_idx: Mapping[str, Any],
    topo_order: Sequence[str],
    types: Mapping[str, dict[str, Any]],
    issues: list[dict[str, Any]],
) -> dict[str, Any]:
    by_type: dict[str, dict[str, list[dict[str, Any]]]] = {}
    changes: list[dict[str, Any]] = []

    for t_name in topo_order:
        b_map = before_idx["by_type"].get(t_name, {})
        a_map = after_idx["by_type"].get(t_name, {})
        group: dict[str, list[dict[str, Any]]] = {
            "added": [],
            "removed": [],
            "moved": [],
            "modified": [],
            "unchanged": [],
        }
        all_keys = sorted(set(b_map.keys()) | set(a_map.keys()))
        for key in all_keys:
            b_ent = b_map.get(key)
            a_ent = a_map.get(key)
            if b_ent is None and a_ent is not None:
                item = {
                    "type": t_name,
                    "key": key,
                    "status": "added",
                    "moved": False,
                    "modified": False,
                    "after_path": a_ent["path"],
                    "modified_fields": [],
                }
                changes.append(item)
                group["added"].append(dict(item))
            elif b_ent is not None and a_ent is None:
                item = {
                    "type": t_name,
                    "key": key,
                    "status": "removed",
                    "moved": False,
                    "modified": False,
                    "before_path": b_ent["path"],
                    "modified_fields": [],
                }
                changes.append(item)
                group["removed"].append(dict(item))
            elif b_ent is not None and a_ent is not None:
                moved = b_ent["path"] != a_ent["path"]
                mod_fields = _diff_entity_fields(
                    b_ent, a_ent, types, before_idx["by_path"], after_idx["by_path"]
                )
                modified = bool(mod_fields)
                if moved and modified:
                    status = "moved_and_modified"
                elif moved:
                    status = "moved"
                elif modified:
                    status = "modified"
                else:
                    status = "unchanged"
                item = {
                    "type": t_name,
                    "key": key,
                    "status": status,
                    "moved": moved,
                    "modified": modified,
                    "before_path": b_ent["path"],
                    "after_path": a_ent["path"],
                    "modified_fields": mod_fields,
                }
                if moved:
                    group["moved"].append(dict(item))
                if modified:
                    group["modified"].append(dict(item))
                if moved or modified:
                    changes.append(item)
                else:
                    group["unchanged"].append(dict(item))
        by_type[t_name] = group

    sorted_iss = _sort_transition_issues(issues)
    stuttering = before_hash == after_hash
    return {
        "ok": not _has_error_issues(sorted_iss),
        "stuttering": stuttering,
        "has_changes": not stuttering,
        "before_hash": before_hash,
        "after_hash": after_hash,
        "by_type": by_type,
        "changes": changes,
        "issues": sorted_iss,
    }


def _rewrite_ref_string_root(raw_ref: str, root_replacement: str) -> str:
    raw = _strip_synthetic_ref_root(raw_ref)
    if raw == "$":
        return root_replacement
    if raw.startswith("$.") or raw.startswith("$["):
        return root_replacement + raw[1:]
    return raw


def _build_projected_core_value(
    val: dict[str, Any],
    ty: dict[str, Any] | None,
    types: Mapping[str, dict[str, Any]],
    by_path: Mapping[str, Mapping[str, Any]],
    root_replacement: str,
    include_key_helpers: bool,
) -> dict[str, Any]:
    if ty is None:
        return val
    base = _resolve_base_ir_type(ty, types)
    if base is None:
        return val
    bk = base.get("k")
    if bk == "union":
        if val.get("k") == "string":
            has_ref = any(
                _find_ref_target_type_name(a, types) is not None
                or (a.get("k") == "named" and a.get("name") == "ref")
                for a in base.get("arms", ())
            )
            if has_ref:
                return {
                    "k": "string",
                    "v": _rewrite_ref_string_root(str(val["v"]), root_replacement),
                }
        arm = _unwrap_union_for_value(val, base, types)
        if arm is not None:
            return _build_projected_core_value(
                val, arm, types, by_path, root_replacement, include_key_helpers
            )
        return val
    if bk == "named" and base.get("name") == "ref" and val.get("k") == "string":
        return {"k": "string", "v": _rewrite_ref_string_root(str(val["v"]), root_replacement)}
    if bk == "array" and val.get("k") == "array":
        elem = base["elem"]
        return {
            "k": "array",
            "items": [
                _build_projected_core_value(
                    it, elem, types, by_path, root_replacement, include_key_helpers
                )
                for it in val.get("items", ())
            ],
        }
    if bk == "map" and val.get("k") == "object":
        mval = base["val"]
        return {
            "k": "object",
            "entries": [
                (
                    ek,
                    _build_projected_core_value(
                        ev, mval, types, by_path, root_replacement, include_key_helpers
                    ),
                )
                for ek, ev in val.get("entries", ())
            ],
        }
    if bk in ("record", "isect", "named") and val.get("k") == "object":
        found, members, _ = _collect_record_members_from_ir_type(ty, types)
        if not found:
            return val
        out: list[tuple[str, dict[str, Any]]] = []
        val_map = {str(ek): ev for ek, ev in val.get("entries", ())}
        for ek, ev in val.get("entries", ()):
            mem = members.get(ek)
            if mem is not None and mem["kind"] == "hidden":
                continue
            out.append(
                (
                    ek,
                    _build_projected_core_value(
                        ev,
                        mem.get("type") if mem else None,
                        types,
                        by_path,
                        root_replacement,
                        include_key_helpers,
                    ),
                )
            )
        if include_key_helpers:
            for fname, mem in members.items():
                if mem["kind"] not in ("required", "optional", "defaulted"):
                    continue
                fty = mem.get("type")
                if fty is None:
                    continue
                f_base = _resolve_base_ir_type(fty, types)
                if f_base is None:
                    continue
                raw_field_val = val_map.get(fname)
                is_single_ref = (
                    (f_base.get("k") == "named" and f_base.get("name") == "ref")
                    or _find_ref_target_type_name(f_base, types) is not None
                    or (
                        f_base.get("k") == "union"
                        and any(
                            _find_ref_target_type_name(a, types) is not None
                            for a in f_base.get("arms", ())
                        )
                    )
                )
                if is_single_ref:
                    key_val: dict[str, Any] = {"k": "null"}
                    if raw_field_val is not None and raw_field_val.get("k") == "string":
                        ent = by_path.get(_strip_synthetic_ref_root(str(raw_field_val["v"])))
                        if ent is not None:
                            key_val = {"k": "string", "v": ent["key"]}
                    out.append((f"{fname}__key", key_val))
                elif f_base.get("k") == "array" and (
                    _find_ref_target_type_name(f_base["elem"], types) is not None
                ):
                    items: list[dict[str, Any]] = []
                    if raw_field_val is not None and raw_field_val.get("k") == "array":
                        for ev in raw_field_val.get("items", ()):
                            if ev.get("k") == "string":
                                ent = by_path.get(_strip_synthetic_ref_root(str(ev["v"])))
                                if ent is not None:
                                    items.append({"k": "string", "v": ent["key"]})
                    out.append((f"{fname}__keys", {"k": "array", "items": items}))
                elif f_base.get("k") == "map" and (
                    _find_ref_target_type_name(f_base["val"], types) is not None
                ):
                    kv: list[tuple[str, dict[str, Any]]] = []
                    if raw_field_val is not None and raw_field_val.get("k") == "object":
                        for mk, mv_val in raw_field_val.get("entries", ()):
                            if mv_val.get("k") == "string":
                                ent = by_path.get(_strip_synthetic_ref_root(str(mv_val["v"])))
                                if ent is not None:
                                    kv.append((str(mk), {"k": "string", "v": ent["key"]}))
                    out.append((f"{fname}__keys", {"k": "object", "entries": kv}))
        return {"k": "object", "entries": out}
    return val


def _build_entities_map_core_value(
    idx: Mapping[str, Any],
    topo_order: Sequence[str],
    types: Mapping[str, dict[str, Any]],
    root_replacement: str,
) -> dict[str, Any]:
    top: list[tuple[str, dict[str, Any]]] = []
    for t_name in topo_order:
        map_entries: list[tuple[str, dict[str, Any]]] = []
        t_map = idx["by_type"].get(t_name, {})
        for key, ent in t_map.items():
            map_entries.append(
                (
                    key,
                    _build_projected_core_value(
                        ent["raw_value"],
                        ent["ty"],
                        types,
                        idx["by_path"],
                        root_replacement,
                        True,
                    ),
                )
            )
        top.append((t_name, {"k": "object", "entries": map_entries}))
    return {"k": "object", "entries": top}


def _prepare_candidate_for_state_model(
    val: dict[str, Any], ty: dict[str, Any] | None, types: Mapping[str, dict[str, Any]]
) -> dict[str, Any]:
    if ty is None:
        return val
    tk = ty.get("k")
    if tk == "named":
        nm = str(ty["name"])
        if nm == "ref":
            return (
                cv.str(_strip_synthetic_ref_root(str(val["v"])))
                if val.get("k") == "string"
                else val
            )
        if nm == "quantity":
            return val
        target = types.get(nm)
        return _prepare_candidate_for_state_model(val, target, types) if target is not None else val
    if tk == "union":
        if val.get("k") == "string":
            has_ref = any(
                _find_ref_target_type_name(a, types) is not None
                or (a.get("k") == "named" and a.get("name") == "ref")
                for a in ty.get("arms", ())
            )
            if has_ref:
                return cv.str(_strip_synthetic_ref_root(str(val["v"])))
        arm = _unwrap_union_for_value(val, ty, types)
        return _prepare_candidate_for_state_model(val, arm, types) if arm is not None else val
    if tk == "array" and val.get("k") == "array":
        elem = ty["elem"]
        return {
            "k": "array",
            "items": [
                _prepare_candidate_for_state_model(it, elem, types) for it in val.get("items", ())
            ],
        }
    if tk == "map" and val.get("k") == "object":
        mval = ty["val"]
        return {
            "k": "object",
            "entries": [
                (ek, _prepare_candidate_for_state_model(ev, mval, types))
                for ek, ev in val.get("entries", ())
            ],
        }
    if tk in ("record", "isect") and val.get("k") == "object":
        found, members, _ = _collect_record_members_from_ir_type(ty, types)
        if not found:
            return val
        out: list[tuple[str, dict[str, Any]]] = []
        for ek, ev in val.get("entries", ()):
            mem = members.get(ek)
            if mem is not None and mem["kind"] in ("derived", "hidden"):
                continue
            out.append(
                (
                    ek,
                    _prepare_candidate_for_state_model(ev, mem.get("type") if mem else None, types),
                )
            )
        return {"k": "object", "entries": out}
    return val


def _diff_to_core_value(diff: Mapping[str, Any], topo_order: Sequence[str]) -> dict[str, Any]:
    entries: list[tuple[str, dict[str, Any]]] = [
        ("stuttering", {"k": "bool", "v": bool(diff["stuttering"])}),
        ("has_changes", {"k": "bool", "v": bool(diff["has_changes"])}),
        ("before_hash", {"k": "string", "v": str(diff["before_hash"])}),
        ("after_hash", {"k": "string", "v": str(diff["after_hash"])}),
    ]
    for t_name in topo_order:
        grp = diff["by_type"].get(t_name, {})

        def keys_arr(items: Sequence[Mapping[str, Any]]) -> dict[str, Any]:
            return {"k": "array", "items": [{"k": "string", "v": str(x["key"])} for x in items]}

        entries.append(
            (
                t_name,
                {
                    "k": "object",
                    "entries": [
                        ("added", keys_arr(grp.get("added", ()))),
                        ("removed", keys_arr(grp.get("removed", ()))),
                        ("moved", keys_arr(grp.get("moved", ()))),
                        ("modified", keys_arr(grp.get("modified", ()))),
                        ("unchanged", keys_arr(grp.get("unchanged", ()))),
                    ],
                },
            )
        )
    return {"k": "object", "entries": entries}


# ---------------- Cross-state View Types & Model Normalization ----------------


def _rt_to_ir_type(rt: Mapping[str, Any]) -> dict[str, Any] | None:
    rk = rt.get("k")
    if rk == "prim":
        return {"k": "prim", "name": str(rt["name"])}
    if rk == "lit":
        v = rt.get("val")
        if v is None:
            return {"k": "lit", "value": {"k": "null"}}
        if is_bool(v):
            return {"k": "lit", "value": {"k": "bool", "v": v}}
        if is_int(v):
            return {"k": "lit", "value": {"k": "int", "v": str(v)}}
        if is_float(v):
            try:
                return {"k": "lit", "value": {"k": "float", "v": canonical_float(v)}}
            except Exception:
                return None
        if is_str(v):
            return {"k": "lit", "value": {"k": "string", "v": v}}
        return None
    if rk == "arr":
        elem = _rt_to_ir_type(rt["elem"])
        return {"k": "array", "elem": elem, "excl": False} if elem is not None else None
    if rk == "map":
        kt = _rt_to_ir_type(rt["key"])
        vt = _rt_to_ir_type(rt["val"])
        return {"k": "map", "key": kt, "val": vt} if kt is not None and vt is not None else None
    if rk == "ref":
        tgt = _rt_to_ir_type(rt["target"])
        return {"k": "named", "name": "ref", "args": [tgt]} if tgt is not None else None
    if rk == "union":
        arms = [_rt_to_ir_type(a) for a in rt.get("arms", ())]
        if any(a is None for a in arms):
            return None
        return {"k": "union", "arms": [a for a in arms if a is not None]}
    if rk == "rec":
        rname = rt.get("name")
        if isinstance(rname, str) and rname:
            return {"k": "named", "name": rname, "args": []}
        return None
    return None


def _resolve_derived_field_type_from_model(
    model: CompiledModel, rec_name: str | None, field_name: str
) -> dict[str, Any] | None:
    if not rec_name:
        return None
    ast = {"k": "named", "name": rec_name, "args": []}
    try:
        rt = model._linked_entry.env.resolve(ast, None)
    except Exception:
        return None
    if rt.get("k") != "rec":
        return None
    for mem in rt.get("members", ()):
        if mem.get("name") == field_name and mem.get("type") is not None:
            return _rt_to_ir_type(mem["type"])
    return None


class _ViewBuilder:
    def __init__(
        self,
        mode: Literal["state", "entity", "candidate"],
        prefix: str,
        state_decls: Sequence[dict[str, Any]],
        state_types: Mapping[str, dict[str, Any]],
        state_model: CompiledModel,
        id_types: set[str],
        ref_target_override: _ViewBuilder | None = None,
    ) -> None:
        self.mode = mode
        self.prefix = prefix
        self.state_decls = state_decls
        self.state_types = state_types
        self.state_model = state_model
        self.id_types = id_types
        self.ref_target_override = ref_target_override
        self.renamed: set[str] = set()
        self.visiting: set[str] = set()
        self.view_decls: list[dict[str, Any]] = []

    def map_name(self, orig: str) -> str:
        return f"{self.prefix}{orig}"

    def build(self) -> None:
        for d in self.state_decls:
            if d.get("d") == "type":
                self.ensure_named_view(str(d["name"]))

    def ensure_named_view(self, name: str) -> None:
        if name in self.renamed or name in self.visiting:
            return
        decl = next(
            (d for d in self.state_decls if d.get("d") == "type" and d.get("name") == name),
            None,
        )
        if decl is None:
            return
        self.visiting.add(name)
        r_ty = self.rewrite_type(decl["type"], name)
        new_decl: dict[str, Any] = {
            "d": "type",
            "name": self.map_name(name),
            "type": r_ty,
            "exported": bool(decl.get("exported", True)),
        }
        if decl.get("params"):
            new_decl["params"] = list(decl["params"])
        self.view_decls.append(new_decl)
        self.visiting.discard(name)
        self.renamed.add(name)

    def _direct_ref_shape(self, ty: dict[str, Any]) -> tuple[bool, bool, bool, bool]:
        base = _resolve_base_ir_type(ty, self.state_types) or ty
        bk = base.get("k")
        if bk == "named" and base.get("name") == "ref":
            target_name = _find_ref_target_type_name(base, self.state_types)
            if target_name is None or target_name in self.id_types:
                return True, False, False, False
            return False, False, False, False
        if bk == "union":
            arms = base.get("arms", ())
            has_null = any(_is_prim_ir(a, "null", self.state_types) for a in arms)
            non_null = [a for a in arms if not _is_prim_ir(a, "null", self.state_types)]
            if (
                len(non_null) == 1
                and non_null[0].get("k") == "named"
                and non_null[0].get("name") == "ref"
            ):
                target_name = _find_ref_target_type_name(non_null[0], self.state_types)
                if target_name is None or target_name in self.id_types:
                    return True, has_null, False, False
            return False, False, False, False
        if bk == "array":
            return (
                False,
                False,
                _find_ref_target_type_name(base["elem"], self.state_types) is not None,
                False,
            )
        if bk == "map":
            return (
                False,
                False,
                False,
                _find_ref_target_type_name(base["val"], self.state_types) is not None,
            )
        return False, False, False, False

    def rewrite_type(self, ty: dict[str, Any], enclosing_rec: str | None = None) -> dict[str, Any]:
        tk = ty.get("k")
        if tk == "prim":
            if self.mode == "candidate" and ty.get("name") == "uint":
                return {"k": "prim", "name": "int"}
            return dict(ty)
        if tk == "lit":
            return dict(ty)
        if tk == "range":
            if self.mode == "candidate":
                is_fl = ty["lo"]["k"] == "float" or ty["hi"]["k"] == "float"
                return {"k": "prim", "name": "float" if is_fl else "int"}
            return dict(ty)
        if tk == "pattern":
            if self.mode == "candidate":
                return {"k": "prim", "name": "string"}
            return dict(ty)
        if tk == "array":
            out = dict(ty)
            out["elem"] = self.rewrite_type(ty["elem"], None)
            if self.mode == "candidate":
                out.pop("lo", None)
                out.pop("hi", None)
                out["excl"] = False
            return out
        if tk == "map":
            return {
                "k": "map",
                "key": self.rewrite_type(ty["key"], None),
                "val": self.rewrite_type(ty["val"], None),
            }
        if tk in ("union", "isect"):
            return {
                "k": tk,
                "arms": [self.rewrite_type(a, enclosing_rec) for a in ty.get("arms", ())],
            }
        if tk == "func":
            return {
                "k": "func",
                "params": [self.rewrite_type(p, None) for p in ty.get("params", ())],
                "ret": self.rewrite_type(ty["ret"], None),
            }
        if tk == "named":
            nm = str(ty["name"])
            if nm == "quantity":
                return dict(ty)
            if self.mode == "candidate" and nm in (
                "int",
                "uint",
                "float",
                "string",
                "bool",
                "null",
            ):
                return {"k": "prim", "name": "int" if nm == "uint" else nm}
            if nm == "ref":
                args = ty.get("args", ())
                if args:
                    if self.ref_target_override is not None:
                        tgt_arg = self.ref_target_override.rewrite_type(args[0], None)
                    else:
                        tgt_arg = self.rewrite_type(args[0], None)
                else:
                    tgt_arg = {"k": "prim", "name": "string"}
                ref_ty = {"k": "named", "name": "ref", "args": [tgt_arg]}
                if self.mode == "candidate":
                    return {"k": "union", "arms": [{"k": "prim", "name": "string"}, ref_ty]}
                return ref_ty
            if nm in self.state_types:
                self.ensure_named_view(nm)
                out_n: dict[str, Any] = {
                    "k": "named",
                    "name": self.map_name(nm),
                    "args": [self.rewrite_type(a, None) for a in ty.get("args", ())],
                }
                if self.mode != "candidate" and ty.get("preds"):
                    out_n["preds"] = list(ty["preds"])
                if ty.get("ext") is not None:
                    out_n["ext"] = self.rewrite_type(ty["ext"], nm)
                return out_n
            return dict(ty)
        if tk == "record":
            out_mems: list[dict[str, Any]] = []
            saw_derived = [False]
            self._walk_record_members(ty.get("members", ()), enclosing_rec, out_mems, saw_derived)
            return {
                "k": "record",
                "members": out_mems,
                "open": (bool(ty.get("open")) or saw_derived[0])
                if self.mode == "candidate"
                else bool(ty.get("open")),
            }
        return dict(ty)

    def _walk_record_members(
        self,
        mems: Sequence[Mapping[str, Any]],
        enclosing_rec: str | None,
        out: list[dict[str, Any]],
        saw_derived: list[bool],
    ) -> None:
        for mem in mems:
            mk = mem.get("m")
            if mk in ("assert", "context"):
                continue
            if mk == "when":
                self._walk_record_members(mem.get("body", ()), enclosing_rec, out, saw_derived)
                continue
            if mk == "hidden":
                saw_derived[0] = True
                continue
            if mk == "derived":
                saw_derived[0] = True
                if self.mode != "candidate":
                    resolved = mem.get("type") or _resolve_derived_field_type_from_model(
                        self.state_model, enclosing_rec, str(mem["name"])
                    )
                    if resolved is not None:
                        out.append(
                            {
                                "m": "required",
                                "name": str(mem["name"]),
                                "type": self.rewrite_type(resolved, enclosing_rec),
                            }
                        )
                continue
            if mk in ("required", "optional", "defaulted"):
                r_ty = self.rewrite_type(mem["type"], enclosing_rec)
                mname = str(mem["name"])
                if mk == "defaulted" and self.mode == "candidate":
                    out.append({"m": "defaulted", "name": mname, "type": r_ty, "expr": mem["expr"]})
                elif mk == "optional":
                    out.append({"m": "optional", "name": mname, "type": r_ty})
                else:
                    out.append({"m": "required", "name": mname, "type": r_ty})

                if self.mode == "entity":
                    single_ref, nullable, arr_ref, map_ref = self._direct_ref_shape(mem["type"])
                    is_opt = mk == "optional"
                    if single_ref:
                        helper_ty: dict[str, Any] = (
                            {
                                "k": "union",
                                "arms": [
                                    {"k": "prim", "name": "string"},
                                    {"k": "prim", "name": "null"},
                                ],
                            }
                            if (nullable or is_opt)
                            else {"k": "prim", "name": "string"}
                        )
                        out.append({"m": "required", "name": f"{mname}__key", "type": helper_ty})
                    elif arr_ref:
                        out.append(
                            {
                                "m": "required",
                                "name": f"{mname}__keys",
                                "type": {
                                    "k": "array",
                                    "elem": {"k": "prim", "name": "string"},
                                    "excl": False,
                                },
                            }
                        )
                    elif map_ref:
                        out.append(
                            {
                                "m": "required",
                                "name": f"{mname}__keys",
                                "type": {
                                    "k": "map",
                                    "key": {"k": "prim", "name": "string"},
                                    "val": {"k": "prim", "name": "string"},
                                },
                            }
                        )


def _merge_shared_decls(
    state_decls: Sequence[dict[str, Any]],
    event_decls: Sequence[dict[str, Any]],
    extra_diagnostics: Sequence[dict[str, Any]],
) -> tuple[list[dict[str, Any]], dict[str, str]]:
    out: list[dict[str, Any]] = []
    existing: dict[str, dict[str, Any]] = {}
    event_rename: dict[str, str] = {}

    def decl_key(d: Mapping[str, Any]) -> tuple[str, str] | None:
        dk = d.get("d")
        if dk in ("type", "const", "func", "diagnostic", "dimension", "unit"):
            return str(dk), str(d["name"])
        return None

    for d in state_decls:
        if d.get("d") in ("input", "output"):
            continue
        out.append(dict(d))
        dk = decl_key(d)
        if dk is not None:
            existing[f"{dk[0]}:{dk[1]}"] = dict(d)

    for d in event_decls:
        if d.get("d") == "type":
            tname = str(d["name"])
            prev = existing.get(f"type:{tname}")
            if prev is not None and _enc_type(prev["type"]) != _enc_type(d["type"]):
                event_rename[tname] = f"__evt_{tname}"

    for d in event_decls:
        if d.get("d") in ("input", "output"):
            continue
        if d.get("d") == "type":
            tname = str(d["name"])
            if tname in event_rename:
                nd = dict(d)
                nd["name"] = event_rename[tname]
                nd["type"] = _rewrite_type_refs(d["type"], event_rename)
                nd.pop("origin", None)
                out.append(nd)
                continue
            if f"type:{tname}" in existing:
                continue
            nd = dict(d)
            nd["type"] = _rewrite_type_refs(d["type"], event_rename)
            nd.pop("origin", None)
            existing[f"type:{tname}"] = nd
            out.append(nd)
            continue
        dk = decl_key(d)
        if dk is not None:
            k = f"{dk[0]}:{dk[1]}"
            if k in existing:
                continue
            existing[k] = dict(d)
        out.append(dict(d))

    for d in extra_diagnostics:
        if d.get("d") == "diagnostic":
            k = f"diagnostic:{d['name']}"
            if k not in existing:
                existing[k] = dict(d)
                out.append(dict(d))

    return out, event_rename


def _normalize_root_model_info(
    env: dict[str, Any], preferred_type_name: str | None = None
) -> dict[str, Any] | None:
    entry_mod = next((m for m in env.get("modules", ()) if m.get("id") == env.get("entry")), None)
    if entry_mod is None:
        return None
    decls = [dict(d) for d in entry_mod.get("declarations", ())]
    types: dict[str, dict[str, Any]] = {}
    inputs: list[tuple[str, dict[str, Any]]] = []
    last_type_name: str | None = None
    for d in decls:
        if d.get("d") == "type":
            types[str(d["name"])] = d["type"]
            last_type_name = str(d["name"])
        elif d.get("d") == "input":
            inputs.append((str(d["name"]), d["type"]))

    state_input = (
        next(((n, t) for n, t in inputs if n == "state"), None)
        or next(((n, t) for n, t in inputs if n == "__value"), None)
        or (inputs[0] if len(inputs) == 1 else None)
    )

    if preferred_type_name is not None:
        matches_input = (
            state_input is not None
            and state_input[1].get("k") == "named"
            and state_input[1].get("name") == preferred_type_name
        )
        if preferred_type_name not in types and not matches_input:
            return None
        synth_type = {"k": "named", "name": preferred_type_name, "args": []}
        if state_input is not None:
            return {
                "wrapper_key": state_input[0],
                "strip_root": state_input[0],
                "root_type": synth_type,
                "decls": decls,
                "types": types,
                "normalized_envelope": env,
            }
        norm_env = _deep_copy_json_obj(env)
        for m in norm_env["modules"]:
            if m["id"] == norm_env["entry"]:
                m["declarations"].append(
                    {"d": "input", "name": "state", "type": synth_type, "exported": True}
                )
        return {
            "wrapper_key": "state",
            "strip_root": "state",
            "root_type": synth_type,
            "decls": decls,
            "types": types,
            "normalized_envelope": norm_env,
        }

    if state_input is not None:
        return {
            "wrapper_key": state_input[0],
            "strip_root": state_input[0],
            "root_type": state_input[1],
            "decls": decls,
            "types": types,
            "normalized_envelope": env,
        }

    if last_type_name is not None:
        synth_type = {"k": "named", "name": last_type_name, "args": []}
        norm_env = _deep_copy_json_obj(env)
        for m in norm_env["modules"]:
            if m["id"] == norm_env["entry"]:
                m["declarations"].append(
                    {"d": "input", "name": "__value", "type": synth_type, "exported": True}
                )
        return {
            "wrapper_key": "__value",
            "strip_root": "__value",
            "root_type": synth_type,
            "decls": decls,
            "types": types,
            "normalized_envelope": norm_env,
        }
    return None


def _build_diff_root_ir_decls(
    topo_order: Sequence[str],
) -> tuple[list[dict[str, Any]], dict[str, Any]]:
    str_arr = {"k": "array", "elem": {"k": "prim", "name": "string"}, "excl": False}
    decls: list[dict[str, Any]] = []
    root_members: list[dict[str, Any]] = [
        {"m": "required", "name": "stuttering", "type": {"k": "prim", "name": "bool"}},
        {"m": "required", "name": "has_changes", "type": {"k": "prim", "name": "bool"}},
        {"m": "required", "name": "before_hash", "type": {"k": "prim", "name": "string"}},
        {"m": "required", "name": "after_hash", "type": {"k": "prim", "name": "string"}},
    ]
    for t_name in topo_order:
        diff_type_name = f"__Diff_{t_name}"
        decls.append(
            {
                "d": "type",
                "name": diff_type_name,
                "type": {
                    "k": "record",
                    "members": [
                        {"m": "required", "name": "added", "type": str_arr},
                        {"m": "required", "name": "removed", "type": str_arr},
                        {"m": "required", "name": "moved", "type": str_arr},
                        {"m": "required", "name": "modified", "type": str_arr},
                        {"m": "required", "name": "unchanged", "type": str_arr},
                    ],
                    "open": False,
                },
                "exported": False,
            }
        )
        root_members.append(
            {
                "m": "required",
                "name": t_name,
                "type": {"k": "named", "name": diff_type_name, "args": []},
            }
        )
    return decls, {"k": "record", "members": root_members, "open": False}


def _build_entities_map_ir_type(topo_order: Sequence[str], view_prefix: str) -> dict[str, Any]:
    return {
        "k": "record",
        "members": [
            {
                "m": "required",
                "name": t_name,
                "type": {
                    "k": "map",
                    "key": {"k": "prim", "name": "string"},
                    "val": {"k": "named", "name": f"{view_prefix}{t_name}", "args": []},
                },
            }
            for t_name in topo_order
        ],
        "open": False,
    }


def _deep_copy_json_obj(obj: Any) -> Any:
    if isinstance(obj, list):
        return [_deep_copy_json_obj(x) for x in obj]
    if isinstance(obj, dict):
        return {k: _deep_copy_json_obj(v) for k, v in obj.items()}
    return obj


# ---------------- Structural + Identity-Aware 3-Way Merge ----------------


def _map_entity_array_items(
    arr: Sequence[dict[str, Any]],
    prefix: Sequence[Any],
    idx: Mapping[str, Any],
) -> tuple[list[str], dict[str, dict[str, Any]]]:
    keys: list[str] = []
    by_key: dict[str, dict[str, Any]] = {}
    for i, item in enumerate(arr):
        p = path_str([*prefix, i], None)
        ent = idx["by_path"].get(p)
        k = ent["key"] if ent is not None else f"__idx_{i}"
        keys.append(k)
        by_key[k] = item
    return keys, by_key


def _make_merge_conflict(
    kind: str,
    path: str,
    decl_path: str,
    message: str,
    *,
    entity_type: str | None = None,
    key: str | None = None,
    field: str | None = None,
    base: dict[str, Any] | None = None,
    left: dict[str, Any] | None = None,
    right: dict[str, Any] | None = None,
) -> dict[str, Any]:
    out: dict[str, Any] = {"kind": kind}
    if entity_type is not None:
        out["entity_type"] = entity_type
    if key is not None:
        out["key"] = key
    if field is not None:
        out["field"] = field
    out["path"] = path
    out["decl_path"] = decl_path
    if base is not None:
        out["base"] = base
    if left is not None:
        out["left"] = left
    if right is not None:
        out["right"] = right
    out["message"] = message
    return out


def _resolve_tagged_refs(val: dict[str, Any], lookup: Mapping[str, str]) -> dict[str, Any]:
    vk = val.get("k")
    if vk == "string":
        s = str(val["v"])
        prefix = "__DECL_ID_REF__:"
        if s.startswith(prefix):
            rest = s[len(prefix) :]
            try:
                parsed = parse_json_lossless(rest)
                if (
                    isinstance(parsed, list)
                    and len(parsed) == 2
                    and isinstance(parsed[0], str)
                    and isinstance(parsed[1], str)
                ):
                    t_str, k_str = parsed[0], parsed[1]
                    found = lookup.get(f"{t_str}\0{k_str}")
                    if found is not None:
                        return {"k": "string", "v": found}
                    return {"k": "string", "v": f"$.__deleted_entity.{t_str}[{json_str(k_str)}]"}
            except Exception:
                pass
        return val
    if vk == "array":
        return {"k": "array", "items": [_resolve_tagged_refs(it, lookup) for it in val["items"]]}
    if vk == "object":
        return {
            "k": "object",
            "entries": [(k, _resolve_tagged_refs(v, lookup)) for k, v in val["entries"]],
        }
    return val


class _MergeContext:
    def __init__(
        self,
        types: Mapping[str, dict[str, Any]],
        id_types: set[str],
        b_idx: Mapping[str, Any],
        l_idx: Mapping[str, Any],
        r_idx: Mapping[str, Any],
        policy: str,
        custom_resolver: Callable[[dict[str, Any]], dict[str, Any] | None] | None = None,
    ) -> None:
        self.types = types
        self.id_types = id_types
        self.base_idx = b_idx
        self.left_idx = l_idx
        self.right_idx = r_idx
        self.policy = policy
        self.custom_resolver = custom_resolver
        self.conflicts: list[dict[str, Any]] = []
        self.merged_entities_list: list[tuple[str, str, str]] = []

    def values_norm_equal(
        self,
        ty: dict[str, Any] | None,
        v1: dict[str, Any] | None,
        v2: dict[str, Any] | None,
        idx1: Mapping[str, Any],
        idx2: Mapping[str, Any],
    ) -> bool:
        if v1 is None and v2 is None:
            return True
        if v1 is None or v2 is None:
            return False
        n1 = _normalize_core_value_for_identity_diff(v1, ty, self.types, idx1["by_path"], True)
        n2 = _normalize_core_value_for_identity_diff(v2, ty, self.types, idx2["by_path"], True)
        return _canonical_core_value_to_json(n1) == _canonical_core_value_to_json(n2)

    def encode_norm_ref_tag(
        self, norm_val: Mapping[str, Any], raw_val: dict[str, Any]
    ) -> dict[str, Any]:
        if norm_val.get("k") == "object":
            nm = {str(k): v for k, v in norm_val.get("entries", ())}
            if nm.get("__id_ref") == {"k": "bool", "v": True}:
                t_val = nm.get("type")
                k_val = nm.get("key")
                if (
                    t_val is not None
                    and t_val.get("k") == "string"
                    and k_val is not None
                    and k_val.get("k") == "string"
                ):
                    ts = str(t_val["v"])
                    ks = str(k_val["v"])
                    return {"k": "string", "v": f"__DECL_ID_REF__:[{json_str(ts)},{json_str(ks)}]"}
        return raw_val

    def encode_norm_ref_opt(
        self, nv: Mapping[str, Any] | None, rv: dict[str, Any] | None
    ) -> dict[str, Any] | None:
        if nv is not None and rv is not None:
            return self.encode_norm_ref_tag(nv, rv)
        return rv

    def tag_refs_from_branch(
        self, val: dict[str, Any], ty: dict[str, Any] | None, branch_idx: Mapping[str, Any]
    ) -> dict[str, Any]:
        if ty is None:
            return val
        if ty.get("k") == "named" and ty.get("name") == "ref":
            norm = _normalize_core_value_for_identity_diff(
                val, ty, self.types, branch_idx["by_path"], False
            )
            return self.encode_norm_ref_tag(norm, val)
        base_ty = _resolve_base_ir_type(ty, self.types) or ty
        bk = base_ty.get("k")
        if bk == "union":
            arm = _unwrap_union_for_value(val, base_ty, self.types)
            return self.tag_refs_from_branch(val, arm, branch_idx) if arm is not None else val
        if bk == "array" and val.get("k") == "array":
            elem = base_ty["elem"]
            return {
                "k": "array",
                "items": [self.tag_refs_from_branch(it, elem, branch_idx) for it in val["items"]],
            }
        if bk == "map" and val.get("k") == "object":
            mval = base_ty["val"]
            return {
                "k": "object",
                "entries": [
                    (k, self.tag_refs_from_branch(v, mval, branch_idx)) for k, v in val["entries"]
                ],
            }
        if bk in ("record", "isect") and val.get("k") == "object":
            _ok, members, _ = _collect_record_members_from_ir_type(ty, self.types)
            out: list[tuple[str, dict[str, Any]]] = []
            for k, v in val["entries"]:
                ks = str(k)
                mem = members.get(ks)
                if mem is not None and mem["kind"] in ("derived", "hidden"):
                    continue
                fty = mem.get("type") if mem is not None else None
                out.append((ks, self.tag_refs_from_branch(v, fty, branch_idx)))
            return {"k": "object", "entries": out}
        return val

    def resolve_conflict_choice(
        self,
        conflict: dict[str, Any],
        l_val: dict[str, Any] | None,
        r_val: dict[str, Any] | None,
    ) -> dict[str, Any] | None:
        if self.policy == "custom_domain_resolver" and self.custom_resolver is not None:
            return self.custom_resolver(conflict)
        self.conflicts.append(conflict)
        return l_val if l_val is not None else r_val

    def pick_ref_value(
        self,
        ty: dict[str, Any],
        v_base: dict[str, Any] | None,
        v_left: dict[str, Any] | None,
        v_right: dict[str, Any] | None,
        segs_merged: Sequence[Any],
    ) -> dict[str, Any] | None:
        nb = (
            _normalize_core_value_for_identity_diff(
                v_base, ty, self.types, self.base_idx["by_path"], False
            )
            if v_base is not None
            else None
        )
        nl = (
            _normalize_core_value_for_identity_diff(
                v_left, ty, self.types, self.left_idx["by_path"], False
            )
            if v_left is not None
            else None
        )
        nr = (
            _normalize_core_value_for_identity_diff(
                v_right, ty, self.types, self.right_idx["by_path"], False
            )
            if v_right is not None
            else None
        )
        sb = _canonical_core_value_to_json(nb) if nb is not None else "undefined"
        sl = _canonical_core_value_to_json(nl) if nl is not None else "undefined"
        sr = _canonical_core_value_to_json(nr) if nr is not None else "undefined"

        if sb == sl and sb == sr:
            return self.encode_norm_ref_opt(nl if nl is not None else nb, v_left or v_base)
        if sb != sl and sb == sr:
            return self.encode_norm_ref_opt(nl, v_left)
        if sb == sl and sb != sr:
            return self.encode_norm_ref_opt(nr, v_right)
        if sl == sr:
            return self.encode_norm_ref_opt(nl, v_left)

        dp = path_str(list(segs_merged), None)
        field_name = str(seg_text(segs_merged[-1])) if segs_merged else "$"
        conflict = _make_merge_conflict(
            "modify_modify",
            dp,
            dp,
            f"conflicting concurrent ref updates at {dp}",
            field=field_name,
            base=v_base,
            left=v_left,
            right=v_right,
        )
        picked = self.resolve_conflict_choice(conflict, v_left, v_right)
        if picked == v_left:
            return self.encode_norm_ref_opt(nl, v_left)
        if picked == v_right:
            return self.encode_norm_ref_opt(nr, v_right)
        return picked

    def merge_entity_object(
        self,
        ent_type: str,
        ent_key: str,
        elem_ty: dict[str, Any],
        v_base: dict[str, Any] | None,
        v_left: dict[str, Any] | None,
        v_right: dict[str, Any] | None,
        segs_merged: Sequence[Any],
    ) -> dict[str, Any] | None:
        if v_base is None and v_left is not None and v_right is None:
            return self.tag_refs_from_branch(v_left, elem_ty, self.left_idx)
        if v_base is None and v_left is None and v_right is not None:
            return self.tag_refs_from_branch(v_right, elem_ty, self.right_idx)
        if v_base is None and v_left is not None and v_right is not None:
            if self.values_norm_equal(elem_ty, v_left, v_right, self.left_idx, self.right_idx):
                return self.tag_refs_from_branch(v_left, elem_ty, self.left_idx)
            dp = path_str(list(segs_merged), None)
            conflict = _make_merge_conflict(
                "add_add",
                dp,
                dp,
                f"concurrent conflicting additions of '{ent_type}' key {json_str(ent_key)}",
                entity_type=ent_type,
                key=ent_key,
                left=v_left,
                right=v_right,
            )
            picked = self.resolve_conflict_choice(conflict, v_left, v_right)
            if picked is None:
                return None
            if picked == v_right:
                return self.tag_refs_from_branch(v_right, elem_ty, self.right_idx)
            return self.tag_refs_from_branch(picked, elem_ty, self.left_idx)

        if not (
            v_base is not None
            and v_base.get("k") == "object"
            and v_left is not None
            and v_left.get("k") == "object"
            and v_right is not None
            and v_right.get("k") == "object"
        ):
            return v_left if v_left is not None else (v_right if v_right is not None else v_base)

        _ok, members, _ = _collect_record_members_from_ir_type(elem_ty, self.types)
        m_base = {str(k): v for k, v in v_base["entries"]}
        m_left = {str(k): v for k, v in v_left["entries"]}
        m_right = {str(k): v for k, v in v_right["entries"]}
        fields = list(m_base.keys())
        for k in (*m_left.keys(), *m_right.keys()):
            if k not in fields:
                fields.append(k)

        out: list[tuple[str, dict[str, Any]]] = []
        for f_name in fields:
            mem = members.get(f_name)
            if mem is not None and mem["kind"] in ("derived", "hidden"):
                continue
            fb = m_base.get(f_name)
            fl = m_left.get(f_name)
            fr = m_right.get(f_name)
            f_ty = mem.get("type") if mem is not None else None
            f_segs = [*segs_merged, f_name]
            eq_bl = self.values_norm_equal(f_ty, fb, fl, self.base_idx, self.left_idx)
            eq_br = self.values_norm_equal(f_ty, fb, fr, self.base_idx, self.right_idx)

            if eq_bl and eq_br:
                val_pick = fl if fl is not None else fb
                if val_pick is not None:
                    out.append((f_name, self.tag_refs_from_branch(val_pick, f_ty, self.left_idx)))
            elif not eq_bl and eq_br:
                if fl is not None:
                    out.append((f_name, self.tag_refs_from_branch(fl, f_ty, self.left_idx)))
            elif eq_bl and not eq_br:
                if fr is not None:
                    out.append((f_name, self.tag_refs_from_branch(fr, f_ty, self.right_idx)))
            elif self.values_norm_equal(f_ty, fl, fr, self.left_idx, self.right_idx):
                if fl is not None:
                    out.append((f_name, self.tag_refs_from_branch(fl, f_ty, self.left_idx)))
            else:
                resolved_f = _resolve_base_ir_type(f_ty, self.types) if f_ty is not None else None
                if resolved_f is not None and resolved_f.get("k") in ("map", "record"):
                    nested = self.merge_values(f_ty, fb, fl, fr, f_segs, f_segs, f_segs, f_segs)
                    if nested is not None:
                        out.append((f_name, nested))
                else:
                    dp = path_str(f_segs, None)
                    msg = (
                        f"conflicting concurrent updates to "
                        f"'{ent_type}'[{json_str(ent_key)}].{f_name}"
                    )
                    conflict = _make_merge_conflict(
                        "modify_modify",
                        dp,
                        dp,
                        msg,
                        entity_type=ent_type,
                        key=ent_key,
                        field=f_name,
                        base=fb,
                        left=fl,
                        right=fr,
                    )
                    picked = self.resolve_conflict_choice(conflict, fl, fr)
                    if picked is not None:
                        branch_idx = (
                            self.right_idx if (fr is not None and fr == picked) else self.left_idx
                        )
                        out.append((f_name, self.tag_refs_from_branch(picked, f_ty, branch_idx)))
        return {"k": "object", "entries": out}

    def merge_entity_array(
        self,
        ent_type: str,
        elem_ty: dict[str, Any],
        arr_base: Sequence[dict[str, Any]],
        arr_left: Sequence[dict[str, Any]],
        arr_right: Sequence[dict[str, Any]],
        segs_base: Sequence[Any],
        segs_left: Sequence[Any],
        segs_right: Sequence[Any],
        segs_merged: Sequence[Any],
    ) -> dict[str, Any]:
        b_keys, b_map = _map_entity_array_items(arr_base, segs_base, self.base_idx)
        l_keys, l_map = _map_entity_array_items(arr_left, segs_left, self.left_idx)
        r_keys, r_map = _map_entity_array_items(arr_right, segs_right, self.right_idx)

        common_keys = [k for k in b_keys if k in l_map and k in r_map]
        common_set = set(common_keys)
        order_left = [k for k in l_keys if k in common_set]
        order_right = [k for k in r_keys if k in common_set]
        left_reordered = order_left != common_keys
        right_reordered = order_right != common_keys

        def build_ordered(
            primary: Sequence[str], secondary: Sequence[str], base: Sequence[str]
        ) -> list[str]:
            out_k: list[str] = []
            seen: set[str] = set()
            for lst in (primary, secondary, base):
                for k in lst:
                    if k not in seen:
                        seen.add(k)
                        out_k.append(k)
            return out_k

        if left_reordered and right_reordered and order_left != order_right:
            dp = path_str(list(segs_merged), None)
            conflict = _make_merge_conflict(
                "reorder",
                dp,
                dp,
                f"concurrent conflicting reorder of '{ent_type}' array at {dp}",
                entity_type=ent_type,
                left={"k": "array", "items": [{"k": "string", "v": k} for k in order_left]},
                right={"k": "array", "items": [{"k": "string", "v": k} for k in order_right]},
            )
            self.resolve_conflict_choice(conflict, None, None)
            ordered_keys = build_ordered(l_keys, r_keys, b_keys)
        elif right_reordered and not left_reordered:
            ordered_keys = build_ordered(r_keys, l_keys, b_keys)
        else:
            ordered_keys = build_ordered(l_keys, r_keys, b_keys)

        items_out: list[dict[str, Any]] = []
        out_idx = 0
        for k in ordered_keys:
            eb = b_map.get(k)
            el = l_map.get(k)
            er = r_map.get(k)
            s_m = [*segs_merged, out_idx]
            dp = path_str(s_m, None)
            if eb is not None and el is None and er is None:
                continue
            if eb is not None and el is None and er is not None:
                if self.values_norm_equal(elem_ty, eb, er, self.base_idx, self.right_idx):
                    continue
                conflict = _make_merge_conflict(
                    "delete_modify",
                    dp,
                    dp,
                    (
                        f"left branch removed '{ent_type}' key {json_str(k)}"
                        " while right branch modified it"
                    ),
                    entity_type=ent_type,
                    key=k,
                    base=eb,
                    right=er,
                )
                picked = self.resolve_conflict_choice(conflict, None, er)
                if picked is not None:
                    items_out.append(self.tag_refs_from_branch(picked, elem_ty, self.right_idx))
                    self.merged_entities_list.append((ent_type, k, dp))
                    out_idx += 1
                continue
            if eb is not None and el is not None and er is None:
                if self.values_norm_equal(elem_ty, eb, el, self.base_idx, self.left_idx):
                    continue
                conflict = _make_merge_conflict(
                    "delete_modify",
                    dp,
                    dp,
                    (
                        f"right branch removed '{ent_type}' key {json_str(k)}"
                        " while left branch modified it"
                    ),
                    entity_type=ent_type,
                    key=k,
                    base=eb,
                    left=el,
                )
                picked = self.resolve_conflict_choice(conflict, el, None)
                if picked is not None:
                    items_out.append(self.tag_refs_from_branch(picked, elem_ty, self.left_idx))
                    self.merged_entities_list.append((ent_type, k, dp))
                    out_idx += 1
                continue
            merged_ent = self.merge_entity_object(ent_type, k, elem_ty, eb, el, er, s_m)
            if merged_ent is not None:
                items_out.append(merged_ent)
                self.merged_entities_list.append((ent_type, k, dp))
                out_idx += 1
        return {"k": "array", "items": items_out}

    def merge_values(
        self,
        ty: dict[str, Any] | None,
        v_base: dict[str, Any] | None,
        v_left: dict[str, Any] | None,
        v_right: dict[str, Any] | None,
        segs_base: Sequence[Any],
        segs_left: Sequence[Any],
        segs_right: Sequence[Any],
        segs_merged: Sequence[Any],
    ) -> dict[str, Any] | None:
        resolved_ty = _resolve_base_ir_type(ty, self.types) if ty is not None else None
        if ty is not None and ty.get("k") == "named" and ty.get("name") == "ref":
            return self.pick_ref_value(ty, v_base, v_left, v_right, segs_merged)
        if resolved_ty is not None and resolved_ty.get("k") == "union":
            has_ref = any(
                (a.get("k") == "named" and a.get("name") == "ref")
                or _find_ref_target_type_name(a, self.types) is not None
                for a in resolved_ty.get("arms", ())
            )
            if has_ref:
                return self.pick_ref_value(resolved_ty, v_base, v_left, v_right, segs_merged)

        if resolved_ty is not None and resolved_ty.get("k") == "array":
            elem = resolved_ty["elem"]
            if elem.get("k") == "named" and str(elem["name"]) in self.id_types:
                b_items = (
                    v_base["items"] if v_base is not None and v_base.get("k") == "array" else []
                )
                l_items = (
                    v_left["items"] if v_left is not None and v_left.get("k") == "array" else []
                )
                r_items = (
                    v_right["items"] if v_right is not None and v_right.get("k") == "array" else []
                )
                return self.merge_entity_array(
                    str(elem["name"]),
                    elem,
                    b_items,
                    l_items,
                    r_items,
                    segs_base,
                    segs_left,
                    segs_right,
                    segs_merged,
                )

        if resolved_ty is not None and resolved_ty.get("k") == "map":
            mv = resolved_ty["val"]
            m_b = (
                {str(k): v for k, v in v_base["entries"]}
                if v_base is not None and v_base.get("k") == "object"
                else {}
            )
            m_l = (
                {str(k): v for k, v in v_left["entries"]}
                if v_left is not None and v_left.get("k") == "object"
                else {}
            )
            m_r = (
                {str(k): v for k, v in v_right["entries"]}
                if v_right is not None and v_right.get("k") == "object"
                else {}
            )
            all_keys = sorted(set(m_b.keys()) | set(m_l.keys()) | set(m_r.keys()))
            entries: list[tuple[str, dict[str, Any]]] = []
            for mk in all_keys:
                vb = m_b.get(mk)
                vl = m_l.get(mk)
                vr = m_r.get(mk)
                seg = Key(mk)
                sb = [*segs_base, seg]
                sl = [*segs_left, seg]
                sr = [*segs_right, seg]
                sm = [*segs_merged, seg]
                dp = path_str(sm, None)
                if vb is not None and vl is None and vr is None:
                    continue
                if vb is not None and vl is None and vr is not None:
                    if self.values_norm_equal(mv, vb, vr, self.base_idx, self.right_idx):
                        continue
                    conflict = _make_merge_conflict(
                        "delete_modify",
                        dp,
                        dp,
                        (
                            f"left branch deleted map key {json_str(mk)}"
                            " while right branch modified it"
                        ),
                        base=vb,
                        right=vr,
                    )
                    picked = self.resolve_conflict_choice(conflict, None, vr)
                    if picked is not None:
                        entries.append((mk, self.tag_refs_from_branch(picked, mv, self.right_idx)))
                    continue
                if vb is not None and vl is not None and vr is None:
                    if self.values_norm_equal(mv, vb, vl, self.base_idx, self.left_idx):
                        continue
                    conflict = _make_merge_conflict(
                        "delete_modify",
                        dp,
                        dp,
                        (
                            f"right branch deleted map key {json_str(mk)}"
                            " while left branch modified it"
                        ),
                        base=vb,
                        left=vl,
                    )
                    picked = self.resolve_conflict_choice(conflict, vl, None)
                    if picked is not None:
                        entries.append((mk, self.tag_refs_from_branch(picked, mv, self.left_idx)))
                    continue
                merged_val = self.merge_values(mv, vb, vl, vr, sb, sl, sr, sm)
                if merged_val is not None:
                    entries.append((mk, merged_val))
            return {"k": "object", "entries": entries}

        if (
            ty is not None
            and resolved_ty is not None
            and resolved_ty.get("k") in ("record", "isect")
        ):
            _ok, members, _ = _collect_record_members_from_ir_type(ty, self.types)
            o_b = (
                {str(k): v for k, v in v_base["entries"]}
                if v_base is not None and v_base.get("k") == "object"
                else {}
            )
            o_l = (
                {str(k): v for k, v in v_left["entries"]}
                if v_left is not None and v_left.get("k") == "object"
                else {}
            )
            o_r = (
                {str(k): v for k, v in v_right["entries"]}
                if v_right is not None and v_right.get("k") == "object"
                else {}
            )
            keys = list(o_b.keys())
            for k in (*o_l.keys(), *o_r.keys()):
                if k not in keys:
                    keys.append(k)
            out: list[tuple[str, dict[str, Any]]] = []
            for f_name in keys:
                mem = members.get(f_name)
                if mem is not None and mem["kind"] in ("derived", "hidden"):
                    continue
                fb = o_b.get(f_name)
                fl = o_l.get(f_name)
                fr = o_r.get(f_name)
                f_ty = mem.get("type") if mem is not None else None
                sb = [*segs_base, f_name]
                sl = [*segs_left, f_name]
                sr = [*segs_right, f_name]
                sm = [*segs_merged, f_name]
                eq_bl = self.values_norm_equal(f_ty, fb, fl, self.base_idx, self.left_idx)
                eq_br = self.values_norm_equal(f_ty, fb, fr, self.base_idx, self.right_idx)
                if eq_bl and eq_br:
                    val_pick = fl if fl is not None else fb
                    if val_pick is not None:
                        out.append(
                            (f_name, self.tag_refs_from_branch(val_pick, f_ty, self.left_idx))
                        )
                elif not eq_bl and eq_br:
                    if fl is not None:
                        out.append((f_name, self.tag_refs_from_branch(fl, f_ty, self.left_idx)))
                elif eq_bl and not eq_br:
                    if fr is not None:
                        out.append((f_name, self.tag_refs_from_branch(fr, f_ty, self.right_idx)))
                elif self.values_norm_equal(f_ty, fl, fr, self.left_idx, self.right_idx):
                    if fl is not None:
                        out.append((f_name, self.tag_refs_from_branch(fl, f_ty, self.left_idx)))
                else:
                    nested = self.merge_values(f_ty, fb, fl, fr, sb, sl, sr, sm)
                    if nested is not None:
                        out.append((f_name, nested))
            return {"k": "object", "entries": out}

        eq_bl = self.values_norm_equal(ty, v_base, v_left, self.base_idx, self.left_idx)
        eq_br = self.values_norm_equal(ty, v_base, v_right, self.base_idx, self.right_idx)
        if eq_bl and eq_br:
            return v_left if v_left is not None else v_base
        if not eq_bl and eq_br:
            return v_left
        if eq_bl and not eq_br:
            return v_right
        if self.values_norm_equal(ty, v_left, v_right, self.left_idx, self.right_idx):
            return v_left

        dp = path_str(list(segs_merged), None)
        field_name = str(seg_text(segs_merged[-1])) if segs_merged else "$"
        conflict = _make_merge_conflict(
            "modify_modify",
            dp,
            dp,
            f"conflicting concurrent modifications at {dp}",
            field=field_name,
            base=v_base,
            left=v_left,
            right=v_right,
        )
        return self.resolve_conflict_choice(conflict, v_left, v_right)


# ---------------- Runtime Marshalling & Phase Execution ----------------


def _is_core_value_shape(v: Any) -> bool:
    if not isinstance(v, Mapping):
        return False
    k = v.get("k")
    if k == "null":
        return True
    if k in ("bool", "int", "float", "string"):
        return "v" in v
    if k == "array":
        items = v.get("items")
        return isinstance(items, Sequence) and not isinstance(items, (str, bytes))
    if k == "object":
        entries = v.get("entries")
        return isinstance(entries, Sequence) and not isinstance(entries, (str, bytes))
    return False


def _unwrap_array_elem_ir(
    ty: dict[str, Any] | None, types: Mapping[str, dict[str, Any]], seen: set[str] | None = None
) -> dict[str, Any] | None:
    if ty is None:
        return None
    tk = ty.get("k")
    if tk == "array":
        elem = ty.get("elem")
        return elem if isinstance(elem, dict) else None
    if tk == "named":
        nm = str(ty.get("name", ""))
        if nm not in ("ref", "quantity"):
            visited = set() if seen is None else set(seen)
            if nm not in visited:
                visited.add(nm)
                target = types.get(nm)
                if target is not None:
                    return _unwrap_array_elem_ir(target, types, visited)
    if tk == "union":
        for arm in ty.get("arms", ()):
            res = _unwrap_array_elem_ir(arm, types, seen)
            if res is not None:
                return res
    return None


def _unwrap_map_val_ir(
    ty: dict[str, Any] | None, types: Mapping[str, dict[str, Any]], seen: set[str] | None = None
) -> dict[str, Any] | None:
    if ty is None:
        return None
    tk = ty.get("k")
    if tk == "map":
        val_t = ty.get("val")
        return val_t if isinstance(val_t, dict) else None
    if tk == "named":
        nm = str(ty.get("name", ""))
        if nm not in ("ref", "quantity"):
            visited = set() if seen is None else set(seen)
            if nm not in visited:
                visited.add(nm)
                target = types.get(nm)
                if target is not None:
                    return _unwrap_map_val_ir(target, types, visited)
    if tk == "union":
        for arm in ty.get("arms", ()):
            res = _unwrap_map_val_ir(arm, types, seen)
            if res is not None:
                return res
    return None


def _matches_record_or_map_core_arm(
    obj: Mapping[str, Any], arm: dict[str, Any], types: Mapping[str, dict[str, Any]]
) -> bool:
    base = _resolve_base_ir_type(arm, types)
    if base is None:
        return False
    if base.get("k") == "map":
        return True
    found, members, _open = _collect_record_members_from_ir_type(arm, types)
    if not found:
        return False
    for k, m in members.items():
        if m.get("kind") == "required" and m.get("type") is not None:
            r = _resolve_base_ir_type(m["type"], types)
            if k not in obj:
                return False
            if r is not None and r.get("k") == "lit":
                lit_v = r["value"]
                lk = lit_v.get("k")
                actual = obj[k]
                if lk == "null":
                    if actual is not None:
                        return False
                elif lk == "bool":
                    if not isinstance(actual, bool) or actual != bool(lit_v["v"]):
                        return False
                elif lk == "string":
                    if not isinstance(actual, str) or actual != str(lit_v["v"]):
                        return False
                elif lk == "int":
                    if isinstance(actual, bool) or not isinstance(actual, int):
                        return False
                    if int(actual) != int(lit_v["v"]):
                        return False
                elif lk == "float":
                    if isinstance(actual, bool) or not isinstance(actual, (int, float)):
                        return False
                    if float(actual) != float(lit_v["v"]):
                        return False
    return True


def _unwrap_union_for_py_value(
    val: Any, ty: dict[str, Any], types: Mapping[str, dict[str, Any]], seen: set[str] | None = None
) -> dict[str, Any] | None:
    tk = ty.get("k")
    if tk == "named":
        nm = str(ty["name"])
        if nm in ("ref", "quantity"):
            return ty
        visited = set() if seen is None else set(seen)
        if nm in visited:
            return ty
        target = types.get(nm)
        if target is None:
            return ty
        if ty.get("ext") is not None and isinstance(val, Mapping):
            return ty
        visited.add(nm)
        return _unwrap_union_for_py_value(val, target, types, visited)
    if tk != "union":
        return ty
    for arm in ty.get("arms", ()):
        if val is None and _is_prim_ir(arm, "null", types):
            return dict(arm)
        if isinstance(val, bool) and _is_prim_ir(arm, "bool", types):
            return dict(arm)
        if isinstance(val, str) and _is_string_like_ir(arm, types):
            return dict(arm)
        if (
            isinstance(val, int)
            and not isinstance(val, bool)
            and (_is_int_like_ir(arm, types) or _is_float_like_ir(arm, types))
        ):
            return dict(arm)
        if isinstance(val, float) and _is_float_like_ir(arm, types):
            return dict(arm)
        if isinstance(val, (list, tuple)) and _is_array_ir(arm, types):
            return dict(arm)
        if isinstance(val, Mapping) and _matches_record_or_map_core_arm(val, arm, types):
            return dict(arm)
    return None


def _ir_py_to_core_value(
    val: Any,
    ty: dict[str, Any] | None,
    types: Mapping[str, dict[str, Any]],
) -> dict[str, Any]:
    if val is None:
        return cv.null()
    if isinstance(val, bool):
        return cv.bool(val)
    if isinstance(val, int):
        if ty is not None and _is_float_like_ir(ty, types) and not _is_int_like_ir(ty, types):
            return cv.float(float(val))
        return cv.int(val)
    if isinstance(val, float):
        if not math.isfinite(val):
            raise ValueError("non-finite float in Decl state/event")
        return cv.float(0.0 if val == 0.0 else val)
    if isinstance(val, (str, RefPath)):
        return cv.str(str(val))
    if isinstance(val, QuantityValue):
        return cv.obj([("value", cv.float(val.value)), ("unit", cv.str(val.unit))])
    if dataclasses.is_dataclass(val) and not isinstance(val, type):
        plain: dict[str, Any] = {}
        for f in dataclasses.fields(val):
            fv = getattr(val, f.name)
            if fv is not UNSET:
                plain[f.name] = fv
        val = plain
    if isinstance(val, (list, tuple)):
        resolved = (_unwrap_union_for_py_value(val, ty, types) or ty) if ty is not None else None
        elem_ty = _unwrap_array_elem_ir(resolved, types)
        return cv.arr([_ir_py_to_core_value(it, elem_ty, types) for it in val])
    if isinstance(val, Mapping):
        resolved = (_unwrap_union_for_py_value(val, ty, types) or ty) if ty is not None else None
        map_val_ty = _unwrap_map_val_ir(resolved, types) if resolved is not None else None
        found, members, _open = (
            _collect_record_members_from_ir_type(resolved, types)
            if resolved is not None
            else (False, {}, False)
        )
        entries: list[tuple[str, dict[str, Any]]] = []
        for k, v in val.items():
            if v is UNSET:
                continue
            ks = str(k)
            field_ty = map_val_ty
            if field_ty is None and found and ks in members:
                field_ty = members[ks].get("type")
            entries.append((ks, _ir_py_to_core_value(v, field_ty, types)))
        return cv.obj(entries)
    raise TypeError(f"unsupported Python value in Decl state/event: {type(val).__name__}")


def _wildcard_path_str(segs: Sequence[Any]) -> str:
    parts: list[str] = []
    for i, s in enumerate(segs):
        if i == 0:
            parts.append("$" if s in ("root", "$") else str(seg_text(s)))
        elif isinstance(s, (int, Key)):
            parts.append("[*]")
        elif isinstance(s, str) and dot_spellable(s):
            parts.append(f".{s}")
        else:
            parts.append(f"[{json_str(str(seg_text(s)))}]")
    return "".join(parts)


def _ir_is_quantity_type(
    ty: dict[str, Any] | None, types: Mapping[str, dict[str, Any]], seen: set[str] | None = None
) -> bool:
    if ty is None:
        return False
    tk = ty.get("k")
    if tk == "named":
        nm = str(ty.get("name", ""))
        if nm == "quantity":
            return True
        visited = set() if seen is None else set(seen)
        if nm not in visited and nm in types:
            visited.add(nm)
            return _ir_is_quantity_type(types[nm], types, visited)
    if tk == "union":
        return any(_ir_is_quantity_type(a, types, seen) for a in ty.get("arms", ()))
    return False


def _ir_core_to_host(
    val: Mapping[str, Any],
    ty: dict[str, Any] | None,
    types: Mapping[str, dict[str, Any]],
    bigint_paths: set[str],
    segs: Sequence[Any],
    issues: list[dict[str, Any]],
    phase: str,
    scope: str | None,
    strict_js_safe_int: bool,
    max_int_bits: int | None = None,
    *,
    target_cls: type[Any] | None = None,
) -> Any:
    vk = val.get("k")
    if vk == "null":
        return None
    if vk == "bool":
        return bool(val["v"])
    if vk == "string":
        sv = str(val["v"])
        if ty is not None:
            resolved = _resolve_base_ir_type(ty, types) or ty
            if resolved.get("k") == "named" and resolved.get("name") == "ref":
                return RefPath(sv)
            if resolved.get("k") == "union":
                has_ref = any(
                    (a.get("k") == "named" and a.get("name") == "ref")
                    or _find_ref_target_type_name(a, types) is not None
                    for a in resolved.get("arms", ())
                )
                if has_ref:
                    return RefPath(sv)
        return sv
    if vk == "float":
        fv = float(val["v"])
        return 0.0 if fv == 0.0 else fv
    if vk == "int":
        iv = int(val["v"])
        p = path_str(list(segs), None)
        wp = _wildcard_path_str(segs)
        if wp not in bigint_paths and p not in bigint_paths:
            if max_int_bits is not None and abs(iv) > (1 << max_int_bits) - 1:
                issues.append(
                    _make_issue(
                        phase,
                        "error",
                        f"integer {iv} exceeds {max_int_bits}-bit safe integer precision",
                        _scope_path_from_decl_path(scope, p),
                        p,
                        code="E5008",
                        before_path=p if scope == "before" else None,
                        after_path=p if scope == "after" else None,
                        event_path=p if scope == "event" else None,
                    )
                )
            elif strict_js_safe_int and (iv < _JS_MIN_SAFE_INT or iv > _JS_MAX_SAFE_INT):
                issues.append(
                    _make_issue(
                        phase,
                        "error",
                        (
                            f"integer {iv} exceeds safe JS number range (2^53 - 1);"
                            " use Type.BigInt()"
                        ),
                        _scope_path_from_decl_path(scope, p),
                        p,
                        code="E5008",
                        before_path=p if scope == "before" else None,
                        after_path=p if scope == "after" else None,
                        event_path=p if scope == "event" else None,
                    )
                )
        return iv
    if vk == "array":
        elem_ty = _unwrap_array_elem_ir(ty, types)
        arr_out = [
            _ir_core_to_host(
                it,
                elem_ty,
                types,
                bigint_paths,
                [*segs, idx],
                issues,
                phase,
                scope,
                strict_js_safe_int,
                max_int_bits,
            )
            for idx, it in enumerate(val["items"])
        ]
        return arr_out
    if vk == "object":
        resolved_obj = (_resolve_base_ir_type(ty, types) or ty) if ty is not None else None
        found, members, _open = (
            _collect_record_members_from_ir_type(ty, types)
            if ty is not None
            else (False, {}, False)
        )
        map_val_ty = _unwrap_map_val_ir(resolved_obj, types) if resolved_obj is not None else None
        out: dict[str, Any] = {}
        for k, v in val["entries"]:
            ks = str(k)
            field_ty = (
                map_val_ty
                if map_val_ty is not None
                else (members[ks].get("type") if ks in members else None)
            )
            child_seg: Any = ks if found else Key(ks)
            out[ks] = _ir_core_to_host(
                v,
                field_ty,
                types,
                bigint_paths,
                [*segs, child_seg],
                issues,
                phase,
                scope,
                strict_js_safe_int,
                max_int_bits,
            )
        if (
            _ir_is_quantity_type(resolved_obj, types)
            and "value" in out
            and "unit" in out
            and isinstance(out["value"], (int, float))
            and not isinstance(out["value"], bool)
            and isinstance(out["unit"], str)
            and len(out) == 2
        ):
            return QuantityValue(float(out["value"]), str(out["unit"]))
        if len(segs) == 1 and target_cls is not None:
            return _instantiate_target(out, target_cls)
        return out
    return None


def _eval_model(
    model: CompiledModel,
    raw_inputs: Mapping[str, Mapping[str, Any]],
    outputs: Sequence[str],
) -> dict[str, Any]:
    wrapped = {k: core_input_value(dict(v)) for k, v in raw_inputs.items()}
    return model.evaluate_value_only(inputs=wrapped, outputs=list(outputs))


def _make_input(name: str, ty: dict[str, Any]) -> dict[str, Any]:
    return {"d": "input", "name": name, "type": ty, "exported": True}


def _make_output(name: str, ty: dict[str, Any], expr: dict[str, Any]) -> dict[str, Any]:
    return {"d": "output", "name": name, "type": ty, "expr": expr, "exported": True}


def _compile_synthetic_phase_model(
    decls: Sequence[Mapping[str, Any]], file_tag: str
) -> tuple[CompiledModel | None, list[dict[str, Any]]]:
    env = {
        "ir_version": IR_VERSION,
        "entry": file_tag,
        "modules": [{"id": file_tag, "declarations": list(decls)}],
        "extensions": [],
    }
    res = compile_model(env)
    model = res.get("model")
    if not res.get("ok") or model is None:
        return None, [
            _core_diag_to_phase_issue(d, "compile", None, None) for d in res.get("diagnostics", ())
        ]
    return model, []


def _collect_diagnostic_names(decls: Sequence[Mapping[str, Any]]) -> set[str]:
    return {
        str(d["name"])
        for d in decls
        if d.get("d") == "diagnostic" and isinstance(d.get("name"), str)
    }


def _assertion_names_from_members(members: Sequence[Mapping[str, Any]] | None) -> list[str]:
    names: list[str] = []
    if not members:
        return names
    for m in members:
        if m.get("m") == "assert":
            names.append(str(m["name"]))
        elif m.get("m") == "when":
            names.extend(_assertion_names_from_members(m.get("body", ())))
    return names


def _resolve_event_type_for_dispatch(
    tr: Mapping[str, Any],
    event_rename_map: Mapping[str, str],
    fallback_event_type: dict[str, Any],
) -> dict[str, Any] | None:
    if tr.get("event_type") is not None:
        return _rewrite_type_refs(tr["event_type"], event_rename_map)
    if tr.get("tag_field") is not None and tr.get("tag_value") is not None:
        return {
            "k": "record",
            "members": [
                {
                    "m": "required",
                    "name": str(tr["tag_field"]),
                    "type": {"k": "lit", "value": dict(tr["tag_value"])},
                }
            ],
            "open": True,
        }
    if fallback_event_type.get("k") == "named" or tr.get("event_type") is not None:
        return fallback_event_type
    return None


def _monotonic_op_for_direction(direction: str) -> str:
    if direction == "non_decreasing":
        return ">="
    if direction == "strictly_increasing":
        return ">"
    if direction == "non_increasing":
        return "<="
    if direction == "strictly_decreasing":
        return "<"
    raise ValueError(f"unsupported monotonic direction: {direction!r}")


def _host_has_state_or_event_dataclass(val: Any) -> Any:
    if isinstance(val, (RefPath, QuantityValue)):
        return val
    if dataclasses.is_dataclass(val) and not isinstance(val, type):
        return {
            f.name: _host_has_state_or_event_dataclass(getattr(val, f.name))
            for f in dataclasses.fields(val)
            if getattr(val, f.name) is not UNSET
        }
    if isinstance(val, list):
        return [_host_has_state_or_event_dataclass(it) for it in val]
    if isinstance(val, tuple):
        return [_host_has_state_or_event_dataclass(it) for it in val]
    if isinstance(val, Mapping):
        return {
            str(k): _host_has_state_or_event_dataclass(v) for k, v in val.items() if v is not UNSET
        }
    return val


def _canonical_compact_str_list(xs: Sequence[str]) -> str:
    return "[" + ",".join(json_str(x) for x in xs) + "]"


def _extract_state_ref_from_step(raw_step: Any) -> tuple[Any, str | None]:
    has_envelope = (
        isinstance(raw_step, Mapping)
        and "event" in raw_step
        and not ("type" in raw_step and len(raw_step) > 2)
    )
    if has_envelope:
        ev = raw_step["event"]
        tr_raw = raw_step.get("transition")
        tr = str(tr_raw) if isinstance(tr_raw, str) else None
        return ev, tr
    return raw_step, None


def _callable_accepts_two_positional(fn: Callable[..., Any]) -> bool:
    try:
        sig = inspect.signature(fn)
    except (ValueError, TypeError):
        return False
    pos = 0
    for param in sig.parameters.values():
        if param.kind == inspect.Parameter.VAR_POSITIONAL:
            return True
        if param.kind in (
            inspect.Parameter.POSITIONAL_ONLY,
            inspect.Parameter.POSITIONAL_OR_KEYWORD,
        ):
            pos += 1
    return pos >= 2


def _extract_guard_args(arg1: Any, arg2: Any = UNSET) -> tuple[Any, Any] | None:
    if arg2 is not UNSET:
        if isinstance(arg1, Mapping) and "state" in arg1 and len(arg1) == 1:
            return arg1["state"], arg2
        return arg1, arg2
    if isinstance(arg1, Mapping) and "context" in arg1 and "event" in arg1:
        return arg1["context"], arg1["event"]
    return None


# ---------------- `CompiledTransition` ----------------


class CompiledTransition:
    """Compiled Stage 3 transition contract for verification, traces, merge, and adapters."""

    def __init__(
        self,
        *,
        envelope: dict[str, Any],
        state_model: CompiledModel,
        event_model: CompiledModel | None,
        state_wrapper_key: str,
        state_strip_root: str,
        state_root_type: dict[str, Any],
        state_types: Mapping[str, dict[str, Any]],
        event_wrapper_key: str | None,
        event_strip_root: str | None,
        event_root_type: dict[str, Any] | None,
        event_types: Mapping[str, dict[str, Any]],
        state_bigint_paths: set[str],
        event_bigint_paths: set[str],
        strict_js_safe_int: bool,
        max_int_bits: int | None,
        identities_map: Mapping[str, dict[str, Any]],
        topo_order: Sequence[str],
        entity_invariants: Sequence[dict[str, Any]],
        transitions: Mapping[str, dict[str, Any]],
        state_invariant: dict[str, Any] | None,
        diag_names: set[str],
        state_schema: SchemaType[Any] | None = None,
        state_schemas_by_name: Mapping[str, SchemaType[Any]] | None = None,
        state_target_cls: type[Any] | None = None,
        event_schema: SchemaType[Any] | None = None,
        event_schemas_by_name: Mapping[str, SchemaType[Any]] | None = None,
    ) -> None:
        self._envelope = _deep_copy_json_obj(envelope)
        self._state_model = state_model
        self._event_model = event_model
        self._state_wrapper_key = state_wrapper_key
        self._state_strip_root = state_strip_root
        self._state_root_type = state_root_type
        self._state_types = dict(state_types)
        self._event_wrapper_key = event_wrapper_key
        self._event_strip_root = event_strip_root
        self._event_root_type = event_root_type
        self._event_types = dict(event_types)
        self._state_bigint_paths = set(state_bigint_paths)
        self._event_bigint_paths = set(event_bigint_paths)
        self._strict_js_safe_int = strict_js_safe_int
        self._max_int_bits = max_int_bits
        self._identities_map = dict(identities_map)
        self._topo_order = list(topo_order)
        self._entity_invariants = list(entity_invariants)
        self._transitions = dict(transitions)
        self._state_invariant = state_invariant
        self._diag_names = set(diag_names)
        self._state_schema = state_schema
        self._state_schemas_by_name = dict(state_schemas_by_name) if state_schemas_by_name else None
        self._state_target_cls = state_target_cls
        self._event_schema = event_schema
        self._event_schemas_by_name = dict(event_schemas_by_name) if event_schemas_by_name else None
        self._validated_cache: dict[str, dict[str, Any]] = {}
        self._local_entity_cache: dict[str, list[dict[str, Any]]] = {}

    def to_ir(self) -> dict[str, Any]:
        """Return a canonical copy of the compiled ``TransitionIrEnvelope``."""
        return cast(dict[str, Any], _deep_copy_json_obj(self._envelope))

    toIr = to_ir

    def serialize_ir(self) -> str:
        """Serialize the compiled contract deterministically into ``transition-ir/v1`` JSON."""
        return serialize_transition_ir(self._envelope)

    serializeIr = serialize_ir

    def inspect(self) -> dict[str, Any]:
        """Return static structural inspection metadata and per-phase dependency graphs."""
        transitions_obj: dict[str, Any] = {}
        for name, tr in self._transitions.items():
            deps: dict[str, Any] = {}
            if tr.get("precondition_model") is not None:
                deps["precondition"] = tr["precondition_model"].dependencies()
            if tr.get("compute_model") is not None:
                deps["compute"] = tr["compute_model"].dependencies()
            if tr.get("postcondition_model") is not None:
                deps["postcondition"] = tr["postcondition_model"].dependencies()
            tr_def = tr["def"]
            transitions_obj[name] = {
                "kind": tr_def["kind"],
                "has_compute": tr_def["kind"] == "function",
                "preconditions": _assertion_names_from_members(tr_def.get("preconditions")),
                "postconditions": _assertion_names_from_members(tr_def.get("postconditions")),
                "has_frame": tr.get("frame") is not None,
                "dependencies": deps,
            }
        return {
            "transition_ir_version": self._envelope["transition_ir_version"],
            "name": self._envelope["name"],
            "state_type": self._envelope["state_type"],
            "identities": [
                {**id_spec, "key": list(id_spec["key"])} for id_spec in self._envelope["identities"]
            ],
            "transition_names": list(self._transitions.keys()),
            "transitions": transitions_obj,
            "entity_invariants": [
                {"kind": ei["kind"], "name": ei["name"], "type": ei["type"]}
                for ei in self._envelope["entity_invariants"]
            ],
            "state_invariants": _assertion_names_from_members(self._envelope["state_invariants"]),
            "state_summary": self._state_model.inspect(),
        }

    def _raw_state_to_core(
        self, state: Any, phase: str
    ) -> tuple[dict[str, Any] | None, list[dict[str, Any]]]:
        if _is_core_value_shape(state):
            return _coerce_core_for_ir_type(
                dict(state), self._state_root_type, self._state_types
            ), []
        if self._state_schema is not None:
            host_issues: list[dict[str, Any]] = []
            cv_val = _host_to_core_value(
                state,
                self._state_schema,
                schemas_by_name=self._state_schemas_by_name,
                strict_float=True,
                segs=(),
                host_issues=host_issues,
            )
            if host_issues:
                return None, [_schema_issue_to_transition_issue(hi, phase) for hi in host_issues]
            return cv_val, []
        plain = _host_has_state_or_event_dataclass(state)
        return _ir_py_to_core_value(plain, self._state_root_type, self._state_types), []

    def to_canonical_state_core_value(self, state: Any) -> dict[str, Any]:
        """Materialize defaults/derived fields and return canonical ``CoreValue`` for a state."""
        try:
            core, issues = self._raw_state_to_core(state, "before_state")
            if core is None or issues:
                return cv.null()
        except Exception:
            return cv.null()
        cleaned = _prepare_candidate_for_state_model(core, self._state_root_type, self._state_types)
        res = _eval_model(
            self._state_model,
            {self._state_wrapper_key: cleaned},
            [self._state_wrapper_key],
        )
        return res.get("outputs_value", {}).get(self._state_wrapper_key) or core

    toCanonicalStateCoreValue = to_canonical_state_core_value

    def state_hash(self, state: Any) -> str:
        """Compute canonical SHA-256 hex digest of ``state`` under this contract."""
        core = self.to_canonical_state_core_value(state)
        return _sha256_hex(_canonical_core_value_to_json(core))

    stateHash = state_hash

    def _bind_and_validate_snapshot(
        self,
        raw_input: Any,
        phase: str,
        allow_derived_strip: bool,
        incremental: bool,
    ) -> dict[str, Any]:
        scope = "before" if phase == "before_state" else "after"
        try:
            raw_core, conv_issues = self._raw_state_to_core(raw_input, phase)
        except Exception as err:
            return {
                "snap": None,
                "issues": [_make_issue(phase, "error", str(err), scope, "$", code="E4001")],
                "portable": True,
            }
        if raw_core is None or conv_issues:
            return {
                "snap": None,
                "issues": _sort_transition_issues(conv_issues),
                "portable": True,
            }

        bind_input = (
            _prepare_candidate_for_state_model(raw_core, self._state_root_type, self._state_types)
            if allow_derived_strip
            else raw_core
        )

        cache_key = (
            f"{phase}:{'1' if allow_derived_strip else '0'}:{core_value_to_json(bind_input)}"
        )
        if incremental:
            cached = self._validated_cache.get(cache_key)
            if cached is not None and not cached["index"]["duplicates"]:
                return {
                    "snap": cached,
                    "issues": [],
                    "portable": bool(self._state_model.inspect().get("portable", True)),
                }

        res = _eval_model(
            self._state_model,
            {self._state_wrapper_key: bind_input},
            [self._state_wrapper_key],
        )
        issues = [
            _core_diag_to_phase_issue(d, phase, self._state_strip_root, scope)
            for d in res.get("diagnostics", ())
        ]
        bound_core = res.get("outputs_value", {}).get(self._state_wrapper_key)
        portable = bool(res.get("portable", True))
        if not res.get("ok") or bound_core is None:
            return {
                "snap": None,
                "issues": _sort_transition_issues(issues),
                "portable": portable,
            }

        index = _index_entities(
            bound_core,
            self._state_root_type,
            self._state_types,
            self._identities_map,
            self._topo_order,
            self._envelope["name"],
            phase,
        )
        all_issues = _sort_transition_issues([*issues, *index["duplicates"]])
        snap_hash = _sha256_hex(_canonical_core_value_to_json(bound_core))
        snap = {"bound_core": bound_core, "hash": snap_hash, "index": index}
        if incremental and not all_issues:
            if len(self._validated_cache) >= _MAX_CACHE_ENTRIES:
                self._validated_cache.clear()
            self._validated_cache[cache_key] = snap
        return {"snap": snap, "issues": all_issues, "portable": portable}

    def _core_state_to_host(
        self,
        bound_core: Mapping[str, Any],
        phase: str,
        scope: str | None,
        issues: list[dict[str, Any]],
        *,
        max_int_bits: int | None = None,
        strict_js_safe_int: bool | None = None,
        target_cls: type[Any] | None = None,
    ) -> Any:
        eff_bits = self._max_int_bits if max_int_bits is None else max_int_bits
        eff_safe = self._strict_js_safe_int if strict_js_safe_int is None else strict_js_safe_int
        eff_cls = self._state_target_cls if target_cls is None else target_cls
        return _ir_core_to_host(
            bound_core,
            self._state_root_type,
            self._state_types,
            self._state_bigint_paths,
            ["$"],
            issues,
            phase,
            scope,
            eff_safe,
            eff_bits,
            target_cls=eff_cls,
        )

    def _raw_conflict_preview_to_host(
        self,
        raw_val: dict[str, Any] | None,
        ty: dict[str, Any] | None,
        *,
        max_int_bits: int | None = None,
        strict_js_safe_int: bool | None = None,
    ) -> Any:
        if raw_val is None:
            return None
        eff_bits = self._max_int_bits if max_int_bits is None else max_int_bits
        eff_safe = self._strict_js_safe_int if strict_js_safe_int is None else strict_js_safe_int
        scratch_issues: list[dict[str, Any]] = []
        return _ir_core_to_host(
            raw_val,
            ty,
            self._state_types,
            self._state_bigint_paths,
            ["$"],
            scratch_issues,
            "frame",
            None,
            eff_safe,
            eff_bits,
        )

    def validate_state_core(
        self, state: Any, *, allow_derived_fields: bool = False
    ) -> dict[str, Any]:
        """Validate ``state`` and return lossless ``CoreValue`` result metadata."""
        bound = self._bind_and_validate_snapshot(state, "before_state", allow_derived_fields, False)
        snap = bound["snap"]
        if snap is None or _has_error_issues(bound["issues"]):
            return {"ok": False, "portable": bound["portable"], **_slice_issues(bound["issues"])}
        sliced = _slice_issues(bound["issues"])
        ok = len(sliced["errors"]) == 0
        out: dict[str, Any] = {"ok": ok, "portable": bound["portable"], **sliced}
        if ok:
            out["value"] = snap["bound_core"]
            out["hash"] = snap["hash"]
        return out

    def validate_state(
        self,
        state: Any,
        *,
        allow_derived_fields: bool = False,
        max_int_bits: int | None = None,
        strict_js_safe_int: bool | None = None,
        target_cls: type[Any] | None = None,
    ) -> dict[str, Any]:
        """Validate ``state``, compute derived fields/hash, and convert to Python host values."""
        bound = self._bind_and_validate_snapshot(state, "before_state", allow_derived_fields, False)
        snap = bound["snap"]
        if snap is None or _has_error_issues(bound["issues"]):
            return {"ok": False, "portable": bound["portable"], **_slice_issues(bound["issues"])}
        issues = list(bound["issues"])
        host_val = self._core_state_to_host(
            snap["bound_core"],
            "before_state",
            "before",
            issues,
            max_int_bits=max_int_bits,
            strict_js_safe_int=strict_js_safe_int,
            target_cls=target_cls,
        )
        sliced = _slice_issues(issues)
        ok = len(sliced["errors"]) == 0
        out: dict[str, Any] = {"ok": ok, "portable": bound["portable"], **sliced}
        if ok:
            out["value"] = host_val
            out["hash"] = snap["hash"]
        return out

    validateState = validate_state

    def validate_state_json(
        self,
        json_text: str,
        *,
        allow_derived_fields: bool = False,
        max_int_bits: int | None = None,
        strict_js_safe_int: bool | None = None,
        target_cls: type[Any] | None = None,
    ) -> dict[str, Any]:
        """Parse ``json_text`` losslessly and validate as a state snapshot."""
        try:
            core = json_to_core_value(json_text)
        except Exception:
            return {
                "ok": False,
                "portable": True,
                **_slice_issues(
                    [
                        _make_issue(
                            "before_state", "error", "invalid state JSON", "before", code="E1001"
                        )
                    ]
                ),
            }
        return self.validate_state(
            core,
            allow_derived_fields=allow_derived_fields,
            max_int_bits=max_int_bits,
            strict_js_safe_int=strict_js_safe_int,
            target_cls=target_cls,
        )

    validateStateJson = validate_state_json

    def diff(self, before: Any, after: Any) -> dict[str, Any]:
        """Compute the persistent-identity structural diff between ``before`` and ``after``."""
        b_res = self._bind_and_validate_snapshot(before, "before_state", False, False)
        a_res = self._bind_and_validate_snapshot(after, "after_state", False, False)
        all_issues = [*b_res["issues"], *a_res["issues"]]
        b_snap = b_res["snap"]
        a_snap = a_res["snap"]
        if b_snap is None or a_snap is None:
            bh = b_snap["hash"] if b_snap is not None else ""
            ah = a_snap["hash"] if a_snap is not None else ""
            return {
                "ok": False,
                "stuttering": False,
                "has_changes": bh != ah,
                "before_hash": bh,
                "after_hash": ah,
                "by_type": {},
                "changes": [],
                "issues": _sort_transition_issues(all_issues),
            }
        return _compute_state_diff_from_indexed(
            b_snap["hash"],
            a_snap["hash"],
            b_snap["index"],
            a_snap["index"],
            self._topo_order,
            self._state_types,
            all_issues,
        )

    def _raw_event_to_core(self, event: Any, event_ty: dict[str, Any] | None) -> dict[str, Any]:
        if _is_core_value_shape(event):
            if event_ty is not None:
                return _coerce_core_for_ir_type(dict(event), event_ty, self._event_types)
            return dict(event)
        if (
            self._event_schema is not None
            and event_ty is not None
            and event_ty is self._event_root_type
        ):
            host_issues: list[dict[str, Any]] = []
            cv_val = _host_to_core_value(
                event,
                self._event_schema,
                schemas_by_name=self._event_schemas_by_name,
                strict_float=True,
                segs=(),
                host_issues=host_issues,
            )
            if host_issues:
                raise SchemaError(host_issues)
            return cv_val
        plain = _host_has_state_or_event_dataclass(event)
        return _ir_py_to_core_value(plain, event_ty, self._event_types)

    def _resolve_transition_and_event(
        self, event: Any, transition_name: str | None = None
    ) -> dict[str, Any]:
        base_event_core: dict[str, Any] | None = None
        issues: list[dict[str, Any]] = []

        if (
            self._event_model is not None
            and self._event_wrapper_key is not None
            and self._event_root_type is not None
        ):
            try:
                ev_raw_core = self._raw_event_to_core(event, self._event_root_type)
            except SchemaError as err:
                return {
                    "tr": None,
                    "bound_event": None,
                    "issues": _sort_transition_issues(
                        [_schema_issue_to_transition_issue(hi, "event") for hi in err.issues]
                    ),
                }
            except Exception as err:
                return {
                    "tr": None,
                    "bound_event": None,
                    "issues": [
                        _make_issue(
                            "event", "error", str(err), "event", "$", code="E4001", event_path="$"
                        )
                    ],
                }
            ev_res = _eval_model(
                self._event_model,
                {self._event_wrapper_key: ev_raw_core},
                [self._event_wrapper_key],
            )
            for d in ev_res.get("diagnostics", ()):
                issues.append(
                    _core_diag_to_phase_issue(d, "event", self._event_strip_root, "event")
                )
            base_event_core = ev_res.get("outputs_value", {}).get(self._event_wrapper_key)
            if not ev_res.get("ok") or base_event_core is None:
                return {
                    "tr": None,
                    "bound_event": None,
                    "issues": _sort_transition_issues(issues),
                }

        def matches_tag(tr: Mapping[str, Any], ev_core: Mapping[str, Any] | None) -> bool:
            tr_def = tr["def"]
            tag_field = tr_def.get("tag_field")
            tag_value = tr_def.get("tag_value")
            if tag_field is None or tag_value is None:
                return True
            if ev_core is None or ev_core.get("k") != "object":
                return False
            f_val = next(
                (v for k, v in ev_core.get("entries", ()) if str(k) == str(tag_field)), None
            )
            if f_val is None:
                return False
            tk = tag_value.get("k")
            if tk == "string":
                return f_val.get("k") == "string" and str(f_val["v"]) == str(tag_value["v"])
            if tk == "int":
                return f_val.get("k") == "int" and int(f_val["v"]) == int(tag_value["v"])
            if tk == "bool":
                return f_val.get("k") == "bool" and bool(f_val["v"]) is bool(tag_value["v"])
            if tk == "null":
                return f_val.get("k") == "null"
            return False

        def bind_transition_event(
            tr: Mapping[str, Any], ev_input: dict[str, Any] | None
        ) -> tuple[bool, dict[str, Any] | None, list[dict[str, Any]]]:
            tr_def = tr["def"]
            effective_ev = ev_input if ev_input is not None else base_event_core
            if not matches_tag(tr, effective_ev):
                tf = str(tr_def["tag_field"])
                return (
                    False,
                    None,
                    [
                        _make_issue(
                            "event",
                            "error",
                            f"event tag field '{tf}' did not match transition '{tr_def['name']}'",
                            f"event.{tf}",
                            f"$.{tf}",
                            code="E4001",
                            event_path=f"$.{tf}",
                        )
                    ],
                )
            ev_model = tr.get("event_model")
            ev_type = tr_def.get("event_type")
            if ev_model is not None and ev_type is not None:
                try:
                    raw_arm = (
                        effective_ev
                        if effective_ev is not None
                        else self._raw_event_to_core(event, ev_type)
                    )
                except Exception as err:
                    return (
                        False,
                        None,
                        [
                            _make_issue(
                                "event",
                                "error",
                                str(err),
                                "event",
                                "$",
                                code="E4001",
                                event_path="$",
                            )
                        ],
                    )
                arm_res = _eval_model(ev_model, {"__event": raw_arm}, ["__event"])
                errs = [
                    _core_diag_to_phase_issue(d, "event", "__event", "event")
                    for d in arm_res.get("diagnostics", ())
                ]
                bound_arm = arm_res.get("outputs_value", {}).get("__event")
                if not arm_res.get("ok") or bound_arm is None:
                    return False, None, errs
                return True, bound_arm, errs
            if effective_ev is not None:
                return True, effective_ev, []
            try:
                fallback = self._raw_event_to_core(event, None)
            except Exception as err:
                return (
                    False,
                    None,
                    [
                        _make_issue(
                            "event",
                            "error",
                            str(err),
                            "event",
                            "$",
                            code="E4001",
                            event_path="$",
                        )
                    ],
                )
            return True, fallback, []

        if transition_name is not None:
            tr = self._transitions.get(transition_name)
            if tr is None:
                return {
                    "tr": None,
                    "bound_event": None,
                    "issues": _sort_transition_issues(
                        [
                            *issues,
                            _make_issue(
                                "event",
                                "error",
                                f"unknown transition '{transition_name}'",
                                "event",
                                "$",
                                code="E4001",
                            ),
                        ]
                    ),
                }
            ok_arm, bound_arm, errs = bind_transition_event(tr, base_event_core)
            issues.extend(errs)
            if not ok_arm:
                return {
                    "tr": None,
                    "bound_event": None,
                    "issues": _sort_transition_issues(issues),
                }
            return {
                "tr": tr,
                "bound_event": bound_arm,
                "issues": _sort_transition_issues(issues),
            }

        if not self._transitions:
            return {
                "tr": None,
                "bound_event": None,
                "issues": _sort_transition_issues(
                    [
                        *issues,
                        _make_issue(
                            "event",
                            "error",
                            "no transitions defined in contract",
                            "event",
                            "$",
                            code="E4001",
                        ),
                    ]
                ),
            }

        raw_ev_obj = base_event_core
        if raw_ev_obj is None:
            try:
                raw_ev_obj = self._raw_event_to_core(event, None)
            except Exception:
                raw_ev_obj = None

        matches: list[tuple[dict[str, Any], dict[str, Any]]] = []
        for tr in self._transitions.values():
            tr_def = tr["def"]
            if (
                len(self._transitions) > 1
                and tr_def.get("tag_field") is None
                and tr_def.get("event_type") is None
            ):
                continue
            ok_arm, bound_arm, _errs = bind_transition_event(tr, base_event_core or raw_ev_obj)
            if ok_arm and bound_arm is not None:
                matches.append((tr, bound_arm))

        if len(matches) == 1:
            return {
                "tr": matches[0][0],
                "bound_event": matches[0][1],
                "issues": _sort_transition_issues(issues),
            }

        msg = (
            "event did not match any transition"
            if len(matches) == 0
            else "event ambiguously matched transitions: "
            + ", ".join(m[0]["def"]["name"] for m in matches)
        )
        return {
            "tr": None,
            "bound_event": None,
            "issues": _sort_transition_issues(
                [
                    *issues,
                    _make_issue("event", "error", msg, "event", "$", code="E4001", event_path="$"),
                ]
            ),
        }

    def _eval_frame_policy(
        self,
        tr: Mapping[str, Any],
        before_snap: Mapping[str, Any],
        bound_event: dict[str, Any] | None,
        before_entities_state: dict[str, Any],
        diff: Mapping[str, Any],
    ) -> list[dict[str, Any]]:
        frame = tr.get("frame")
        if frame is None:
            return []
        issues: list[dict[str, Any]] = []
        tr_name = str(tr["def"]["name"])
        rule_id = f"{self._envelope['name']}.{tr_name}.__frame"

        allowed_all_fields_types: set[str] = set()
        allowed_whole_fields_by_type: dict[str, set[str]] = {}
        allowed_key_all_fields: dict[str, set[str]] = {}
        allowed_key_specific_fields: dict[str, dict[str, set[str]]] = {}

        mutable_rules_spec = frame.get("mutable_entities") or ()
        runtime_mutable = tr.get("mutable_rules") or ()
        for i, rule in enumerate(mutable_rules_spec):
            runtime_rule = runtime_mutable[i] if i < len(runtime_mutable) else {}
            r_type = str(rule["type"])
            if rule.get("keys_expr") is None:
                fields = rule.get("fields")
                if not fields:
                    allowed_all_fields_types.add(r_type)
                else:
                    allowed_whole_fields_by_type.setdefault(r_type, set()).update(fields)
                continue
            keys_model = runtime_rule.get("keys_model")
            if keys_model is None:
                continue
            inputs: dict[str, Any] = {
                "before": before_snap["bound_core"],
                "before_entities": before_entities_state,
            }
            if bound_event is not None:
                inputs["event"] = bound_event
            key_res = _eval_model(keys_model, inputs, ["__keys"])
            for d in key_res.get("diagnostics", ()):
                issues.append(
                    _core_diag_to_phase_issue(d, "frame", "__keys", "before", id_override=rule_id)
                )
            raw_keys = key_res.get("outputs_value", {}).get("__keys")
            keys_list: list[str] = []
            if raw_keys is not None:
                if raw_keys.get("k") == "string":
                    keys_list.append(str(raw_keys["v"]))
                elif raw_keys.get("k") == "array":
                    for it in raw_keys.get("items", ()):
                        if it.get("k") == "string":
                            keys_list.append(str(it["v"]))
            fields = rule.get("fields")
            for k_str in keys_list:
                if not fields:
                    allowed_key_all_fields.setdefault(r_type, set()).add(k_str)
                else:
                    by_k = allowed_key_specific_fields.setdefault(r_type, {})
                    by_k.setdefault(k_str, set()).update(fields)

        allow_add = set(frame.get("allow_add") or ())
        forbid_add = set(frame.get("forbid_add") or ())
        allow_remove = set(frame.get("allow_remove") or ())
        forbid_remove = set(frame.get("forbid_remove") or ())
        default_policy = frame["default"]
        by_type = diff["by_type"]

        for t_name in self._topo_order:
            grp = by_type.get(t_name)
            if grp is None:
                continue
            can_add = t_name not in forbid_add and (
                default_policy == "allow_all" or t_name in allow_add
            )
            if not can_add:
                for item in grp["added"]:
                    after_p = item.get("after_path") or "$"
                    issues.append(
                        _make_issue(
                            "frame",
                            "error",
                            (
                                f"frame policy forbids adding '{t_name}' key"
                                f" {json_str(item['key'])} in '{tr_name}'"
                            ),
                            _scope_path_from_decl_path("after", after_p),
                            after_p,
                            code="E6001",
                            issue_id=rule_id,
                            after_path=after_p,
                            entity={"type": t_name, "key": item["key"]},
                        )
                    )
            can_remove = t_name not in forbid_remove and (
                default_policy == "allow_all" or t_name in allow_remove
            )
            if not can_remove:
                for item in grp["removed"]:
                    before_p = item.get("before_path") or "$"
                    issues.append(
                        _make_issue(
                            "frame",
                            "error",
                            (
                                f"frame policy forbids removing '{t_name}' key"
                                f" {json_str(item['key'])} in '{tr_name}'"
                            ),
                            _scope_path_from_decl_path("before", before_p),
                            before_p,
                            code="E6001",
                            issue_id=rule_id,
                            before_path=before_p,
                            entity={"type": t_name, "key": item["key"]},
                        )
                    )
            if default_policy == "preserve_unmentioned":
                for item in grp["modified"]:
                    if t_name in allowed_all_fields_types:
                        continue
                    if item["key"] in allowed_key_all_fields.get(t_name, ()):
                        continue
                    type_fields = allowed_whole_fields_by_type.get(t_name, set())
                    key_fields = allowed_key_specific_fields.get(t_name, {}).get(item["key"], set())
                    for f in item.get("modified_fields", ()):
                        if f in type_fields or f in key_fields:
                            continue
                        after_base = item.get("after_path") or "$"
                        before_base = item.get("before_path") or "$"
                        after_field = (
                            f"{after_base}.{f}"
                            if dot_spellable(f)
                            else f"{after_base}[{json_str(f)}]"
                        )
                        before_field = (
                            f"{before_base}.{f}"
                            if dot_spellable(f)
                            else f"{before_base}[{json_str(f)}]"
                        )
                        issues.append(
                            _make_issue(
                                "frame",
                                "error",
                                (
                                    f"frame policy forbids modifying '{t_name}' key"
                                    f" {json_str(item['key'])} field '{f}' in '{tr_name}'"
                                ),
                                _scope_path_from_decl_path("after", after_field),
                                after_field,
                                code="E6001",
                                issue_id=rule_id,
                                before_path=before_field,
                                after_path=after_field,
                                entity={"type": t_name, "key": item["key"]},
                            )
                        )
        return issues

    def _eval_entity_invariants(
        self,
        before_snap: Mapping[str, Any],
        after_snap: Mapping[str, Any],
        diff: Mapping[str, Any],
        before_entities: dict[str, Any],
        after_entities: dict[str, Any],
        diff_core: dict[str, Any],
        incremental: bool,
    ) -> list[dict[str, Any]]:
        if not self._entity_invariants:
            return []
        issues: list[dict[str, Any]] = []
        b_view_by_type: dict[str, dict[str, dict[str, Any]]] = {}
        if before_entities.get("k") == "object":
            for t, m in before_entities.get("entries", ()):
                b_view_by_type[str(t)] = (
                    {str(k): v for k, v in m.get("entries", ())} if m.get("k") == "object" else {}
                )
        a_view_by_type: dict[str, dict[str, dict[str, Any]]] = {}
        if after_entities.get("k") == "object":
            for t, m in after_entities.get("entries", ()):
                a_view_by_type[str(t)] = (
                    {str(k): v for k, v in m.get("entries", ())} if m.get("k") == "object" else {}
                )

        contract_name = str(self._envelope["name"])
        for idx, ei in enumerate(self._entity_invariants):
            spec = ei["spec"]
            t_name = str(spec["type"])
            b_indexed = before_snap["index"]["by_type"].get(t_name, {})
            a_indexed = after_snap["index"]["by_type"].get(t_name, {})
            b_view_map = b_view_by_type.get(t_name, {})
            a_view_map = a_view_by_type.get(t_name, {})
            grp = diff["by_type"].get(t_name)
            diff_by_key: dict[str, dict[str, Any]] = {}
            if grp is not None:
                for bucket in ("added", "removed", "moved", "modified", "unchanged"):
                    for it in grp[bucket]:
                        if it["key"] not in diff_by_key:
                            diff_by_key[it["key"]] = it

            ei_kind = ei["kind"]
            if ei_kind == "immutable":
                matched_keys = sorted(k for k in a_indexed if k in b_indexed)
                rule_id = f"{contract_name}.{t_name}.{spec['name']}"
                for key in matched_keys:
                    item = diff_by_key.get(key)
                    if incremental and item is not None and not item["modified"]:
                        continue
                    b_ent = b_indexed[key]
                    a_ent = a_indexed[key]
                    mod_set = set(item.get("modified_fields", ()) if item is not None else ())
                    for f in spec["fields"]:
                        if f not in mod_set:
                            continue
                        b_field = (
                            f"{b_ent['path']}.{f}"
                            if dot_spellable(f)
                            else f"{b_ent['path']}[{json_str(f)}]"
                        )
                        a_field = (
                            f"{a_ent['path']}.{f}"
                            if dot_spellable(f)
                            else f"{a_ent['path']}[{json_str(f)}]"
                        )
                        sev = str(spec.get("severity") or "error")
                        msg = f"immutable field '{t_name}.{f}' changed for key {json_str(key)}"
                        id_out = rule_id
                        diag_model = ei.get("diag_model")
                        if diag_model is not None:
                            diag_res = _eval_model(
                                diag_model,
                                {
                                    "before": before_snap["bound_core"],
                                    "after": after_snap["bound_core"],
                                    "before_entity": b_view_map[key],
                                    "after_entity": a_view_map[key],
                                    "entity_key": cv.str(key),
                                },
                                ["__result"],
                            )
                            diags = diag_res.get("diagnostics", ())
                            if diags:
                                d = diags[0]
                                sev = str(d["severity"])
                                msg = str(d["message"])
                                id_out = (
                                    _normalize_assert_diag_id(
                                        d, f"{contract_name}.{t_name}", self._diag_names
                                    )
                                    or rule_id
                                )
                        code_out = (
                            "E6001" if sev == "error" else ("W6001" if sev == "warn" else "I6001")
                        )
                        issues.append(
                            _make_issue(
                                "entity_invariant",
                                sev,
                                msg,
                                _scope_path_from_decl_path("after", a_field),
                                a_field,
                                code=code_out,
                                issue_id=id_out,
                                before_path=b_field,
                                after_path=a_field,
                                entity={"type": t_name, "key": key},
                            )
                        )
                continue

            if ei_kind == "monotonic":
                matched_keys = sorted(k for k in a_indexed if k in b_indexed)
                rule_id = f"{contract_name}.{t_name}.{spec['name']}"
                for key in matched_keys:
                    item = diff_by_key.get(key)
                    if (
                        incremental
                        and ei["reflexive"]
                        and item is not None
                        and not item["modified"]
                    ):
                        continue
                    b_ent = b_indexed[key]
                    a_ent = a_indexed[key]
                    b_view = b_view_map.get(key)
                    a_view = a_view_map.get(key)
                    if b_view is None or a_view is None:
                        continue
                    eval_res = _eval_model(
                        ei["model"],
                        {
                            "before_entity": b_view,
                            "after_entity": a_view,
                            "entity_key": cv.str(key),
                        },
                        ["__result"],
                    )
                    fld = str(spec["field"])
                    b_field = (
                        f"{b_ent['path']}.{fld}"
                        if dot_spellable(fld)
                        else f"{b_ent['path']}[{json_str(fld)}]"
                    )
                    a_field = (
                        f"{a_ent['path']}.{fld}"
                        if dot_spellable(fld)
                        else f"{a_ent['path']}[{json_str(fld)}]"
                    )
                    for d in eval_res.get("diagnostics", ()):
                        sev = str(spec.get("severity") or d["severity"])
                        d_code = str(d["code"])
                        code_out = (
                            ("E6001" if sev == "error" else ("W6001" if sev == "warn" else "I6001"))
                            if d_code in ("E6001", "W6001", "I6001")
                            else d_code
                        )
                        issues.append(
                            _make_issue(
                                "entity_invariant",
                                sev,
                                str(d["message"]),
                                _scope_path_from_decl_path("after", a_field),
                                a_field,
                                code=code_out,
                                issue_id=(
                                    _normalize_assert_diag_id(
                                        d, f"{contract_name}.{t_name}", self._diag_names
                                    )
                                    or rule_id
                                ),
                                before_path=b_field,
                                after_path=a_field,
                                entity={"type": t_name, "key": key},
                            )
                        )
                continue

            # Predicate rules (`on_matched`, `on_added`, `on_removed`)
            p_kind = str(spec["kind"])
            if p_kind == "on_matched":
                keys = sorted(k for k in a_indexed if k in b_indexed)
            elif p_kind == "on_added":
                keys = sorted(k for k in a_indexed if k not in b_indexed)
            else:
                keys = sorted(k for k in b_indexed if k not in a_indexed)

            for key in keys:
                b_ent = b_indexed.get(key)
                a_ent = a_indexed.get(key)
                b_view = b_view_map.get(key)
                a_view = a_view_map.get(key)
                item = diff_by_key.get(key)
                decl_path = (
                    a_ent["path"]
                    if a_ent is not None
                    else (b_ent["path"] if b_ent is not None else "$")
                )
                scope_path = (
                    _scope_path_from_decl_path("after", a_ent["path"])
                    if a_ent is not None
                    else _scope_path_from_decl_path("before", b_ent["path"])
                )

                cache_key: str | None = None
                if incremental and ei["local_only"]:
                    mod_fields = item.get("modified_fields", ()) if item is not None else ()
                    cache_key = "\0".join(
                        [
                            str(idx),
                            key,
                            core_value_to_json(b_view) if b_view is not None else "",
                            core_value_to_json(a_view) if a_view is not None else "",
                            "1" if (item is not None and item["moved"]) else "0",
                            _canonical_compact_str_list(mod_fields),
                        ]
                    )
                    cached = self._local_entity_cache.get(cache_key)
                    if cached is not None:
                        for c in cached:
                            cloned = dict(c)
                            cloned["path"] = scope_path
                            cloned["decl_path"] = decl_path
                            if b_ent is not None:
                                cloned["before_path"] = b_ent["path"]
                            else:
                                cloned.pop("before_path", None)
                            if a_ent is not None:
                                cloned["after_path"] = a_ent["path"]
                            else:
                                cloned.pop("after_path", None)
                            cloned["entity"] = {"type": t_name, "key": key}
                            issues.append(cloned)
                        continue

                inputs: dict[str, Any] = {"entity_key": cv.str(key)}
                if ei["include_before"]:
                    inputs["before"] = before_snap["bound_core"]
                if ei["include_after"]:
                    inputs["after"] = after_snap["bound_core"]
                if p_kind != "on_added" and b_view is not None:
                    inputs["before_entity"] = b_view
                if p_kind != "on_removed" and a_view is not None:
                    inputs["after_entity"] = a_view
                if p_kind == "on_matched" and item is not None:
                    inputs["moved"] = cv.bool(bool(item["moved"]))
                    inputs["modified_fields"] = cv.arr([cv.str(f) for f in item["modified_fields"]])
                if ei["include_entities"]:
                    inputs["before_entities"] = before_entities
                    inputs["after_entities"] = after_entities
                if ei["include_diff"]:
                    inputs["diff"] = diff_core

                eval_res = _eval_model(ei["model"], inputs, ["__result"])
                rel_issues: list[dict[str, Any]] = []
                for d in eval_res.get("diagnostics", ()):
                    sev = str(spec.get("severity") or d["severity"])
                    d_code = str(d["code"])
                    code_out = (
                        ("E6001" if sev == "error" else ("W6001" if sev == "warn" else "I6001"))
                        if d_code in ("E6001", "W6001", "I6001")
                        else d_code
                    )
                    rel_issues.append(
                        _make_issue(
                            "entity_invariant",
                            sev,
                            str(d["message"]),
                            scope_path,
                            decl_path,
                            code=code_out,
                            issue_id=(
                                _normalize_assert_diag_id(
                                    d, f"{contract_name}.{t_name}", self._diag_names
                                )
                                or f"{contract_name}.{t_name}.{spec['name']}"
                            ),
                            before_path=b_ent["path"] if b_ent is not None else None,
                            after_path=a_ent["path"] if a_ent is not None else None,
                            entity={"type": t_name, "key": key},
                        )
                    )
                if cache_key is not None:
                    if len(self._local_entity_cache) >= _MAX_CACHE_ENTRIES:
                        self._local_entity_cache.clear()
                    self._local_entity_cache[cache_key] = rel_issues
                issues.extend(rel_issues)

        return issues

    def _eval_post_and_state_invariants(
        self,
        before_snap: Mapping[str, Any],
        after_snap: Mapping[str, Any],
        before_entities: dict[str, Any],
        after_entities: dict[str, Any],
        diff_core: dict[str, Any],
        tr: Mapping[str, Any] | None,
        bound_event: dict[str, Any] | None,
        run_postconditions: bool,
    ) -> list[dict[str, Any]]:
        issues: list[dict[str, Any]] = []
        contract_name = str(self._envelope["name"])
        if run_postconditions and tr is not None and tr.get("postcondition_model") is not None:
            inputs: dict[str, Any] = {
                "before": before_snap["bound_core"],
                "after": after_snap["bound_core"],
            }
            if bound_event is not None:
                inputs["event"] = bound_event
            if tr.get("include_entities_in_post"):
                inputs["before_entities"] = before_entities
                inputs["after_entities"] = after_entities
            if tr.get("include_diff_in_post"):
                inputs["diff"] = diff_core
            res = _eval_model(tr["postcondition_model"], inputs, ["__result"])
            scope_prefix = f"{contract_name}.{tr['def']['name']}"
            for d in res.get("diagnostics", ()):
                issues.append(
                    _core_diag_to_phase_issue(
                        d,
                        "postcondition",
                        "__result",
                        "after",
                        id_override=_normalize_assert_diag_id(d, scope_prefix, self._diag_names),
                    )
                )

        if self._state_invariant is not None:
            si = self._state_invariant
            inputs = {
                "before": before_snap["bound_core"],
                "after": after_snap["bound_core"],
            }
            if si["include_entities"]:
                inputs["before_entities"] = before_entities
                inputs["after_entities"] = after_entities
            if si["include_diff"]:
                inputs["diff"] = diff_core
            res = _eval_model(si["model"], inputs, ["__result"])
            for d in res.get("diagnostics", ()):
                issues.append(
                    _core_diag_to_phase_issue(
                        d,
                        "state_invariant",
                        "__result",
                        "after",
                        id_override=_normalize_assert_diag_id(d, contract_name, self._diag_names),
                    )
                )
        return issues

    def _run_precondition_and_compute(
        self,
        before_snap: Mapping[str, Any],
        tr: Mapping[str, Any],
        bound_event: dict[str, Any] | None,
        before_entities: dict[str, Any],
        incremental: bool,
    ) -> dict[str, Any]:
        issues: list[dict[str, Any]] = []
        portable = True
        tr_name = str(tr["def"]["name"])
        contract_name = str(self._envelope["name"])

        pre_model = tr.get("precondition_model")
        if pre_model is not None:
            inputs: dict[str, Any] = {"before": before_snap["bound_core"]}
            if bound_event is not None:
                inputs["event"] = bound_event
            if tr.get("include_before_entities_in_pre"):
                inputs["before_entities"] = before_entities
            res = _eval_model(pre_model, inputs, ["__result"])
            portable = portable and bool(res.get("portable", True))
            scope_prefix = f"{contract_name}.{tr_name}"
            for d in res.get("diagnostics", ()):
                issues.append(
                    _core_diag_to_phase_issue(
                        d,
                        "precondition",
                        "__result",
                        "before",
                        id_override=_normalize_assert_diag_id(d, scope_prefix, self._diag_names),
                    )
                )
            if not res.get("ok") or _has_error_issues(issues):
                return {
                    "ok": False,
                    "computed_snap": None,
                    "issues": _sort_transition_issues(issues),
                    "portable": portable,
                }

        comp_model = tr.get("compute_model")
        if comp_model is None:
            return {
                "ok": True,
                "computed_snap": None,
                "issues": _sort_transition_issues(issues),
                "portable": portable,
            }

        comp_inputs: dict[str, Any] = {"before": before_snap["bound_core"]}
        if bound_event is not None:
            comp_inputs["event"] = bound_event
        if tr.get("include_before_entities_in_compute"):
            comp_inputs["before_entities"] = before_entities
        comp_res = _eval_model(comp_model, comp_inputs, ["__result"])
        portable = portable and bool(comp_res.get("portable", True))
        for d in comp_res.get("diagnostics", ()):
            issues.append(_core_diag_to_phase_issue(d, "compute", "__result", "after"))
        raw_next = comp_res.get("outputs_value", {}).get("__result")
        if not comp_res.get("ok") or raw_next is None or _has_error_issues(issues):
            return {
                "ok": False,
                "computed_snap": None,
                "issues": _sort_transition_issues(issues),
                "portable": portable,
            }

        after_res = self._bind_and_validate_snapshot(raw_next, "after_state", True, incremental)
        portable = portable and bool(after_res["portable"])
        issues.extend(after_res["issues"])
        if after_res["snap"] is None or _has_error_issues(after_res["issues"]):
            return {
                "ok": False,
                "computed_snap": None,
                "issues": _sort_transition_issues(issues),
                "portable": portable,
            }

        return {
            "ok": True,
            "computed_snap": after_res["snap"],
            "issues": _sort_transition_issues(issues),
            "portable": portable,
        }

    def check_invariants_core(
        self, before: Any, after: Any, *, incremental: bool = True
    ) -> dict[str, Any]:
        """Verify structural, entity, and state invariants keeping ``CoreValue`` states lossless."""
        b_res = self._bind_and_validate_snapshot(before, "before_state", False, incremental)
        a_res = self._bind_and_validate_snapshot(after, "after_state", False, incremental)
        early = [*b_res["issues"], *a_res["issues"]]
        b_snap = b_res["snap"]
        a_snap = a_res["snap"]
        if b_snap is None or a_snap is None or _has_error_issues(early):
            return {
                "ok": False,
                "portable": bool(b_res["portable"] and a_res["portable"]),
                **_slice_issues(early),
            }

        diff = _compute_state_diff_from_indexed(
            b_snap["hash"],
            a_snap["hash"],
            b_snap["index"],
            a_snap["index"],
            self._topo_order,
            self._state_types,
            [],
        )
        before_entities = _build_entities_map_core_value(
            b_snap["index"], self._topo_order, self._state_types, "before"
        )
        after_entities = _build_entities_map_core_value(
            a_snap["index"], self._topo_order, self._state_types, "after"
        )
        diff_core = _diff_to_core_value(diff, self._topo_order)

        issues = [*early]
        issues.extend(
            self._eval_entity_invariants(
                b_snap, a_snap, diff, before_entities, after_entities, diff_core, incremental
            )
        )
        issues.extend(
            self._eval_post_and_state_invariants(
                b_snap, a_snap, before_entities, after_entities, diff_core, None, None, False
            )
        )
        sliced = _slice_issues(issues)
        ok = len(sliced["errors"]) == 0
        out: dict[str, Any] = {
            "ok": ok,
            "portable": bool(b_res["portable"] and a_res["portable"]),
            "before_hash": b_snap["hash"],
            "after_hash": a_snap["hash"],
            "stuttering": diff["stuttering"],
            "before_state": b_snap["bound_core"],
            "diff": diff,
            **sliced,
        }
        if ok:
            out["after_state"] = a_snap["bound_core"]
        return out

    def check_invariants(
        self,
        before: Any,
        after: Any,
        *,
        incremental: bool = True,
        max_int_bits: int | None = None,
        strict_js_safe_int: bool | None = None,
        target_cls: type[Any] | None = None,
    ) -> dict[str, Any]:
        """Verify structural, entity, and state invariants between ``before`` and ``after``."""
        core_res = self.check_invariants_core(before, after, incremental=incremental)
        if "before_state" not in core_res:
            return core_res
        issues = list(core_res["issues"])
        before_host = self._core_state_to_host(
            core_res["before_state"],
            "before_state",
            "before",
            issues,
            max_int_bits=max_int_bits,
            strict_js_safe_int=strict_js_safe_int,
            target_cls=target_cls,
        )
        after_raw = core_res.get("after_state")
        after_host = (
            self._core_state_to_host(
                after_raw,
                "after_state",
                "after",
                issues,
                max_int_bits=max_int_bits,
                strict_js_safe_int=strict_js_safe_int,
                target_cls=target_cls,
            )
            if after_raw is not None
            else None
        )
        sliced = _slice_issues(issues)
        ok = len(sliced["errors"]) == 0
        out: dict[str, Any] = {
            "ok": ok,
            "portable": core_res["portable"],
            "before_hash": core_res["before_hash"],
            "after_hash": core_res["after_hash"],
            "stuttering": core_res["stuttering"],
            "before_state": before_host,
            "diff": core_res["diff"],
            **sliced,
        }
        if ok and after_raw is not None:
            out["after_state"] = after_host
        return out

    checkInvariants = check_invariants

    def apply_core(
        self, before: Any, event: Any, *, transition: str | None = None, incremental: bool = True
    ) -> dict[str, Any]:
        """Apply a functional transition keeping ``CoreValue`` states lossless."""
        b_res = self._bind_and_validate_snapshot(before, "before_state", False, incremental)
        ev_res = self._resolve_transition_and_event(event, transition)
        early = [*b_res["issues"], *ev_res["issues"]]
        b_snap = b_res["snap"]
        tr = ev_res["tr"]
        if b_snap is None or tr is None or _has_error_issues(early):
            out: dict[str, Any] = {
                "ok": False,
                "portable": bool(b_res["portable"]),
                **_slice_issues(early),
            }
            if tr is not None:
                out["transition"] = tr["def"]["name"]
            return out

        tr_def = tr["def"]
        tr_name = str(tr_def["name"])
        if tr_def["kind"] != "function":
            return {
                "ok": False,
                "portable": bool(b_res["portable"]),
                "transition": tr_name,
                **_slice_issues(
                    [
                        *early,
                        _make_issue(
                            "compute",
                            "error",
                            (
                                f"cannot call apply() on relational transition '{tr_name}';"
                                " use check()"
                            ),
                            "after",
                            "$",
                            code="E4001",
                        ),
                    ]
                ),
            }

        before_entities = _build_entities_map_core_value(
            b_snap["index"], self._topo_order, self._state_types, "before"
        )
        comp = self._run_precondition_and_compute(
            b_snap, tr, ev_res["bound_event"], before_entities, incremental
        )
        if not comp["ok"] or comp["computed_snap"] is None:
            return {
                "ok": False,
                "portable": bool(b_res["portable"] and comp["portable"]),
                "transition": tr_name,
                **_slice_issues([*early, *comp["issues"]]),
            }

        a_snap = comp["computed_snap"]
        diff = _compute_state_diff_from_indexed(
            b_snap["hash"],
            a_snap["hash"],
            b_snap["index"],
            a_snap["index"],
            self._topo_order,
            self._state_types,
            [],
        )
        after_entities = _build_entities_map_core_value(
            a_snap["index"], self._topo_order, self._state_types, "after"
        )
        diff_core = _diff_to_core_value(diff, self._topo_order)

        issues = [*early, *comp["issues"]]
        issues.extend(
            self._eval_frame_policy(tr, b_snap, ev_res["bound_event"], before_entities, diff)
        )
        issues.extend(
            self._eval_entity_invariants(
                b_snap, a_snap, diff, before_entities, after_entities, diff_core, incremental
            )
        )
        issues.extend(
            self._eval_post_and_state_invariants(
                b_snap,
                a_snap,
                before_entities,
                after_entities,
                diff_core,
                tr,
                ev_res["bound_event"],
                True,
            )
        )
        sliced = _slice_issues(issues)
        ok = len(sliced["errors"]) == 0
        out = {
            "ok": ok,
            "portable": bool(b_res["portable"] and comp["portable"]),
            "transition": tr_name,
            "before_hash": b_snap["hash"],
            "after_hash": a_snap["hash"],
            "stuttering": diff["stuttering"],
            "before_state": b_snap["bound_core"],
            "diff": diff,
            **sliced,
        }
        if ok:
            out["after_state"] = a_snap["bound_core"]
        return out

    def apply(
        self,
        before: Any,
        event: Any,
        *,
        transition: str | None = None,
        incremental: bool = True,
        max_int_bits: int | None = None,
        strict_js_safe_int: bool | None = None,
        target_cls: type[Any] | None = None,
    ) -> dict[str, Any]:
        """Compute and verify the next state from ``before`` and ``event``."""
        core_res = self.apply_core(before, event, transition=transition, incremental=incremental)
        if "before_state" not in core_res:
            return core_res
        issues = list(core_res["issues"])
        before_host = self._core_state_to_host(
            core_res["before_state"],
            "before_state",
            "before",
            issues,
            max_int_bits=max_int_bits,
            strict_js_safe_int=strict_js_safe_int,
            target_cls=target_cls,
        )
        after_raw = core_res.get("after_state")
        after_host = (
            self._core_state_to_host(
                after_raw,
                "after_state",
                "after",
                issues,
                max_int_bits=max_int_bits,
                strict_js_safe_int=strict_js_safe_int,
                target_cls=target_cls,
            )
            if after_raw is not None
            else None
        )
        sliced = _slice_issues(issues)
        ok = len(sliced["errors"]) == 0
        out: dict[str, Any] = {
            "ok": ok,
            "portable": core_res["portable"],
            "transition": core_res["transition"],
            "before_hash": core_res["before_hash"],
            "after_hash": core_res["after_hash"],
            "stuttering": core_res["stuttering"],
            "before_state": before_host,
            "diff": core_res["diff"],
            **sliced,
        }
        if ok and after_raw is not None:
            out["after_state"] = after_host
        return out

    def check_core(
        self,
        before: Any,
        event: Any,
        after: Any,
        *,
        transition: str | None = None,
        incremental: bool = True,
        enforce_deterministic_match: bool = True,
    ) -> dict[str, Any]:
        """Verify an observed transition keeping ``CoreValue`` lossless."""
        b_res = self._bind_and_validate_snapshot(before, "before_state", False, incremental)
        ev_res = self._resolve_transition_and_event(event, transition)
        early12 = [*b_res["issues"], *ev_res["issues"]]
        b_snap = b_res["snap"]
        tr = ev_res["tr"]
        if b_snap is None or tr is None or _has_error_issues(early12):
            out: dict[str, Any] = {
                "ok": False,
                "portable": bool(b_res["portable"]),
                **_slice_issues(early12),
            }
            if tr is not None:
                out["transition"] = tr["def"]["name"]
            return out

        tr_def = tr["def"]
        tr_name = str(tr_def["name"])
        before_entities = _build_entities_map_core_value(
            b_snap["index"], self._topo_order, self._state_types, "before"
        )
        comp = self._run_precondition_and_compute(
            b_snap, tr, ev_res["bound_event"], before_entities, incremental
        )
        if not comp["ok"]:
            return {
                "ok": False,
                "portable": bool(b_res["portable"] and comp["portable"]),
                "transition": tr_name,
                **_slice_issues([*early12, *comp["issues"]]),
            }

        a_res = self._bind_and_validate_snapshot(after, "after_state", False, incremental)
        a_snap = a_res["snap"]
        if a_snap is None or _has_error_issues(a_res["issues"]):
            return {
                "ok": False,
                "portable": bool(b_res["portable"] and comp["portable"] and a_res["portable"]),
                "transition": tr_name,
                **_slice_issues([*early12, *comp["issues"], *a_res["issues"]]),
            }

        issues = [*early12, *comp["issues"], *a_res["issues"]]
        computed_snap = comp["computed_snap"]
        if (
            tr_def["kind"] == "function"
            and enforce_deterministic_match
            and computed_snap is not None
            and computed_snap["hash"] != a_snap["hash"]
        ):
            issues.append(
                _make_issue(
                    "postcondition",
                    "error",
                    (
                        "observed after state does not match deterministic"
                        f" compute() output of '{tr_name}'"
                    ),
                    "after",
                    "$",
                    code="E6001",
                    issue_id=f"{self._envelope['name']}.{tr_name}.__deterministic_match",
                    after_path="$",
                )
            )

        diff = _compute_state_diff_from_indexed(
            b_snap["hash"],
            a_snap["hash"],
            b_snap["index"],
            a_snap["index"],
            self._topo_order,
            self._state_types,
            [],
        )
        after_entities = _build_entities_map_core_value(
            a_snap["index"], self._topo_order, self._state_types, "after"
        )
        diff_core = _diff_to_core_value(diff, self._topo_order)

        issues.extend(
            self._eval_frame_policy(tr, b_snap, ev_res["bound_event"], before_entities, diff)
        )
        issues.extend(
            self._eval_entity_invariants(
                b_snap, a_snap, diff, before_entities, after_entities, diff_core, incremental
            )
        )
        issues.extend(
            self._eval_post_and_state_invariants(
                b_snap,
                a_snap,
                before_entities,
                after_entities,
                diff_core,
                tr,
                ev_res["bound_event"],
                True,
            )
        )
        sliced = _slice_issues(issues)
        ok = len(sliced["errors"]) == 0
        out = {
            "ok": ok,
            "portable": bool(b_res["portable"] and comp["portable"] and a_res["portable"]),
            "transition": tr_name,
            "before_hash": b_snap["hash"],
            "after_hash": a_snap["hash"],
            "stuttering": diff["stuttering"],
            "before_state": b_snap["bound_core"],
            "diff": diff,
            **sliced,
        }
        if ok:
            out["after_state"] = a_snap["bound_core"]
        return out

    def check(
        self,
        before: Any,
        event: Any,
        after: Any,
        *,
        transition: str | None = None,
        incremental: bool = True,
        enforce_deterministic_match: bool = True,
        max_int_bits: int | None = None,
        strict_js_safe_int: bool | None = None,
        target_cls: type[Any] | None = None,
    ) -> dict[str, Any]:
        """Verify an observed transition ``(before, event, after)`` and return Python values."""
        core_res = self.check_core(
            before,
            event,
            after,
            transition=transition,
            incremental=incremental,
            enforce_deterministic_match=enforce_deterministic_match,
        )
        if "before_state" not in core_res:
            return core_res
        issues = list(core_res["issues"])
        before_host = self._core_state_to_host(
            core_res["before_state"],
            "before_state",
            "before",
            issues,
            max_int_bits=max_int_bits,
            strict_js_safe_int=strict_js_safe_int,
            target_cls=target_cls,
        )
        after_raw = core_res.get("after_state")
        after_host = (
            self._core_state_to_host(
                after_raw,
                "after_state",
                "after",
                issues,
                max_int_bits=max_int_bits,
                strict_js_safe_int=strict_js_safe_int,
                target_cls=target_cls,
            )
            if after_raw is not None
            else None
        )
        sliced = _slice_issues(issues)
        ok = len(sliced["errors"]) == 0
        out: dict[str, Any] = {
            "ok": ok,
            "portable": core_res["portable"],
            "transition": core_res["transition"],
            "before_hash": core_res["before_hash"],
            "after_hash": core_res["after_hash"],
            "stuttering": core_res["stuttering"],
            "before_state": before_host,
            "diff": core_res["diff"],
            **sliced,
        }
        if ok and after_raw is not None:
            out["after_state"] = after_host
        return out

    def _run_simulate_trace_impl(
        self,
        initial_state: Any,
        steps: Sequence[Any],
        *,
        max_steps: int | None,
        stop_on_error: bool,
        incremental: bool,
        use_core: bool,
        max_int_bits: int | None = None,
        strict_js_safe_int: bool | None = None,
        target_cls: type[Any] | None = None,
    ) -> dict[str, Any]:
        init = (
            self.validate_state_core(initial_state)
            if use_core
            else self.validate_state(
                initial_state,
                max_int_bits=max_int_bits,
                strict_js_safe_int=strict_js_safe_int,
                target_cls=target_cls,
            )
        )
        if not init["ok"] or "value" not in init:
            return {
                "ok": False,
                "states": [],
                "hashes": [],
                "steps": [],
                **_slice_issues(init["issues"]),
            }

        eff_max = len(steps) if max_steps is None else max_steps
        if len(steps) > eff_max:
            return {
                "ok": False,
                "states": [init["value"]],
                "hashes": [init["hash"]],
                "steps": [],
                **_slice_issues(
                    [
                        *init["issues"],
                        _make_issue(
                            "event",
                            "error",
                            f"trace length {len(steps)} exceeds maxSteps={eff_max}",
                            "event",
                            "$",
                            code="E6001",
                            issue_id=f"{self._envelope['name']}.__max_steps",
                        ),
                    ]
                ),
            }

        states: list[Any] = [init["value"]]
        hashes: list[str] = [init["hash"]]
        step_results: list[dict[str, Any]] = []
        all_issues = list(init["issues"])
        current = init["value"]
        ok = True

        for i, raw_step in enumerate(steps):
            event, transition = _extract_state_ref_from_step(raw_step)
            if use_core:
                step_res = self.apply_core(
                    current, event, transition=transition, incremental=incremental
                )
            else:
                step_res = self.apply(
                    current,
                    event,
                    transition=transition,
                    incremental=incremental,
                    max_int_bits=max_int_bits,
                    strict_js_safe_int=strict_js_safe_int,
                    target_cls=target_cls,
                )
            step_entry: dict[str, Any] = {"index": i, "ok": step_res["ok"]}
            if "transition" in step_res:
                step_entry["transition"] = step_res["transition"]
            if "before_hash" in step_res:
                step_entry["before_hash"] = step_res["before_hash"]
            if "after_hash" in step_res:
                step_entry["after_hash"] = step_res["after_hash"]
            if "stuttering" in step_res:
                step_entry["stuttering"] = step_res["stuttering"]
            if "diff" in step_res:
                step_entry["diff"] = step_res["diff"]
            if "after_state" in step_res:
                step_entry["state"] = step_res["after_state"]
            step_entry["issues"] = step_res["issues"]
            step_results.append(step_entry)
            all_issues.extend(step_res["issues"])
            if not step_res["ok"] or "after_state" not in step_res:
                ok = False
                if stop_on_error:
                    break
            else:
                current = step_res["after_state"]
                states.append(current)
                hashes.append(step_res["after_hash"])

        sliced = _slice_issues(all_issues)
        ok = ok and len(sliced["errors"]) == 0
        out: dict[str, Any] = {
            "ok": ok,
            "states": states,
            "hashes": hashes,
            "steps": step_results,
            **sliced,
        }
        if states:
            out["final_state"] = states[-1]
            out["final_hash"] = hashes[-1]
        return out

    def simulate_trace_core(
        self,
        initial_state: Any,
        steps: Sequence[Any],
        *,
        max_steps: int | None = None,
        stop_on_error: bool = True,
        incremental: bool = True,
    ) -> dict[str, Any]:
        """Simulate an event trace from ``initial_state`` keeping ``CoreValue`` states lossless."""
        return self._run_simulate_trace_impl(
            initial_state,
            steps,
            max_steps=max_steps,
            stop_on_error=stop_on_error,
            incremental=incremental,
            use_core=True,
        )

    def simulate_trace(
        self,
        initial_state: Any,
        steps: Sequence[Any],
        *,
        max_steps: int | None = None,
        stop_on_error: bool = True,
        incremental: bool = True,
        max_int_bits: int | None = None,
        strict_js_safe_int: bool | None = None,
        target_cls: type[Any] | None = None,
    ) -> dict[str, Any]:
        """Simulate an event trace from ``initial_state`` checking all invariants per step."""
        return self._run_simulate_trace_impl(
            initial_state,
            steps,
            max_steps=max_steps,
            stop_on_error=stop_on_error,
            incremental=incremental,
            use_core=False,
            max_int_bits=max_int_bits,
            strict_js_safe_int=strict_js_safe_int,
            target_cls=target_cls,
        )

    simulateTrace = simulate_trace

    def _run_check_trace_impl(
        self,
        states: Sequence[Any],
        steps: Sequence[Any],
        *,
        enforce_deterministic_match: bool,
        incremental: bool,
        use_core: bool,
        max_int_bits: int | None = None,
        strict_js_safe_int: bool | None = None,
        target_cls: type[Any] | None = None,
    ) -> dict[str, Any]:
        if len(states) != len(steps) + 1:
            return {
                "ok": False,
                "states": [],
                "hashes": [],
                "steps": [],
                **_slice_issues(
                    [
                        _make_issue(
                            "event",
                            "error",
                            (
                                "checkTrace expects states.length === steps.length + 1"
                                f" (got {len(states)} vs {len(steps)})"
                            ),
                            "event",
                            "$",
                            code="E6001",
                            issue_id=f"{self._envelope['name']}.__trace_length",
                        )
                    ]
                ),
            }

        init = (
            self.validate_state_core(states[0])
            if use_core
            else self.validate_state(
                states[0],
                max_int_bits=max_int_bits,
                strict_js_safe_int=strict_js_safe_int,
                target_cls=target_cls,
            )
        )
        if not init["ok"] or "value" not in init:
            return {
                "ok": False,
                "states": [],
                "hashes": [],
                "steps": [],
                **_slice_issues(init["issues"]),
            }

        out_states: list[Any] = [init["value"]]
        hashes: list[str] = [init["hash"]]
        step_results: list[dict[str, Any]] = []
        all_issues = list(init["issues"])
        ok = True

        for i, raw_step in enumerate(steps):
            event, transition = _extract_state_ref_from_step(raw_step)
            if use_core:
                step_res = self.check_core(
                    states[i],
                    event,
                    states[i + 1],
                    transition=transition,
                    incremental=incremental,
                    enforce_deterministic_match=enforce_deterministic_match,
                )
            else:
                step_res = self.check(
                    states[i],
                    event,
                    states[i + 1],
                    transition=transition,
                    incremental=incremental,
                    enforce_deterministic_match=enforce_deterministic_match,
                    max_int_bits=max_int_bits,
                    strict_js_safe_int=strict_js_safe_int,
                    target_cls=target_cls,
                )
            step_entry: dict[str, Any] = {"index": i, "ok": step_res["ok"]}
            if "transition" in step_res:
                step_entry["transition"] = step_res["transition"]
            if "before_hash" in step_res:
                step_entry["before_hash"] = step_res["before_hash"]
            if "after_hash" in step_res:
                step_entry["after_hash"] = step_res["after_hash"]
            if "stuttering" in step_res:
                step_entry["stuttering"] = step_res["stuttering"]
            if "diff" in step_res:
                step_entry["diff"] = step_res["diff"]
            if "after_state" in step_res:
                step_entry["state"] = step_res["after_state"]
            step_entry["issues"] = step_res["issues"]
            step_results.append(step_entry)
            all_issues.extend(step_res["issues"])
            if not step_res["ok"]:
                ok = False
            if "after_state" in step_res:
                out_states.append(step_res["after_state"])
            if "after_hash" in step_res:
                hashes.append(step_res["after_hash"])

        sliced = _slice_issues(all_issues)
        ok = ok and len(sliced["errors"]) == 0
        out: dict[str, Any] = {
            "ok": ok,
            "states": out_states,
            "hashes": hashes,
            "steps": step_results,
            **sliced,
        }
        if ok and out_states:
            out["final_state"] = out_states[-1]
            out["final_hash"] = hashes[-1]
        return out

    def check_trace_core(
        self,
        states: Sequence[Any],
        steps: Sequence[Any],
        *,
        enforce_deterministic_match: bool = True,
        incremental: bool = True,
    ) -> dict[str, Any]:
        """Verify an observed trace keeping ``CoreValue`` states lossless."""
        return self._run_check_trace_impl(
            states,
            steps,
            enforce_deterministic_match=enforce_deterministic_match,
            incremental=incremental,
            use_core=True,
        )

    def check_trace(
        self,
        states: Sequence[Any],
        steps: Sequence[Any],
        *,
        enforce_deterministic_match: bool = True,
        incremental: bool = True,
        max_int_bits: int | None = None,
        strict_js_safe_int: bool | None = None,
        target_cls: type[Any] | None = None,
    ) -> dict[str, Any]:
        """Verify an observed state/step trace against all transition rules and invariants."""
        return self._run_check_trace_impl(
            states,
            steps,
            enforce_deterministic_match=enforce_deterministic_match,
            incremental=incremental,
            use_core=False,
            max_int_bits=max_int_bits,
            strict_js_safe_int=strict_js_safe_int,
            target_cls=target_cls,
        )

    checkTrace = check_trace

    def _run_concurrent_merge_impl(
        self,
        base: Any,
        left: Any,
        right: Any,
        *,
        policy: str,
        expected_state_hash: str | None,
        candidate_merged: Any,
        custom_resolver: Callable[[dict[str, Any]], Any] | None,
        incremental: bool,
        use_core: bool,
        max_int_bits: int | None = None,
        strict_js_safe_int: bool | None = None,
        target_cls: type[Any] | None = None,
    ) -> dict[str, Any]:
        if policy not in _VALID_MERGE_POLICIES:
            raise ValueError(f"unknown merge policy: {policy!r}")

        base_res = self._bind_and_validate_snapshot(base, "before_state", False, incremental)
        left_res = self._bind_and_validate_snapshot(left, "after_state", False, incremental)
        right_res = self._bind_and_validate_snapshot(right, "after_state", False, incremental)
        pre_issues = _sort_transition_issues(
            [*base_res["issues"], *left_res["issues"], *right_res["issues"]]
        )
        b_snap = base_res["snap"]
        l_snap = left_res["snap"]
        r_snap = right_res["snap"]
        if b_snap is None or l_snap is None or r_snap is None or _has_error_issues(pre_issues):
            return {"ok": False, "policy": policy, "conflicts": [], "issues": pre_issues}

        if (
            policy == "optimistic_serialize"
            and expected_state_hash is not None
            and b_snap["hash"] != expected_state_hash
        ):
            msg = (
                f"optimistic_serialize expected base hash {expected_state_hash}"
                f" but observed {b_snap['hash']}"
            )
            conflict = _make_merge_conflict(
                "modify_modify",
                "$",
                "$",
                msg,
                base=b_snap["hash"] if not use_core else cv.str(b_snap["hash"]),
            )
            return {
                "ok": False,
                "policy": policy,
                "conflicts": [conflict],
                "issues": _sort_transition_issues(
                    [
                        *pre_issues,
                        _make_issue(
                            "frame",
                            "error",
                            msg,
                            "$",
                            "$",
                            code="E6001",
                            issue_id=f"{self._envelope['name']}.__optimistic_serialize",
                        ),
                    ]
                ),
            }

        if policy == "custom_domain_resolver" and candidate_merged is not None:
            inv_res = (
                self.check_invariants_core(base, candidate_merged, incremental=incremental)
                if use_core
                else self.check_invariants(
                    base,
                    candidate_merged,
                    incremental=incremental,
                    max_int_bits=max_int_bits,
                    strict_js_safe_int=strict_js_safe_int,
                    target_cls=target_cls,
                )
            )
            out: dict[str, Any] = {
                "ok": inv_res["ok"],
                "policy": policy,
                "conflicts": [],
                "issues": _sort_transition_issues([*pre_issues, *inv_res["issues"]]),
            }
            if "after_state" in inv_res:
                out["merged_state"] = inv_res["after_state"]
                out["merged_hash"] = inv_res["after_hash"]
            return out

        def wrapped_resolver(c: dict[str, Any]) -> dict[str, Any] | None:
            if custom_resolver is None:
                return None
            host_c = dict(c)
            if not use_core:
                for ck in ("base", "left", "right"):
                    if ck in host_c and _is_core_value_shape(host_c[ck]):
                        host_c[ck] = self._raw_conflict_preview_to_host(
                            host_c[ck],
                            None,
                            max_int_bits=max_int_bits,
                            strict_js_safe_int=strict_js_safe_int,
                        )
            chosen = custom_resolver(host_c)
            if chosen is None or chosen is UNSET:
                return None
            if _is_core_value_shape(chosen):
                return dict(chosen)
            return _ir_py_to_core_value(
                _host_has_state_or_event_dataclass(chosen), None, self._state_types
            )

        ctx_merge = _MergeContext(
            self._state_types,
            set(self._topo_order),
            b_snap["index"],
            l_snap["index"],
            r_snap["index"],
            policy,
            wrapped_resolver if custom_resolver is not None else None,
        )
        merged_raw = ctx_merge.merge_values(
            self._state_root_type,
            b_snap["bound_core"],
            l_snap["bound_core"],
            r_snap["bound_core"],
            ["$"],
            ["$"],
            ["$"],
            ["$"],
        )
        if merged_raw is None:
            return {
                "ok": False,
                "policy": policy,
                "conflicts": ctx_merge.conflicts,
                "issues": pre_issues,
            }

        pre_index = _index_entities(
            merged_raw,
            self._state_root_type,
            self._state_types,
            self._identities_map,
            self._topo_order,
            self._envelope["name"],
            "after_state",
        )
        merged_lookup: dict[str, str] = {}
        for t_name, t_map in pre_index["by_type"].items():
            for k, ent in t_map.items():
                merged_lookup[f"{t_name}\0{k}"] = str(ent["path"])
        for t_name, k, target_path in ctx_merge.merged_entities_list:
            merged_lookup.setdefault(f"{t_name}\0{k}", target_path)

        merged_clean = _prepare_candidate_for_state_model(
            _resolve_tagged_refs(merged_raw, merged_lookup),
            self._state_root_type,
            self._state_types,
        )
        inv_res = (
            self.check_invariants_core(base, merged_clean, incremental=incremental)
            if use_core
            else self.check_invariants(
                base,
                merged_clean,
                incremental=incremental,
                max_int_bits=max_int_bits,
                strict_js_safe_int=strict_js_safe_int,
                target_cls=target_cls,
            )
        )

        issues = [*pre_issues, *inv_res["issues"]]
        if ctx_merge.conflicts and policy == "disjoint_entity_merge":
            for c in ctx_merge.conflicts:
                ent_meta = (
                    {"type": c["entity_type"], "key": c["key"]}
                    if "entity_type" in c and "key" in c
                    else None
                )
                issues.append(
                    _make_issue(
                        "frame",
                        "error",
                        str(c["message"]),
                        str(c["path"]),
                        str(c["decl_path"]),
                        code="E6001",
                        issue_id=f"{self._envelope['name']}.__merge_conflict",
                        entity=ent_meta,
                    )
                )

        out_conflicts = ctx_merge.conflicts
        if not use_core:
            converted_conflicts: list[dict[str, Any]] = []
            for c in ctx_merge.conflicts:
                hc = dict(c)
                for ck in ("base", "left", "right"):
                    if ck in hc and _is_core_value_shape(hc[ck]):
                        hc[ck] = self._raw_conflict_preview_to_host(
                            hc[ck],
                            None,
                            max_int_bits=max_int_bits,
                            strict_js_safe_int=strict_js_safe_int,
                        )
                converted_conflicts.append(hc)
            out_conflicts = converted_conflicts

        final_issues = _sort_transition_issues(issues)
        ok = len(out_conflicts) == 0 and bool(inv_res["ok"]) and not _has_error_issues(final_issues)
        out = {
            "ok": ok,
            "policy": policy,
            "conflicts": out_conflicts,
            "issues": final_issues,
        }
        if "after_state" in inv_res:
            out["merged_state"] = inv_res["after_state"]
            out["merged_hash"] = inv_res["after_hash"]
        return out

    def check_concurrent_merge_core(
        self,
        base: Any,
        left: Any,
        right: Any,
        *,
        policy: str = "disjoint_entity_merge",
        expected_state_hash: str | None = None,
        candidate_merged: Any = None,
        custom_resolver: Callable[[dict[str, Any]], Any] | None = None,
        incremental: bool = True,
    ) -> dict[str, Any]:
        """Run 3-way identity-aware merge check keeping ``CoreValue`` states lossless."""
        return self._run_concurrent_merge_impl(
            base,
            left,
            right,
            policy=policy,
            expected_state_hash=expected_state_hash,
            candidate_merged=candidate_merged,
            custom_resolver=custom_resolver,
            incremental=incremental,
            use_core=True,
        )

    def check_concurrent_merge(
        self,
        base: Any,
        left: Any,
        right: Any,
        *,
        policy: str = "disjoint_entity_merge",
        expected_state_hash: str | None = None,
        candidate_merged: Any = None,
        custom_resolver: Callable[[dict[str, Any]], Any] | None = None,
        incremental: bool = True,
        max_int_bits: int | None = None,
        strict_js_safe_int: bool | None = None,
        target_cls: type[Any] | None = None,
    ) -> dict[str, Any]:
        """Run 3-way identity-aware merge check between ``left`` and ``right`` over ``base``."""
        return self._run_concurrent_merge_impl(
            base,
            left,
            right,
            policy=policy,
            expected_state_hash=expected_state_hash,
            candidate_merged=candidate_merged,
            custom_resolver=custom_resolver,
            incremental=incremental,
            use_core=False,
            max_int_bits=max_int_bits,
            strict_js_safe_int=strict_js_safe_int,
            target_cls=target_cls,
        )

    checkConcurrentMerge = check_concurrent_merge

    # ---------------- Pure host adapters (§5.2) ----------------

    def to_reducer(self, transition_name: str | None = None) -> Callable[[Any, Any], Any]:
        """Return a pure reducer ``(state, event) -> next_state`` raising ``TransitionError``."""

        def reducer(state: Any, event: Any) -> Any:
            res = self.apply(state, event, transition=transition_name)
            if not res["ok"] or "after_state" not in res:
                raise TransitionError(res["issues"])
            return res["after_state"]

        return reducer

    toReducer = to_reducer

    def to_safe_reducer(
        self, transition_name: str | None = None
    ) -> Callable[[Any, Any], dict[str, Any]]:
        """Return a non-throwing reducer ``(state, event) -> TransitionResult``."""

        def safe_reducer(state: Any, event: Any) -> dict[str, Any]:
            return self.apply(state, event, transition=transition_name)

        return safe_reducer

    toSafeReducer = to_safe_reducer

    def to_guard(self, transition_name: str | None = None) -> Callable[..., bool]:
        """Return a precondition guard accepting ``(s, e)`` or XState-style inputs."""

        def guard(arg1: Any, arg2: Any = UNSET) -> bool:
            pair = _extract_guard_args(arg1, arg2)
            if pair is None:
                return False
            state, event = pair
            b_res = self._bind_and_validate_snapshot(state, "before_state", False, True)
            b_snap = b_res["snap"]
            if b_snap is None or _has_error_issues(b_res["issues"]):
                return False
            ev_res = self._resolve_transition_and_event(event, transition_name)
            tr = ev_res["tr"]
            if tr is None or _has_error_issues(ev_res["issues"]):
                return False
            pre_model = tr.get("precondition_model")
            if pre_model is None:
                return True
            inputs: dict[str, Any] = {"before": b_snap["bound_core"]}
            if ev_res["bound_event"] is not None:
                inputs["event"] = ev_res["bound_event"]
            if tr.get("include_before_entities_in_pre"):
                inputs["before_entities"] = _build_entities_map_core_value(
                    b_snap["index"], self._topo_order, self._state_types, "before"
                )
            res = _eval_model(pre_model, inputs, ["__result"])
            diags = [
                _core_diag_to_phase_issue(d, "precondition", "__result", "before")
                for d in res.get("diagnostics", ())
            ]
            return bool(res.get("ok")) and not _has_error_issues(diags)

        return guard

    toGuard = to_guard

    def wrap_updater(
        self,
        updater: Callable[..., Any],
        *,
        transition: str | None = None,
        event: Any = UNSET,
    ) -> Callable[..., Any]:
        """Wrap an external imperative/callback updater with post-hoc transition verification."""
        takes_two = _callable_accepts_two_positional(updater)

        def wrapped(before: Any, event_arg: Any = UNSET) -> Any:
            ev = event if event_arg is UNSET else event_arg
            candidate = updater(before, ev) if takes_two else updater(before)
            if transition is not None or ev is not UNSET:
                res = self.check(
                    before,
                    None if ev is UNSET else ev,
                    candidate,
                    transition=transition,
                    enforce_deterministic_match=False,
                )
                if not res["ok"] or "after_state" not in res:
                    raise TransitionError(res["issues"])
                return res["after_state"]
            res = self.check_invariants(before, candidate)
            if not res["ok"] or "after_state" not in res:
                raise TransitionError(res["issues"])
            return res["after_state"]

        return wrapped

    wrapUpdater = wrap_updater


# ---------------- Standalone Adapter Helpers & Compiler ----------------


def to_reducer(
    compiled: CompiledTransition, transition_name: str | None = None
) -> Callable[[Any, Any], Any]:
    """Return a pure reducer wrapper around ``compiled.to_reducer``."""
    return compiled.to_reducer(transition_name)


toReducer = to_reducer


def to_safe_reducer(
    compiled: CompiledTransition, transition_name: str | None = None
) -> Callable[[Any, Any], dict[str, Any]]:
    """Return a non-throwing reducer wrapper around ``compiled.to_safe_reducer``."""
    return compiled.to_safe_reducer(transition_name)


toSafeReducer = to_safe_reducer


def to_guard(
    compiled: CompiledTransition, transition_name: str | None = None
) -> Callable[..., bool]:
    """Return a precondition guard wrapper around ``compiled.to_guard``."""
    return compiled.to_guard(transition_name)


toGuard = to_guard


def wrap_updater(
    compiled: CompiledTransition,
    updater: Callable[..., Any],
    *,
    transition: str | None = None,
    event: Any = UNSET,
) -> Callable[..., Any]:
    """Wrap ``updater`` with ``compiled.wrap_updater`` verification."""
    return compiled.wrap_updater(updater, transition=transition, event=event)


wrapUpdater = wrap_updater


def _compile_transition_impl(
    envelope: Mapping[str, Any],
    *,
    allow_extensions: Sequence[str] = (),
    state_bigint_paths: set[str] | None = None,
    event_bigint_paths: set[str] | None = None,
    strict_js_safe_int: bool = False,
    max_int_bits: int | None = None,
    state_schema: SchemaType[Any] | None = None,
    state_schemas_by_name: Mapping[str, SchemaType[Any]] | None = None,
    state_target_cls: type[Any] | None = None,
    event_schema: SchemaType[Any] | None = None,
    event_schemas_by_name: Mapping[str, SchemaType[Any]] | None = None,
) -> CompiledTransition:
    ir_issues = validate_transition_ir(envelope, allow_extensions=allow_extensions)
    if _has_error_issues(ir_issues):
        raise TransitionError(ir_issues)
    parsed_env = parse_transition_ir(
        serialize_transition_ir(envelope), allow_extensions=allow_extensions
    )["envelope"]
    assert parsed_env is not None

    compile_issues: list[dict[str, Any]] = []
    state_info = _normalize_root_model_info(parsed_env["state_model"], parsed_env["state_type"])
    if state_info is None:
        compile_issues.append(
            _make_issue(
                "compile",
                "error",
                f"state_type '{parsed_env['state_type']}' could not be resolved in state_model",
                "$.state_type",
                "$",
                code="E4001",
            )
        )
        raise TransitionError(_sort_transition_issues(compile_issues))

    state_res = compile_model(state_info["normalized_envelope"])
    state_model = state_res.get("model")
    if not state_res.get("ok") or state_model is None:
        for d in state_res.get("diagnostics", ()):
            compile_issues.append(
                _core_diag_to_phase_issue(d, "compile", state_info["strip_root"], None)
            )
        raise TransitionError(_sort_transition_issues(compile_issues))

    event_model_env = parsed_env.get("event_model")
    event_info: dict[str, Any] | None = (
        _normalize_root_model_info(event_model_env) if event_model_env is not None else None
    )
    event_model: CompiledModel | None = None
    if event_model_env is not None:
        if event_info is None:
            compile_issues.append(
                _make_issue(
                    "compile",
                    "error",
                    "event_model must declare a root type or input",
                    "$.event_model",
                    "$",
                    code="E4001",
                )
            )
            raise TransitionError(_sort_transition_issues(compile_issues))
        ev_res = compile_model(event_info["normalized_envelope"])
        ev_m = ev_res.get("model")
        if not ev_res.get("ok") or ev_m is None:
            for d in ev_res.get("diagnostics", ()):
                compile_issues.append(
                    _core_diag_to_phase_issue(d, "compile", event_info["strip_root"], None)
                )
            raise TransitionError(_sort_transition_issues(compile_issues))
        event_model = ev_m

    base_decls, event_rename_map = _merge_shared_decls(
        state_info["decls"],
        event_info["decls"] if event_info is not None else (),
        parsed_env["diagnostics"],
    )
    diag_names = _collect_diagnostic_names(base_decls)
    default_event_root_type: dict[str, Any] = (
        _rewrite_type_refs(event_info["root_type"], event_rename_map)
        if event_info is not None
        else {"k": "record", "members": [], "open": True}
    )

    identities_map, topo_order, id_issues = _validate_and_order_identities(
        parsed_env["identities"], state_info["types"]
    )
    compile_issues.extend(id_issues)
    if _has_error_issues(compile_issues):
        raise TransitionError(_sort_transition_issues(compile_issues))
    id_types = set(topo_order)

    state_views = _ViewBuilder(
        "state",
        "__SV_",
        state_info["decls"],
        state_info["types"],
        state_model,
        id_types,
    )
    state_views.build()
    entity_views = _ViewBuilder(
        "entity",
        "__Ent_",
        state_info["decls"],
        state_info["types"],
        state_model,
        id_types,
        state_views,
    )
    entity_views.build()
    cand_views = _ViewBuilder(
        "candidate",
        "__Cand_",
        state_info["decls"],
        state_info["types"],
        state_model,
        id_types,
    )
    cand_views.build()

    diff_decls, diff_root_type = _build_diff_root_ir_decls(topo_order)
    state_view_root_ir = state_views.rewrite_type(state_info["root_type"])
    cand_root_ir = cand_views.rewrite_type(state_info["root_type"])
    before_entities_map_ir = _build_entities_map_ir_type(topo_order, "__Ent_")
    after_entities_map_ir = _build_entities_map_ir_type(topo_order, "__Ent_")

    compiled_entity_invariants: list[dict[str, Any]] = []
    for i, ei in enumerate(parsed_env["entity_invariants"]):
        ei_type = str(ei["type"])
        if ei_type not in identities_map:
            compile_issues.append(
                _make_issue(
                    "compile",
                    "error",
                    (
                        f"entity_invariant '{ei['name']}' references undeclared"
                        f" identity type '{ei_type}'"
                    ),
                    f"$.entity_invariants[{i}].type",
                    "$",
                    code="E4001",
                )
            )
            continue
        target_ir = state_info["types"][ei_type]
        _ok, rec_members, _open = _collect_record_members_from_ir_type(
            target_ir, state_info["types"]
        )
        ei_kind = ei["kind"]

        if ei_kind == "immutable":
            for f in ei["fields"]:
                if f not in rec_members:
                    compile_issues.append(
                        _make_issue(
                            "compile",
                            "error",
                            f"immutable field '{f}' does not exist on entity '{ei_type}'",
                            f"$.entity_invariants[{i}].fields",
                            "$",
                            code="E4001",
                        )
                    )
            diag_model: CompiledModel | None = None
            if ei.get("tail") is not None:
                ent_ref = {"k": "named", "name": entity_views.map_name(ei_type), "args": []}
                dm, dm_iss = _compile_synthetic_phase_model(
                    [
                        *base_decls,
                        *state_views.view_decls,
                        *entity_views.view_decls,
                        _make_input("before", state_view_root_ir),
                        _make_input("after", state_view_root_ir),
                        _make_input("before_entity", ent_ref),
                        _make_input("after_entity", ent_ref),
                        _make_input("entity_key", {"k": "prim", "name": "string"}),
                        _make_output(
                            "__result",
                            {
                                "k": "record",
                                "members": [
                                    {
                                        "m": "assert",
                                        "name": ei["name"],
                                        "cond": {"e": "lit", "value": {"k": "bool", "v": False}},
                                        "tail": ei["tail"],
                                    }
                                ],
                                "open": False,
                            },
                            {"e": "obj", "entries": []},
                        ),
                    ],
                    f"__imm_{ei['name']}",
                )
                compile_issues.extend(dm_iss)
                diag_model = dm
            compiled_entity_invariants.append(
                {"kind": "immutable", "spec": ei, "diag_model": diag_model}
            )
            continue

        if ei_kind == "monotonic":
            fld = str(ei["field"])
            mem = rec_members.get(fld)
            if mem is None:
                compile_issues.append(
                    _make_issue(
                        "compile",
                        "error",
                        f"monotonic field '{fld}' does not exist on entity '{ei_type}'",
                        f"$.entity_invariants[{i}].field",
                        "$",
                        code="E4001",
                    )
                )
                continue
            field_ty = mem.get("type") or _resolve_derived_field_type_from_model(
                state_model, ei_type, fld
            )
            if field_ty is None or not _is_numeric_or_quantity_ir(field_ty, state_info["types"]):
                compile_issues.append(
                    _make_issue(
                        "compile",
                        "error",
                        (
                            f"monotonic field '{ei_type}.{fld}' must have int, float,"
                            " or quantity type"
                        ),
                        f"$.entity_invariants[{i}].field",
                        "$",
                        code="E4001",
                    )
                )
                continue
            ent_ref = {"k": "named", "name": entity_views.map_name(ei_type), "args": []}
            op = _monotonic_op_for_direction(str(ei["direction"]))
            cmp_cond = {
                "e": "bin",
                "op": op,
                "l": {"e": "member", "x": {"e": "name", "name": "after_entity"}, "name": fld},
                "r": {"e": "member", "x": {"e": "name", "name": "before_entity"}, "name": fld},
            }
            assert_mem: dict[str, Any] = {"m": "assert", "name": ei["name"], "cond": cmp_cond}
            if ei.get("tail") is not None:
                assert_mem["tail"] = ei["tail"]
            mm, mm_iss = _compile_synthetic_phase_model(
                [
                    *base_decls,
                    *state_views.view_decls,
                    *entity_views.view_decls,
                    _make_input("before_entity", ent_ref),
                    _make_input("after_entity", ent_ref),
                    _make_input("entity_key", {"k": "prim", "name": "string"}),
                    _make_output(
                        "__result",
                        {"k": "record", "members": [assert_mem], "open": False},
                        {"e": "obj", "entries": []},
                    ),
                ],
                f"__mono_{ei['name']}",
            )
            compile_issues.extend(mm_iss)
            if mm is not None:
                compiled_entity_invariants.append(
                    {
                        "kind": "monotonic",
                        "spec": ei,
                        "model": mm,
                        "reflexive": ei["direction"] in ("non_decreasing", "non_increasing"),
                    }
                )
            continue

        # Predicate entity invariant (`on_matched`, `on_added`, `on_removed`)
        rewritten_cond = _rewrite_stage3_expr(ei["cond"])
        rewritten_tail = _rewrite_stage3_tail(ei["tail"]) if ei.get("tail") is not None else None
        assert_member: dict[str, Any] = {
            "m": "assert",
            "name": ei["name"],
            "cond": rewritten_cond,
        }
        if rewritten_tail is not None:
            assert_member["tail"] = rewritten_tail
        free = _members_free_names([assert_member])
        include_entities = "before_entities" in free or "after_entities" in free
        include_diff = "diff" in free
        needs_ref_ctx = _ir_type_has_ref(target_ir, state_info["types"])
        include_before = ei_kind != "on_added" and (
            "before" in free or include_entities or needs_ref_ctx
        )
        include_after = ei_kind != "on_removed" and (
            "after" in free or include_entities or needs_ref_ctx
        )
        local_only = not any(
            nm in free
            for nm in (
                "$referrers",
                "before",
                "after",
                "before_entities",
                "after_entities",
                "diff",
            )
        )
        ent_ref = {"k": "named", "name": entity_views.map_name(ei_type), "args": []}
        phase_decls: list[dict[str, Any]] = [
            *base_decls,
            *state_views.view_decls,
            *entity_views.view_decls,
            *diff_decls,
        ]
        if ei_kind != "on_added":
            if include_before:
                phase_decls.append(_make_input("before", state_view_root_ir))
            phase_decls.append(_make_input("before_entity", ent_ref))
        if ei_kind != "on_removed":
            if include_after:
                phase_decls.append(_make_input("after", state_view_root_ir))
            phase_decls.append(_make_input("after_entity", ent_ref))
        phase_decls.append(_make_input("entity_key", {"k": "prim", "name": "string"}))
        if ei_kind == "on_matched":
            phase_decls.append(_make_input("moved", {"k": "prim", "name": "bool"}))
            phase_decls.append(
                _make_input(
                    "modified_fields",
                    {"k": "array", "elem": {"k": "prim", "name": "string"}, "excl": False},
                )
            )
        if include_entities:
            phase_decls.append(_make_input("before_entities", before_entities_map_ir))
            phase_decls.append(_make_input("after_entities", after_entities_map_ir))
        if include_diff:
            phase_decls.append(_make_input("diff", diff_root_type))
        phase_decls.append(
            _make_output(
                "__result",
                {"k": "record", "members": [assert_member], "open": False},
                {"e": "obj", "entries": []},
            )
        )
        pm, pm_iss = _compile_synthetic_phase_model(phase_decls, f"__ent_{ei_kind}_{ei['name']}")
        compile_issues.extend(pm_iss)
        if pm is not None:
            new_spec = {**ei, "cond": rewritten_cond}
            if rewritten_tail is not None:
                new_spec["tail"] = rewritten_tail
            compiled_entity_invariants.append(
                {
                    "kind": "predicate",
                    "spec": new_spec,
                    "model": pm,
                    "local_only": local_only,
                    "include_entities": include_entities,
                    "include_diff": include_diff,
                    "include_before": ei_kind != "on_added" and include_before,
                    "include_after": ei_kind != "on_removed" and include_after,
                }
            )

    if len(parsed_env["transitions"]) > 1:
        dispatch_arms: list[dict[str, Any]] = []
        seen_tag_pairs: set[str] = set()
        for i, tr in enumerate(parsed_env["transitions"]):
            tf = tr.get("tag_field")
            tv = tr.get("tag_value")
            if tf is not None and tv is not None:
                tk = f"{tf}:{_enc_scalar(tv)}"
                if tk in seen_tag_pairs:
                    compile_issues.append(
                        _make_issue(
                            "compile",
                            "error",
                            f"overlapping dispatch tag {tk} on transition '{tr['name']}'",
                            f"$.transitions[{i}]",
                            "$",
                            code="E4013",
                        )
                    )
                seen_tag_pairs.add(tk)
            if tr.get("event_type") is not None:
                dispatch_arms.append(_rewrite_type_refs(tr["event_type"], event_rename_map))
            elif tf is not None and tv is not None:
                dispatch_arms.append(
                    {
                        "k": "record",
                        "members": [
                            {"m": "required", "name": tf, "type": {"k": "lit", "value": tv}}
                        ],
                        "open": False,
                    }
                )
        if len(dispatch_arms) > 1:
            _um, um_iss = _compile_synthetic_phase_model(
                [
                    *base_decls,
                    {
                        "d": "type",
                        "name": "__EventDispatchUnion",
                        "type": {"k": "union", "arms": dispatch_arms},
                        "exported": False,
                    },
                ],
                "__dispatch_union",
            )
            compile_issues.extend(um_iss)

    compiled_transitions: dict[str, dict[str, Any]] = {}
    for i, tr in enumerate(parsed_env["transitions"]):
        tr_name = str(tr["name"])
        resolved_dispatch = _resolve_event_type_for_dispatch(
            tr, event_rename_map, default_event_root_type
        )
        tr_event_ir = (
            resolved_dispatch if resolved_dispatch is not None else default_event_root_type
        )

        tr_event_model: CompiledModel | None = None
        if tr.get("event_type") is not None:
            em, em_iss = _compile_synthetic_phase_model(
                [
                    *base_decls,
                    _make_input("__event", _rewrite_type_refs(tr["event_type"], event_rename_map)),
                ],
                f"__event_{tr_name}",
            )
            compile_issues.extend(em_iss)
            tr_event_model = em

        pre_members = _rewrite_stage3_members(tr.get("preconditions", ()))
        comp_expr = _rewrite_stage3_expr(tr["compute"]) if tr.get("compute") is not None else None
        post_members = _rewrite_stage3_members(tr.get("postconditions", ()))
        pre_free = _members_free_names(pre_members)
        comp_free: set[str] = set()
        if comp_expr is not None:
            _collect_free_names(comp_expr, set(), comp_free)
        post_free = _members_free_names(post_members)

        inc_before_ent_pre = "before_entities" in pre_free
        inc_before_ent_compute = "before_entities" in comp_free
        inc_ent_post = "before_entities" in post_free or "after_entities" in post_free
        inc_diff_post = "diff" in post_free

        precondition_model: CompiledModel | None = None
        if pre_members:
            pre_decls: list[dict[str, Any]] = [
                *base_decls,
                *state_views.view_decls,
                *entity_views.view_decls,
                _make_input("before", state_view_root_ir),
                _make_input("event", tr_event_ir),
            ]
            if inc_before_ent_pre:
                pre_decls.append(_make_input("before_entities", before_entities_map_ir))
            pre_decls.append(
                _make_output(
                    "__result",
                    {"k": "record", "members": pre_members, "open": False},
                    {"e": "obj", "entries": []},
                )
            )
            precondition_model, pre_iss = _compile_synthetic_phase_model(
                pre_decls, f"__pre_{tr_name}"
            )
            compile_issues.extend(pre_iss)

        compute_model: CompiledModel | None = None
        if comp_expr is not None:
            comp_decls: list[dict[str, Any]] = [
                *base_decls,
                *state_views.view_decls,
                *cand_views.view_decls,
                *entity_views.view_decls,
                _make_input("before", state_view_root_ir),
                _make_input("event", tr_event_ir),
            ]
            if inc_before_ent_compute:
                comp_decls.append(_make_input("before_entities", before_entities_map_ir))
            comp_decls.append(_make_output("__result", cand_root_ir, comp_expr))
            compute_model, comp_iss = _compile_synthetic_phase_model(
                comp_decls, f"__compute_{tr_name}"
            )
            compile_issues.extend(comp_iss)

        mutable_rules: list[dict[str, Any]] = []
        frame = tr.get("frame")
        if frame is not None:
            for key_name in ("allow_add", "forbid_add", "allow_remove", "forbid_remove"):
                for t_name in frame.get(key_name) or ():
                    if t_name not in identities_map:
                        compile_issues.append(
                            _make_issue(
                                "compile",
                                "error",
                                (
                                    f"frame policy in '{tr_name}' references undeclared"
                                    f" identity type '{t_name}'"
                                ),
                                f"$.transitions[{i}].frame",
                                "$",
                                code="E4001",
                            )
                        )
            for mr in frame.get("mutable_entities") or ():
                mr_type = str(mr["type"])
                if mr_type not in identities_map:
                    compile_issues.append(
                        _make_issue(
                            "compile",
                            "error",
                            (
                                f"frame.mutable_entities in '{tr_name}' references undeclared"
                                f" identity type '{mr_type}'"
                            ),
                            f"$.transitions[{i}].frame",
                            "$",
                            code="E4001",
                        )
                    )
                    mutable_rules.append({"type": mr_type, "keys_model": None})
                    continue
                keys_model: CompiledModel | None = None
                if mr.get("keys_expr") is not None:
                    ke = _rewrite_stage3_expr(mr["keys_expr"])
                    km, km_iss = _compile_synthetic_phase_model(
                        [
                            *base_decls,
                            *state_views.view_decls,
                            *entity_views.view_decls,
                            _make_input("before", state_view_root_ir),
                            _make_input("event", tr_event_ir),
                            _make_input("before_entities", before_entities_map_ir),
                            _make_output(
                                "__keys",
                                {
                                    "k": "union",
                                    "arms": [
                                        {"k": "prim", "name": "string"},
                                        {
                                            "k": "array",
                                            "elem": {"k": "prim", "name": "string"},
                                            "excl": False,
                                        },
                                    ],
                                },
                                ke,
                            ),
                        ],
                        f"__frame_keys_{tr_name}_{mr_type}",
                    )
                    compile_issues.extend(km_iss)
                    keys_model = km
                mr_rt: dict[str, Any] = {"type": mr_type, "keys_model": keys_model}
                if mr.get("fields") is not None:
                    mr_rt["fields"] = set(mr["fields"])
                mutable_rules.append(mr_rt)

        postcondition_model: CompiledModel | None = None
        if post_members:
            post_decls: list[dict[str, Any]] = [
                *base_decls,
                *state_views.view_decls,
                *entity_views.view_decls,
                *diff_decls,
                _make_input("before", state_view_root_ir),
                _make_input("after", state_view_root_ir),
                _make_input("event", tr_event_ir),
            ]
            if inc_ent_post:
                post_decls.append(_make_input("before_entities", before_entities_map_ir))
                post_decls.append(_make_input("after_entities", after_entities_map_ir))
            if inc_diff_post:
                post_decls.append(_make_input("diff", diff_root_type))
            post_decls.append(
                _make_output(
                    "__result",
                    {"k": "record", "members": post_members, "open": False},
                    {"e": "obj", "entries": []},
                )
            )
            postcondition_model, post_iss = _compile_synthetic_phase_model(
                post_decls, f"__post_{tr_name}"
            )
            compile_issues.extend(post_iss)

        new_tr_def = {**tr, "preconditions": pre_members, "postconditions": post_members}
        if comp_expr is not None:
            new_tr_def["compute"] = comp_expr
        compiled_transitions[tr_name] = {
            "def": new_tr_def,
            "event_model": tr_event_model,
            "precondition_model": precondition_model,
            "compute_model": compute_model,
            "postcondition_model": postcondition_model,
            "frame": frame,
            "mutable_rules": mutable_rules,
            "include_before_entities_in_pre": inc_before_ent_pre,
            "include_before_entities_in_compute": inc_before_ent_compute,
            "include_entities_in_post": inc_ent_post,
            "include_diff_in_post": inc_diff_post,
        }

    compiled_state_inv: dict[str, Any] | None = None
    if parsed_env["state_invariants"]:
        si_members = _rewrite_stage3_members(parsed_env["state_invariants"])
        si_free = _members_free_names(si_members)
        inc_ent = "before_entities" in si_free or "after_entities" in si_free
        inc_diff = "diff" in si_free
        si_decls: list[dict[str, Any]] = [
            *base_decls,
            *state_views.view_decls,
            *entity_views.view_decls,
            *diff_decls,
            _make_input("before", state_view_root_ir),
            _make_input("after", state_view_root_ir),
        ]
        if inc_ent:
            si_decls.append(_make_input("before_entities", before_entities_map_ir))
            si_decls.append(_make_input("after_entities", after_entities_map_ir))
        if inc_diff:
            si_decls.append(_make_input("diff", diff_root_type))
        si_decls.append(
            _make_output(
                "__result",
                {"k": "record", "members": si_members, "open": False},
                {"e": "obj", "entries": []},
            )
        )
        si_m, si_iss = _compile_synthetic_phase_model(si_decls, "__state_invariants")
        compile_issues.extend(si_iss)
        if si_m is not None:
            compiled_state_inv = {
                "model": si_m,
                "include_entities": inc_ent,
                "include_diff": inc_diff,
            }

    if _has_error_issues(compile_issues):
        raise TransitionError(_sort_transition_issues(compile_issues))

    return CompiledTransition(
        envelope=parsed_env,
        state_model=state_model,
        event_model=event_model,
        state_wrapper_key=state_info["wrapper_key"],
        state_strip_root=state_info["strip_root"],
        state_root_type=state_info["root_type"],
        state_types=state_info["types"],
        event_wrapper_key=event_info["wrapper_key"] if event_info is not None else None,
        event_strip_root=event_info["strip_root"] if event_info is not None else None,
        event_root_type=event_info["root_type"] if event_info is not None else None,
        event_types=event_info["types"] if event_info is not None else {},
        state_bigint_paths=state_bigint_paths or set(),
        event_bigint_paths=event_bigint_paths or set(),
        strict_js_safe_int=strict_js_safe_int,
        max_int_bits=max_int_bits,
        identities_map=identities_map,
        topo_order=topo_order,
        entity_invariants=compiled_entity_invariants,
        transitions=compiled_transitions,
        state_invariant=compiled_state_inv,
        diag_names=diag_names,
        state_schema=state_schema,
        state_schemas_by_name=state_schemas_by_name,
        state_target_cls=state_target_cls,
        event_schema=event_schema,
        event_schemas_by_name=event_schemas_by_name,
    )


def compile_transition(
    envelope_or_json: Mapping[str, Any] | str,
    *,
    allow_extensions: Sequence[str] = (),
    max_int_bits: int | None = None,
    strict_js_safe_int: bool = False,
) -> CompiledTransition:
    """Validate and compile a ``TransitionIrEnvelope`` or JSON string."""
    if isinstance(envelope_or_json, str):
        parsed = parse_transition_ir(envelope_or_json, allow_extensions=allow_extensions)
        if not parsed["ok"] or parsed["envelope"] is None:
            raise TransitionError(parsed["diagnostics"])
        return _compile_transition_impl(
            parsed["envelope"],
            allow_extensions=allow_extensions,
            max_int_bits=max_int_bits,
            strict_js_safe_int=strict_js_safe_int,
        )
    return _compile_transition_impl(
        envelope_or_json,
        allow_extensions=allow_extensions,
        max_int_bits=max_int_bits,
        strict_js_safe_int=strict_js_safe_int,
    )


compileTransition = compile_transition


def compile_transition_json(
    json_text: str,
    *,
    allow_extensions: Sequence[str] = (),
    max_int_bits: int | None = None,
    strict_js_safe_int: bool = False,
) -> CompiledTransition:
    """Parse ``json_text`` losslessly and compile it into a ``CompiledTransition``."""
    return compile_transition(
        json_text,
        allow_extensions=allow_extensions,
        max_int_bits=max_int_bits,
        strict_js_safe_int=strict_js_safe_int,
    )


compileTransitionJson = compile_transition_json


def state_hash(
    state: Any,
    schema_or_transition: SchemaType[Any] | type[Any] | CompiledTransition | None = None,
) -> str:
    """Compute canonical SHA-256 hex digest of a state snapshot, ``CoreValue``, or schema value."""
    if isinstance(schema_or_transition, CompiledTransition):
        return schema_or_transition.state_hash(state)
    if isinstance(schema_or_transition, SchemaType) or (
        isinstance(schema_or_transition, type)
        and (
            dataclasses.is_dataclass(schema_or_transition)
            or bool(getattr(schema_or_transition, "__annotations__", None))
        )
    ):
        root_sc = (
            schema_or_transition
            if isinstance(schema_or_transition, SchemaType)
            else schema_from_type(schema_or_transition)
        )
        env, _rs, _by_n, _an = _build_schema_ir_bundle(root_sc)
        entry_mod = next((m for m in env["modules"] if m["id"] == env["entry"]), None)
        types: dict[str, dict[str, Any]] = {}
        root_type: dict[str, Any] | None = None
        if entry_mod is not None:
            for d in entry_mod.get("declarations", ()):
                if d.get("d") == "type":
                    types[str(d["name"])] = d["type"]
                elif d.get("d") == "input" and d.get("name") == "__value":
                    root_type = d["type"]
        if _is_core_value_shape(state):
            return _sha256_hex(_canonical_core_value_to_json(state))
        plain = _host_has_state_or_event_dataclass(state)
        return _sha256_hex(
            _canonical_core_value_to_json(_ir_py_to_core_value(plain, root_type, types))
        )
    if _is_core_value_shape(state):
        return _sha256_hex(_canonical_core_value_to_json(state))
    plain = _host_has_state_or_event_dataclass(state)
    return _sha256_hex(_canonical_core_value_to_json(_ir_py_to_core_value(plain, None, {})))


stateHash = state_hash


# ---------------- Pythonic `Transition` DSL Builder & Proxies ----------------


class _NameSpaceProxy:
    def __init__(self, root_name: str, alias_map: Mapping[str, str] | None = None) -> None:
        self._base: Expr[Any] = Expr({"e": "name", "name": root_name})
        self._alias_map = alias_map or {}

    def __getattr__(self, name: str) -> Expr[Any]:
        if name.startswith("_"):
            raise AttributeError(name)
        mapped = self._alias_map.get(name, name)
        return self._base.prop(mapped)

    def __getitem__(self, name: str) -> Expr[Any]:
        mapped = self._alias_map.get(name, name)
        return self._base.prop(mapped)


class _ScopeCtx:
    def __init__(self, fields: Mapping[str, Any]) -> None:
        self._fields = dict(fields)

    def __getattr__(self, name: str) -> Any:
        if name.startswith("_"):
            raise AttributeError(name)
        if name in self._fields:
            return self._fields[name]
        raise AttributeError(f"unknown Stage 3 scope member {name!r}")

    def __getitem__(self, name: str) -> Any:
        return self._fields[name]


def _make_name_expr(name: str) -> Expr[Any]:
    return Expr({"e": "name", "name": name})


def _member_root_is_std(expr: Any) -> bool:
    cur = expr
    while isinstance(cur, Mapping) and cur.get("e") == "member":
        cur = cur.get("x")
    return isinstance(cur, Mapping) and cur.get("e") == "name" and cur.get("name") == "std"


def _add_default_member_safe(ex: Any) -> Any:
    if isinstance(ex, list):
        return [_add_default_member_safe(item) for item in ex]
    if not isinstance(ex, Mapping):
        return ex
    out = dict(ex)
    kind = out.get("e")
    if isinstance(kind, str):
        for key in (
            "x",
            "l",
            "r",
            "c",
            "t",
            "f",
            "body",
            "fn",
            "base",
            "patch",
            "head",
            "subject",
            "cond",
            "expr",
            "key",
            "val",
            "iter",
            "guard",
            "i",
            "index",
        ):
            if key in out:
                out[key] = _add_default_member_safe(out[key])
        for key in (
            "args",
            "filters",
            "preds",
            "clauses",
            "items",
            "entries",
            "parts",
            "arms",
            "bindings",
        ):
            if key in out and isinstance(out[key], list):
                out[key] = [_add_default_member_safe(item) for item in out[key]]
        if kind == "member" and "safe" not in out and not _member_root_is_std(out):
            out["safe"] = False
        return out
    for key in ("x", "iter", "cond", "expr", "key", "val", "body", "guard"):
        if key in out:
            out[key] = _add_default_member_safe(out[key])
    for key in ("filters", "preds", "args", "items", "entries"):
        if key in out and isinstance(out[key], list):
            out[key] = [_add_default_member_safe(item) for item in out[key]]
    return out


def _add_default_member_safe_member(mem: Mapping[str, Any]) -> dict[str, Any]:
    out = dict(mem)
    m = out.get("m")
    if m == "assert":
        if "cond" in out:
            out["cond"] = _add_default_member_safe(out["cond"])
        if "tail" in out:
            tail_val = out["tail"]
            if isinstance(tail_val, list):
                out["tail"] = [_add_default_member_safe(t) for t in tail_val]
            elif isinstance(tail_val, Mapping):
                out["tail"] = {k: _add_default_member_safe(v) for k, v in tail_val.items()}
    elif m == "when":
        if "cond" in out:
            out["cond"] = _add_default_member_safe(out["cond"])
        if "body" in out and isinstance(out["body"], list):
            out["body"] = [_add_default_member_safe_member(sub) for sub in out["body"]]
    elif m == "let":
        if "expr" in out:
            out["expr"] = _add_default_member_safe(out["expr"])
        if "val" in out:
            out["val"] = _add_default_member_safe(out["val"])
    return out


def _rule_input_to_ir_members(inp: Any, default_name: str) -> list[dict[str, Any]]:
    if isinstance(inp, Sequence) and not isinstance(inp, (str, bytes)):
        out: list[dict[str, Any]] = []
        for item in inp:
            if isinstance(item, WhenRule):
                out.append({"m": "when", "cond": dict(item.cond.ir), "body": list(item.members)})
            elif isinstance(item, AssertRule):
                entry: dict[str, Any] = {
                    "m": "assert",
                    "name": item.name,
                    "cond": dict(item.cond.ir),
                }
                if item.tail is not None:
                    entry["tail"] = dict(item.tail)
                out.append(entry)
            elif isinstance(item, Mapping):
                out.append(dict(item))
            else:
                raise TypeError(f"unsupported transition rule item: {item!r}")
        return out
    if isinstance(inp, (AssertRule, WhenRule)):
        return _rule_input_to_ir_members([inp], default_name)
    if isinstance(inp, Mapping) and "m" in inp:
        return [dict(inp)]
    return [{"m": "assert", "name": default_name, "cond": to_ir_expr(inp)}]


def _ir_members_to_cond_expr(
    members: Sequence[Mapping[str, Any]],
) -> tuple[dict[str, Any], dict[str, Any] | None]:
    parts: list[tuple[dict[str, Any], dict[str, Any] | None]] = []
    for m in members:
        mk = m.get("m")
        if mk == "assert":
            parts.append((dict(m["cond"]), m.get("tail")))
        elif mk == "when":
            inner_cond, inner_tail = _ir_members_to_cond_expr(m.get("body", ()))
            parts.append(
                (
                    {
                        "e": "bin",
                        "op": "||",
                        "l": {"e": "un", "op": "!", "x": dict(m["cond"])},
                        "r": inner_cond,
                    },
                    inner_tail,
                )
            )
    if not parts:
        return {"e": "lit", "value": {"k": "bool", "v": True}}, None
    if len(parts) == 1:
        return parts[0]
    acc = parts[0][0]
    for cond_i, _t in parts[1:]:
        acc = {"e": "bin", "op": "&&", "l": acc, "r": cond_i}
    return acc, None


def _coerce_dsl_schema(
    spec_or_cls: SchemaType[Any] | type[Any],
) -> tuple[SchemaType[Any], type[Any] | None]:
    if isinstance(spec_or_cls, SchemaType):
        return spec_or_cls, None
    if isinstance(spec_or_cls, type):
        target_cls = spec_or_cls if dataclasses.is_dataclass(spec_or_cls) else None
        return schema_from_type(spec_or_cls), target_cls
    raise TypeError(f"expected SchemaType or Python type, got {spec_or_cls!r}")


def _resolve_schema_target_name(
    target: SchemaType[Any] | type[Any] | str,
    schemas_by_name: Mapping[str, SchemaType[Any]],
    coerced_types: Mapping[str, SchemaType[Any]] | None = None,
) -> str:
    if isinstance(target, str):
        return target
    if isinstance(target, type):
        sc = schema_from_type(target)
        if sc.meta.get("name"):
            return str(sc.meta["name"])
        return target.__name__
    t_name = target.meta.get("name")
    if isinstance(t_name, str) and t_name:
        return t_name
    for n, s in schemas_by_name.items():
        if s is target:
            return n
    if coerced_types is not None:
        for n, s in coerced_types.items():
            if s is target:
                return n
    raise TransitionError(
        [
            _make_issue(
                "compile",
                "error",
                "entity target schema must be named via name=... or registered in types",
                "$.identities",
                "$",
                code="E4001",
            )
        ]
    )


def _to_ir_scalar(v: Any) -> dict[str, Any]:
    if v is None:
        return {"k": "null"}
    if isinstance(v, bool):
        return {"k": "bool", "v": v}
    if isinstance(v, int):
        return {"k": "int", "v": str(v)}
    if isinstance(v, str):
        return {"k": "string", "v": v}
    if isinstance(v, float):
        if not math.isfinite(v):
            raise ValueError(f"non-finite scalar literal: {v!r}")
        return {"k": "float", "v": canonical_float(0.0 if v == 0.0 else v)}
    raise TypeError(f"unsupported scalar literal in transition tag_value: {v!r}")


_AUTO_RULE_SEQ = 0


def _next_auto_seq() -> int:
    global _AUTO_RULE_SEQ
    _AUTO_RULE_SEQ += 1
    return _AUTO_RULE_SEQ


class _TransitionNamespace:
    """Pythonic builder namespace for Stage 3 state-transition contracts (``Transition.*``)."""

    assert_ = staticmethod(Assert)
    when = staticmethod(When)
    Assert = staticmethod(Assert)
    When = staticmethod(When)

    @staticmethod
    def from_ir(
        envelope: Mapping[str, Any],
        *,
        allow_extensions: Sequence[str] = (),
        max_int_bits: int | None = None,
        strict_js_safe_int: bool = False,
    ) -> CompiledTransition:
        """Compile a ``TransitionIrEnvelope`` dictionary into ``CompiledTransition``."""
        return compile_transition(
            envelope,
            allow_extensions=allow_extensions,
            max_int_bits=max_int_bits,
            strict_js_safe_int=strict_js_safe_int,
        )

    fromIr = from_ir

    @staticmethod
    def from_json(
        json_text: str,
        *,
        allow_extensions: Sequence[str] = (),
        max_int_bits: int | None = None,
        strict_js_safe_int: bool = False,
    ) -> CompiledTransition:
        """Parse and compile ``transition-ir/v1`` JSON into ``CompiledTransition``."""
        return compile_transition_json(
            json_text,
            allow_extensions=allow_extensions,
            max_int_bits=max_int_bits,
            strict_js_safe_int=strict_js_safe_int,
        )

    fromJson = from_json

    @staticmethod
    def identity(
        target_or_key: SchemaType[Any] | type[Any] | str | Sequence[str],
        key: str | Sequence[str] | None = None,
        *,
        scope: Literal["universe", "parent"] = "universe",
        separator: str | None = None,
    ) -> dict[str, Any]:
        """Declare a persistent entity identity spec (positional or dict-keyed form)."""
        if key is None:
            if isinstance(target_or_key, (str, Sequence)) and not isinstance(target_or_key, bytes):
                keys = [target_or_key] if isinstance(target_or_key, str) else list(target_or_key)
                out: dict[str, Any] = {
                    "__kind": "identity",
                    "key": keys,
                    "scope": scope,
                }
                if separator is not None:
                    out["separator"] = separator
                return out
            keys = ["id"]
            target_val: Any = target_or_key
        else:
            keys = [key] if isinstance(key, str) else list(key)
            target_val = target_or_key
        out = {
            "__kind": "identity",
            "target": target_val,
            "key": keys,
            "scope": scope,
        }
        if separator is not None:
            out["separator"] = separator
        return out

    @staticmethod
    def immutable(
        target: SchemaType[Any] | type[Any] | str,
        fields: Sequence[str],
        *,
        name: str | None = None,
        severity: Literal["error", "warn", "info"] | None = None,
        tail: Mapping[str, Any] | None = None,
    ) -> dict[str, Any]:
        """Declare an immutable-fields entity invariant across matched entities."""
        out: dict[str, Any] = {
            "__kind": "entity_invariant_immutable",
            "name": name or f"immutable_{_next_auto_seq()}",
            "target": target,
            "fields": list(fields),
        }
        if severity is not None:
            out["severity"] = severity
        if tail is not None:
            out["tail"] = dict(tail)
        return out

    @staticmethod
    def monotonic(
        target: SchemaType[Any] | type[Any] | str,
        field: str,
        direction: Literal[
            "non_decreasing", "strictly_increasing", "non_increasing", "strictly_decreasing"
        ] = "non_decreasing",
        *,
        name: str | None = None,
        severity: Literal["error", "warn", "info"] | None = None,
        tail: Mapping[str, Any] | None = None,
    ) -> dict[str, Any]:
        """Declare a monotonic numeric/quantity ordering invariant across matched entities."""
        out: dict[str, Any] = {
            "__kind": "entity_invariant_monotonic",
            "name": name or f"monotonic_{_next_auto_seq()}",
            "target": target,
            "field": field,
            "direction": direction,
        }
        if severity is not None:
            out["severity"] = severity
        if tail is not None:
            out["tail"] = dict(tail)
        return out

    @staticmethod
    def on_matched(
        target: SchemaType[Any] | type[Any] | str,
        build: Callable[[Any], Any],
        *,
        name: str | None = None,
        severity: Literal["error", "warn", "info"] | None = None,
        tail: Mapping[str, Any] | None = None,
    ) -> dict[str, Any]:
        """Declare a predicate invariant evaluated per matched entity."""
        out: dict[str, Any] = {
            "__kind": "entity_invariant_pred",
            "kind": "on_matched",
            "name": name or f"on_matched_{_next_auto_seq()}",
            "target": target,
            "build": build,
        }
        if severity is not None:
            out["severity"] = severity
        if tail is not None:
            out["tail"] = dict(tail)
        return out

    onMatched = on_matched

    @staticmethod
    def on_added(
        target: SchemaType[Any] | type[Any] | str,
        build: Callable[[Any], Any],
        *,
        name: str | None = None,
        severity: Literal["error", "warn", "info"] | None = None,
        tail: Mapping[str, Any] | None = None,
    ) -> dict[str, Any]:
        """Declare a predicate invariant evaluated per newly added entity."""
        out: dict[str, Any] = {
            "__kind": "entity_invariant_pred",
            "kind": "on_added",
            "name": name or f"on_added_{_next_auto_seq()}",
            "target": target,
            "build": build,
        }
        if severity is not None:
            out["severity"] = severity
        if tail is not None:
            out["tail"] = dict(tail)
        return out

    onAdded = on_added

    @staticmethod
    def on_removed(
        target: SchemaType[Any] | type[Any] | str,
        build: Callable[[Any], Any],
        *,
        name: str | None = None,
        severity: Literal["error", "warn", "info"] | None = None,
        tail: Mapping[str, Any] | None = None,
    ) -> dict[str, Any]:
        """Declare a predicate invariant evaluated per removed entity."""
        out: dict[str, Any] = {
            "__kind": "entity_invariant_pred",
            "kind": "on_removed",
            "name": name or f"on_removed_{_next_auto_seq()}",
            "target": target,
            "build": build,
        }
        if severity is not None:
            out["severity"] = severity
        if tail is not None:
            out["tail"] = dict(tail)
        return out

    onRemoved = on_removed

    @staticmethod
    def fn(
        *,
        compute: Callable[[Any], Any],
        event: SchemaType[Any] | type[Any] | None = None,
        tag_field: str | None = None,
        tag_value: Any = UNSET,
        preconditions: Callable[[Any], Any] | None = None,
        precondition: Callable[[Any], Any] | None = None,
        frame: Mapping[str, Any] | None = None,
        postconditions: Callable[[Any], Any] | None = None,
        postcondition: Callable[[Any], Any] | None = None,
    ) -> dict[str, Any]:
        """Declare a functional (computable) transition with preconditions, frame, and post."""
        out: dict[str, Any] = {"__kind": "transition_fn", "compute": compute}
        if event is not None:
            out["event"] = event
        if tag_field is not None:
            out["tag_field"] = tag_field
        if tag_value is not UNSET:
            out["tag_value"] = tag_value
        pre = preconditions or precondition
        if pre is not None:
            out["preconditions"] = pre
        if frame is not None:
            out["frame"] = dict(frame)
        post = postconditions or postcondition
        if post is not None:
            out["postconditions"] = post
        return out

    @staticmethod
    def relation(
        *,
        event: SchemaType[Any] | type[Any] | None = None,
        tag_field: str | None = None,
        tag_value: Any = UNSET,
        preconditions: Callable[[Any], Any] | None = None,
        precondition: Callable[[Any], Any] | None = None,
        frame: Mapping[str, Any] | None = None,
        postconditions: Callable[[Any], Any] | None = None,
        postcondition: Callable[[Any], Any] | None = None,
    ) -> dict[str, Any]:
        """Declare a relational (verification-only, no ``compute``) transition."""
        out: dict[str, Any] = {"__kind": "transition_relation"}
        if event is not None:
            out["event"] = event
        if tag_field is not None:
            out["tag_field"] = tag_field
        if tag_value is not UNSET:
            out["tag_value"] = tag_value
        pre = preconditions or precondition
        if pre is not None:
            out["preconditions"] = pre
        if frame is not None:
            out["frame"] = dict(frame)
        post = postconditions or postcondition
        if post is not None:
            out["postconditions"] = post
        return out

    @staticmethod
    def define(
        *,
        state: SchemaType[Any] | type[Any],
        name: str | None = None,
        event: SchemaType[Any] | type[Any] | None = None,
        types: Mapping[str, SchemaType[Any] | type[Any]] | None = None,
        diagnostics: Sequence[DiagnosticDef] = (),
        dimensions: Sequence[Mapping[str, Any]] = (),
        units: Sequence[Mapping[str, Any]] = (),
        consts: Mapping[str, Any] | None = None,
        identities: Mapping[str, dict[str, Any]] | Sequence[dict[str, Any]] = (),
        entity_invariants: Sequence[dict[str, Any]] = (),
        state_invariants: Sequence[Callable[[Any], Any]] = (),
        transitions: Mapping[str, Mapping[str, Any]] | None = None,
        module_id: str | None = None,
        max_int_bits: int | None = None,
        strict_js_safe_int: bool = False,
        entityInvariants: Sequence[dict[str, Any]] | None = None,
        stateInvariants: Sequence[Callable[[Any], Any]] | None = None,
    ) -> CompiledTransition:
        """Define and compile a typed Stage 3 state-transition contract."""
        state_schema, state_target_cls = _coerce_dsl_schema(state)
        coerced_types: dict[str, SchemaType[Any]] = {}
        if types is not None:
            for tk, tv in types.items():
                cs, _ = _coerce_dsl_schema(tv)
                coerced_types[tk] = cs

        state_env, _st_root, state_by_name, state_anon = _build_schema_ir_bundle(
            state_schema,
            types=coerced_types or None,
            diagnostics=diagnostics,
            dimensions=dimensions,
            units=units,
            consts=consts,
            module_id=module_id or "main",
        )
        state_type_name = state_schema.meta.get("name")
        if not state_type_name:
            for nm, sc in state_by_name.items():
                if sc is state_schema:
                    state_type_name = nm
                    break

        state_mod = next(m for m in state_env["modules"] if m["id"] == state_env["entry"])
        if not state_type_name:
            state_type_name = state_anon or "__State"
            val_input = next(
                (
                    d
                    for d in state_mod["declarations"]
                    if d.get("d") == "input" and d.get("name") == "__value"
                ),
                None,
            )
            root_ty = val_input["type"] if val_input is not None else state_schema.ir
            state_mod["declarations"] = [
                d
                for d in state_mod["declarations"]
                if not (d.get("d") == "input" and d.get("name") == "__value")
            ]
            state_mod["declarations"].append(
                {
                    "d": "type",
                    "name": state_type_name,
                    "type": root_ty,
                    "exported": True,
                }
            )
            state_mod["declarations"].append(
                {
                    "d": "input",
                    "name": "state",
                    "type": {"k": "named", "name": state_type_name, "args": []},
                    "exported": True,
                }
            )
        else:
            state_mod["declarations"] = [
                {**d, "name": "state"}
                if d.get("d") == "input" and d.get("name") == "__value"
                else d
                for d in state_mod["declarations"]
            ]

        event_schema: SchemaType[Any] | None = None
        event_env: dict[str, Any] | None = None
        event_by_name: dict[str, SchemaType[Any]] = {}
        if event is not None:
            event_schema, _ev_cls = _coerce_dsl_schema(event)
            event_env, _ev_root, event_by_name, _ev_anon = _build_schema_ir_bundle(
                event_schema,
                types=coerced_types or None,
                diagnostics=diagnostics,
                dimensions=dimensions,
                units=units,
                consts=consts,
                module_id="event",
            )

        def extract_arm_ir_type(arm: SchemaType[Any] | type[Any]) -> dict[str, Any]:
            arm_sc, _ = _coerce_dsl_schema(arm)
            arm_name = arm_sc.meta.get("name")
            if isinstance(arm_name, str) and (
                arm_name in state_by_name or arm_name in event_by_name
            ):
                return {"k": "named", "name": arm_name, "args": []}
            arm_env, _ar, _ab, _aa = _build_schema_ir_bundle(
                arm_sc,
                types=coerced_types or None,
                diagnostics=diagnostics,
                dimensions=dimensions,
                units=units,
                consts=consts,
            )
            mod = next((m for m in arm_env["modules"] if m["id"] == arm_env["entry"]), None)
            if mod is not None:
                inp = next(
                    (
                        d
                        for d in mod.get("declarations", ())
                        if d.get("d") == "input" and d.get("name") == "__value"
                    ),
                    None,
                )
                if inp is not None:
                    return cast(dict[str, Any], inp["type"])
            return arm_sc.ir

        ir_identities: list[dict[str, Any]] = []
        if isinstance(identities, Mapping):
            for type_name, id_spec in identities.items():
                resolved_t = (
                    _resolve_schema_target_name(id_spec["target"], state_by_name, coerced_types)
                    if "target" in id_spec and id_spec["target"] is not None
                    else str(type_name)
                )
                ent_id: dict[str, Any] = {
                    "type": resolved_t,
                    "key": list(id_spec["key"]),
                    "scope": id_spec["scope"],
                }
                if "separator" in id_spec:
                    ent_id["separator"] = id_spec["separator"]
                ir_identities.append(ent_id)
        else:
            for id_spec in identities:
                if "target" not in id_spec or id_spec["target"] is None:
                    raise TransitionError(
                        [
                            _make_issue(
                                "compile",
                                "error",
                                "sequence form Transition.identity requires target schema",
                                "$.identities",
                                "$",
                                code="E4001",
                            )
                        ]
                    )
                ent_id = {
                    "type": _resolve_schema_target_name(
                        id_spec["target"], state_by_name, coerced_types
                    ),
                    "key": list(id_spec["key"]),
                    "scope": id_spec["scope"],
                }
                if "separator" in id_spec:
                    ent_id["separator"] = id_spec["separator"]
                ir_identities.append(ent_id)

        before_entities_proxy = _NameSpaceProxy("before_entities")
        after_entities_proxy = _NameSpaceProxy("after_entities")
        diff_proxy = _NameSpaceProxy("diff", {"hasChanges": "has_changes"})

        raw_ent_invs = entityInvariants if entityInvariants is not None else entity_invariants
        ir_entity_invariants: list[dict[str, Any]] = []
        for ei in raw_ent_invs:
            t_name = _resolve_schema_target_name(ei["target"], state_by_name, coerced_types)
            ek = ei["__kind"]
            if ek == "entity_invariant_immutable":
                item: dict[str, Any] = {
                    "kind": "immutable",
                    "name": ei["name"],
                    "type": t_name,
                    "fields": list(ei["fields"]),
                }
                if "severity" in ei:
                    item["severity"] = ei["severity"]
                if "tail" in ei:
                    item["tail"] = ei["tail"]
                ir_entity_invariants.append(item)
            elif ek == "entity_invariant_monotonic":
                item = {
                    "kind": "monotonic",
                    "name": ei["name"],
                    "type": t_name,
                    "field": ei["field"],
                    "direction": ei["direction"],
                }
                if "severity" in ei:
                    item["severity"] = ei["severity"]
                if "tail" in ei:
                    item["tail"] = ei["tail"]
                ir_entity_invariants.append(item)
            else:
                ctx_obj = _ScopeCtx(
                    {
                        "before": _make_name_expr("before"),
                        "after": _make_name_expr("after"),
                        "beforeEntity": _make_name_expr("before_entity"),
                        "afterEntity": _make_name_expr("after_entity"),
                        "before_entity": _make_name_expr("before_entity"),
                        "after_entity": _make_name_expr("after_entity"),
                        "entityKey": _make_name_expr("entity_key"),
                        "entity_key": _make_name_expr("entity_key"),
                        "moved": _make_name_expr("moved"),
                        "modifiedFields": _make_name_expr("modified_fields"),
                        "modified_fields": _make_name_expr("modified_fields"),
                        "beforeEntities": before_entities_proxy,
                        "afterEntities": after_entities_proxy,
                        "before_entities": before_entities_proxy,
                        "after_entities": after_entities_proxy,
                        "diff": diff_proxy,
                    }
                )
                built = ei["build"](ctx_obj)
                members = [
                    _add_default_member_safe_member(m)
                    for m in _rule_input_to_ir_members(built, ei["name"])
                ]
                cond_expr, cond_tail = _ir_members_to_cond_expr(members)
                item = {
                    "kind": ei["kind"],
                    "name": ei["name"],
                    "type": t_name,
                    "cond": cond_expr,
                }
                if "severity" in ei:
                    item["severity"] = ei["severity"]
                if cond_tail is not None:
                    item["tail"] = cond_tail
                elif "tail" in ei:
                    item["tail"] = ei["tail"]
                ir_entity_invariants.append(item)

        def convert_frame(fr: Mapping[str, Any]) -> dict[str, Any]:
            out_fr: dict[str, Any] = {"default": fr["default"]}
            raw_mut = fr.get("mutable_entities", fr.get("mutableEntities"))
            if raw_mut is not None:
                mut_list: list[dict[str, Any]] = []
                for mr in raw_mut:
                    mr_out: dict[str, Any] = {
                        "type": _resolve_schema_target_name(
                            mr["type"], state_by_name, coerced_types
                        )
                    }
                    ke_fn = mr.get("keys_expr", mr.get("keysExpr"))
                    if ke_fn is not None:
                        ke_ctx = _ScopeCtx(
                            {
                                "before": _make_name_expr("before"),
                                "event": _make_name_expr("event"),
                                "before_entities": before_entities_proxy,
                                "beforeEntities": before_entities_proxy,
                            }
                        )
                        ke_val = ke_fn(ke_ctx) if callable(ke_fn) else ke_fn
                        mr_out["keys_expr"] = _add_default_member_safe(to_ir_expr(ke_val))
                    if mr.get("fields") is not None:
                        mr_out["fields"] = list(mr["fields"])
                    mut_list.append(mr_out)
                out_fr["mutable_entities"] = mut_list
            for sk, ck in (
                ("allow_add", "allowAdd"),
                ("forbid_add", "forbidAdd"),
                ("allow_remove", "allowRemove"),
                ("forbid_remove", "forbidRemove"),
            ):
                vals = fr.get(sk, fr.get(ck))
                if vals is not None:
                    out_fr[sk] = [
                        _resolve_schema_target_name(x, state_by_name, coerced_types) for x in vals
                    ]
            return out_fr

        ir_transitions: list[dict[str, Any]] = []
        for tr_name, tr_spec in (transitions or {}).items():
            pre_ctx = _ScopeCtx(
                {
                    "before": _make_name_expr("before"),
                    "event": _make_name_expr("event"),
                    "before_entities": before_entities_proxy,
                    "beforeEntities": before_entities_proxy,
                }
            )
            post_ctx = _ScopeCtx(
                {
                    "before": _make_name_expr("before"),
                    "event": _make_name_expr("event"),
                    "after": _make_name_expr("after"),
                    "before_entities": before_entities_proxy,
                    "after_entities": after_entities_proxy,
                    "beforeEntities": before_entities_proxy,
                    "afterEntities": after_entities_proxy,
                    "diff": diff_proxy,
                }
            )
            pre_builder = tr_spec.get("preconditions") or tr_spec.get("precondition")
            post_builder = tr_spec.get("postconditions") or tr_spec.get("postcondition")
            preconditions = (
                [
                    _add_default_member_safe_member(m)
                    for m in _rule_input_to_ir_members(
                        pre_builder(pre_ctx), f"{tr_name}_precondition"
                    )
                ]
                if pre_builder is not None
                else []
            )
            postconditions = (
                [
                    _add_default_member_safe_member(m)
                    for m in _rule_input_to_ir_members(
                        post_builder(post_ctx), f"{tr_name}_postcondition"
                    )
                ]
                if post_builder is not None
                else []
            )
            ev_ty = (
                extract_arm_ir_type(tr_spec["event"]) if tr_spec.get("event") is not None else None
            )
            fr_ir = convert_frame(tr_spec["frame"]) if tr_spec.get("frame") is not None else None
            tr_obj: dict[str, Any] = {
                "name": tr_name,
                "kind": "function" if tr_spec["__kind"] == "transition_fn" else "relation",
                "preconditions": preconditions,
                "postconditions": postconditions,
            }
            tf = tr_spec.get("tag_field", tr_spec.get("tagField"))
            if tf is not None:
                tr_obj["tag_field"] = tf
            if "tag_value" in tr_spec:
                tr_obj["tag_value"] = _to_ir_scalar(tr_spec["tag_value"])
            elif "tagValue" in tr_spec:
                tr_obj["tag_value"] = _to_ir_scalar(tr_spec["tagValue"])
            if ev_ty is not None:
                tr_obj["event_type"] = ev_ty
            if tr_spec["__kind"] == "transition_fn":
                tr_obj["compute"] = _add_default_member_safe(
                    to_ir_expr(tr_spec["compute"](pre_ctx))
                )
            if fr_ir is not None:
                tr_obj["frame"] = fr_ir
            ir_transitions.append(tr_obj)

        raw_state_invs = stateInvariants if stateInvariants is not None else state_invariants
        ir_state_invariants: list[dict[str, Any]] = []
        for idx_si, build_fn in enumerate(raw_state_invs):
            si_ctx = _ScopeCtx(
                {
                    "before": _make_name_expr("before"),
                    "after": _make_name_expr("after"),
                    "before_entities": before_entities_proxy,
                    "after_entities": after_entities_proxy,
                    "beforeEntities": before_entities_proxy,
                    "afterEntities": after_entities_proxy,
                    "diff": diff_proxy,
                }
            )
            ir_state_invariants.extend(
                _add_default_member_safe_member(m)
                for m in _rule_input_to_ir_members(build_fn(si_ctx), f"state_invariant_{idx_si}")
            )

        diag_decls: list[dict[str, Any]] = [
            {
                "d": "diagnostic",
                "name": d.diag_name,
                "params": [
                    {
                        "name": p_name,
                        "type": {"k": "named", "name": p_sc.meta["name"], "args": []}
                        if p_sc.meta.get("name")
                        else dict(p_sc.ir),
                    }
                    for p_name, p_sc in d.params
                ],
                "severity": d.severity,
                "template": [_add_default_member_safe(p) for p in d.template],
                "exported": True,
            }
            for d in diagnostics
        ]

        env: dict[str, Any] = {
            "transition_ir_version": TRANSITION_IR_VERSION,
            "name": name or str(state_type_name),
            "state_model": state_env,
            "state_type": str(state_type_name),
            "identities": ir_identities,
            "entity_invariants": ir_entity_invariants,
            "state_invariants": ir_state_invariants,
            "transitions": ir_transitions,
            "diagnostics": diag_decls,
            "extensions": [],
        }
        if event_env is not None:
            env["event_model"] = event_env

        state_bigint_paths = _collect_bigint_paths(state_schema)
        event_bigint_paths = (
            _collect_bigint_paths(event_schema) if event_schema is not None else set()
        )
        return _compile_transition_impl(
            env,
            state_bigint_paths=state_bigint_paths,
            event_bigint_paths=event_bigint_paths,
            strict_js_safe_int=strict_js_safe_int,
            max_int_bits=max_int_bits,
            state_schema=state_schema,
            state_schemas_by_name=state_by_name,
            state_target_cls=state_target_cls,
            event_schema=event_schema,
            event_schemas_by_name=event_by_name,
        )


Transition = _TransitionNamespace

__all__ = [
    "TRANSITION_IR_VERSION",
    "CompiledTransition",
    "Transition",
    "TransitionError",
    "compileTransition",
    "compileTransitionJson",
    "compile_transition",
    "compile_transition_json",
    "parseTransitionIr",
    "parse_transition_ir",
    "serializeTransitionIr",
    "serialize_transition_ir",
    "stateHash",
    "state_hash",
    "toGuard",
    "toReducer",
    "toSafeReducer",
    "to_guard",
    "to_reducer",
    "to_safe_reducer",
    "validateTransitionIr",
    "validate_transition_ir",
    "wrapUpdater",
    "wrap_updater",
]
