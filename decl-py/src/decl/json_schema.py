"""Loss-aware bidirectional JSON Schema Draft 2020-12 converter.

Provides ``to_json_schema``, ``from_json_schema``, ``export_hybrid_bundle``,
``normalize_envelope``, and ``SchemaLossError`` backed directly by
``decl-ir/v1`` and ``CompiledModel`` without ever importing ``decl.parse`` or
``tree_sitter``.
"""

from __future__ import annotations

import copy
import math
from collections.abc import Mapping, Sequence
from typing import Any, Literal, TypeGuard

from .core_model import CompiledModel, compile_model
from .ir import IR_VERSION, canonical_float, validate_ir_envelope
from .schema import CompiledSchema, SchemaType, TypeCompiler
from .semantics import Env, is_bool, is_float, is_int, is_str, key_of_vec, pattern_error

DRAFT_2020_12_SCHEMA_URI = "https://json-schema.org/draft/2020-12/schema"

_CANONICAL_REF_PATTERN = r'^\$(?:\.[A-Za-z_][A-Za-z0-9_]*|\[[0-9]+\]|\["(?:[^"\\]|\\.)*"\])*$'
_INT_STRING_PATTERN = r"^-?(?:0|[1-9][0-9]*)$"
_UINT_STRING_PATTERN = r"^(?:0|[1-9][0-9]*)$"
_MAX_SAFE_JS_INT = 9007199254740991
_MIN_SAFE_JS_INT = -9007199254740991

_UNSUPPORTED_FOREIGN_KEYS: tuple[str, ...] = (
    "not",
    "if",
    "then",
    "else",
    "dependentSchemas",
    "dependentRequired",
    "dependencies",
    "patternProperties",
    "unevaluatedProperties",
    "unevaluatedItems",
    "contains",
    "minContains",
    "maxContains",
    "prefixItems",
    "multipleOf",
)


class SchemaLossError(Exception):
    """Exception raised when ``loss_policy='strict'`` rejects semantic conversion losses."""

    def __init__(self, losses: Sequence[dict[str, Any]], message: str | None = None) -> None:
        self.losses: list[dict[str, Any]] = list(losses)
        summary = message or (
            "schema conversion encountered "
            f"{len(self.losses)} semantic loss(es): "
            + ", ".join(f"{loss['kind']}@{loss['path']}" for loss in self.losses)
        )
        super().__init__(summary)


def _is_safe_js_int(val: int) -> bool:
    return _MIN_SAFE_JS_INT <= val <= _MAX_SAFE_JS_INT


def _js_num(f: float) -> int | float:
    if not math.isfinite(f):
        return f
    v = 0.0 if f == 0.0 else f
    if v.is_integer() and abs(v) <= _MAX_SAFE_JS_INT:
        return int(v)
    return v


def _sort_losses(losses: Sequence[dict[str, Any]]) -> list[dict[str, Any]]:
    seen: set[tuple[str, str, str, str, str]] = set()
    unique: list[dict[str, Any]] = []
    for loss in losses:
        key = (
            str(loss["path"]),
            str(loss["kind"]),
            str(loss["construct"]),
            str(loss["boundary"]),
            str(loss["detail"]),
        )
        if key not in seen:
            seen.add(key)
            unique.append(dict(loss))
    unique.sort(
        key=lambda loss: (
            str(loss["path"]),
            str(loss["kind"]),
            str(loss["construct"]),
            str(loss["boundary"]),
            str(loss["detail"]),
        )
    )
    return unique


def normalize_envelope(envelope: Mapping[str, Any]) -> dict[str, Any]:
    """Return a deep copy of ``envelope`` with all ``origin`` metadata stripped."""

    def strip(node: Any) -> Any:
        if isinstance(node, list):
            return [strip(item) for item in node]
        if isinstance(node, Mapping):
            return {str(k): strip(v) for k, v in node.items() if k != "origin" and v is not None}
        return node

    return strip(envelope)


normalizeEnvelope = normalize_envelope


def _scalar_to_js_value(scalar: Mapping[str, Any]) -> tuple[bool, Any]:
    k = scalar["k"]
    if k == "null":
        return True, None
    if k == "bool":
        return True, bool(scalar["v"])
    if k == "string":
        return True, str(scalar["v"])
    if k == "float":
        return True, _js_num(float(scalar["v"]))
    if k == "int":
        iv = int(scalar["v"])
        if not _is_safe_js_int(iv):
            return False, f"integer {scalar['v']} exceeds IEEE-754 safe integer range"
        return True, iv
    return False, f"unsupported scalar kind {k!r}"


def _resolve_int_bound(bound: Mapping[str, Any], env: Env) -> int | None:
    bk = bound.get("k")
    if bk == "int":
        return int(bound["v"])
    if bk == "const":
        try:
            val = env.const_num(bound["name"])
        except Exception:
            return None
        if is_int(val):
            return int(val)
        if is_float(val) and math.isfinite(val) and val.is_integer():
            return int(val)
    return None


def _resolve_float_bound(bound: Mapping[str, Any], env: Env) -> int | float | None:
    bk = bound.get("k")
    if bk == "float":
        return _js_num(float(bound["v"]))
    if bk == "int":
        iv = int(bound["v"])
        return iv if _is_safe_js_int(iv) else float(iv)
    if bk == "const":
        try:
            val = env.const_num(bound["name"])
        except Exception:
            return None
        if is_float(val):
            return _js_num(val)
        if is_int(val):
            return int(val) if _is_safe_js_int(val) else float(val)
    return None


def _is_std_member(expr: Mapping[str, Any], ns: str, fn: str) -> bool:
    if expr.get("e") != "member" or expr.get("name") != fn:
        return False
    x = expr.get("x")
    if not isinstance(x, Mapping) or x.get("e") != "member" or x.get("name") != ns:
        return False
    x2 = x.get("x")
    return isinstance(x2, Mapping) and x2.get("e") == "name" and x2.get("name") == "std"


def _match_int_pred(pred: Mapping[str, Any]) -> tuple[str, int] | None:
    if pred.get("e") != "call":
        return None
    args = pred.get("args") or []
    if len(args) != 1:
        return None
    arg = args[0]
    if not isinstance(arg, Mapping) or arg.get("e") != "lit":
        return None
    val = arg.get("value")
    if not isinstance(val, Mapping) or val.get("k") != "int":
        return None
    fn = pred.get("fn")
    if not isinstance(fn, Mapping):
        return None
    iv = int(val["v"])
    if _is_std_member(fn, "int", "at_least"):
        return ">=", iv
    if _is_std_member(fn, "int", "at_most"):
        return "<=", iv
    return None


def _match_string_length_pred(pred: Mapping[str, Any]) -> tuple[str, int] | None:
    if pred.get("e") != "lambda":
        return None
    params = pred.get("params") or []
    if len(params) != 1:
        return None
    p = params[0]
    body = pred.get("body")
    if not isinstance(body, Mapping) or body.get("e") != "bin":
        return None
    op = body.get("op")
    if op not in (">=", "<="):
        return None
    left = body.get("l")
    right = body.get("r")
    if not isinstance(left, Mapping) or left.get("e") != "call":
        return None
    fn = left.get("fn")
    args = left.get("args") or []
    if not isinstance(fn, Mapping) or not _is_std_member(fn, "string", "length"):
        return None
    if len(args) != 1 or not isinstance(args[0], Mapping):
        return None
    if args[0].get("e") != "name" or args[0].get("name") != p:
        return None
    if not isinstance(right, Mapping) or right.get("e") != "lit":
        return None
    rval = right.get("value")
    if not isinstance(rval, Mapping) or rval.get("k") != "int":
        return None
    iv = int(rval["v"])
    if iv >= 0 and _is_safe_js_int(iv):
        return str(op), iv
    return None


def _match_float_pred(pred: Mapping[str, Any]) -> tuple[str, int | float] | None:
    if pred.get("e") != "lambda":
        return None
    params = pred.get("params") or []
    if len(params) != 1:
        return None
    p = params[0]
    body = pred.get("body")
    if not isinstance(body, Mapping) or body.get("e") != "bin":
        return None
    op = body.get("op")
    if op not in (">=", "<=", "<", ">"):
        return None
    left = body.get("l")
    right = body.get("r")
    if not isinstance(left, Mapping) or left.get("e") != "name" or left.get("name") != p:
        return None
    if not isinstance(right, Mapping) or right.get("e") != "lit":
        return None
    rval = right.get("value")
    if not isinstance(rval, Mapping) or rval.get("k") not in ("float", "int"):
        return None
    try:
        num = float(rval["v"])
    except ValueError:
        return None
    if not math.isfinite(num):
        return None
    return str(op), _js_num(num)


def _expr_has_referrers(expr: Mapping[str, Any] | None) -> bool:
    if not isinstance(expr, Mapping):
        return False
    ek = expr.get("e")
    if ek == "referrers":
        return True
    if ek in ("lit", "quantity", "name", "ctx", "pattern"):
        return False
    if ek == "template":
        return any(
            isinstance(part, Mapping)
            and part.get("k") == "expr"
            and _expr_has_referrers(part.get("expr"))
            for part in expr.get("parts") or ()
        )
    if ek == "obj":
        for ent in expr.get("entries") or ():
            if isinstance(ent, Mapping) and _expr_has_referrers(ent.get("expr")):
                return True
        return False
    if ek == "arr":
        return any(
            isinstance(it, Mapping) and _expr_has_referrers(it.get("expr"))
            for it in expr.get("items") or ()
        )
    if ek in ("comp", "mapcomp"):
        head_keys = ("expr",) if ek == "comp" else ("key", "val")
        if any(_expr_has_referrers(expr.get(k)) for k in head_keys):
            return True
        for cl in expr.get("clauses") or ():
            if not isinstance(cl, Mapping):
                continue
            if _expr_has_referrers(cl.get("iter")):
                return True
            if any(_expr_has_referrers(flt) for flt in cl.get("filters") or ()):
                return True
        return False
    if ek == "bin":
        return _expr_has_referrers(expr.get("l")) or _expr_has_referrers(expr.get("r"))
    if ek == "un":
        return _expr_has_referrers(expr.get("x"))
    if ek == "if":
        return (
            _expr_has_referrers(expr.get("c"))
            or _expr_has_referrers(expr.get("t"))
            or _expr_has_referrers(expr.get("f"))
        )
    if ek == "lambda":
        return _expr_has_referrers(expr.get("body"))
    if ek == "call":
        if _expr_has_referrers(expr.get("fn")):
            return True
        return any(_expr_has_referrers(a) for a in expr.get("args") or ())
    if ek == "member":
        return _expr_has_referrers(expr.get("x"))
    if ek == "index":
        return _expr_has_referrers(expr.get("x")) or _expr_has_referrers(expr.get("i"))
    if ek == "with":
        return _expr_has_referrers(expr.get("base")) or _expr_has_referrers(expr.get("patch"))
    if ek == "match":
        if _expr_has_referrers(expr.get("subject")):
            return True
        return any(
            isinstance(arm, Mapping) and _expr_has_referrers(arm.get("body"))
            for arm in expr.get("arms") or ()
        )
    return False


def _annotations_meta(annotations: Sequence[Mapping[str, Any]] | None) -> tuple[str | None, bool]:
    description: str | None = None
    deprecated = False
    for ann in annotations or []:
        name = ann.get("name")
        args = ann.get("args") or []
        if name == "doc" and len(args) == 1:
            arg = args[0]
            if (
                isinstance(arg, Mapping)
                and arg.get("e") == "lit"
                and isinstance(arg.get("value"), Mapping)
                and arg["value"].get("k") == "string"
            ):
                description = str(arg["value"]["v"])
        elif name == "deprecated":
            deprecated = True
    return description, deprecated


def _extract_unit_enum_for_dimension(dim_ty: Mapping[str, Any], env: Env) -> list[str] | None:
    if dim_ty.get("k") != "named":
        return None
    name = str(dim_ty["name"])
    try:
        dim_vec = env.resolve_dim(name)
        target_key = key_of_vec(dim_vec)
    except Exception:
        return None
    units: list[str] = []
    for unit_name in env.unit_decls:
        try:
            uinfo = env.unit_info(unit_name)
        except Exception:
            continue
        if uinfo.get("key") == target_key:
            units.append(unit_name)
    if not units:
        return None
    units.sort()
    return units


def _type_display(ty: Mapping[str, Any]) -> str:
    tk = str(ty.get("k") or "")
    if tk in ("named", "prim"):
        return str(ty.get("name") or tk)
    return tk


class _ExportContext:
    def __init__(
        self,
        *,
        env: Env,
        boundary: Literal["input", "output"],
        bigint_json: Literal["number", "string-pattern"],
        embed: bool,
        type_decls_by_name: dict[str, dict[str, Any]],
        func_decls_by_name: dict[str, dict[str, Any]],
        const_decls_by_name: dict[str, dict[str, Any]],
        anon_root_name: str | None,
    ) -> None:
        self.env = env
        self.boundary = boundary
        self.bigint_json = bigint_json
        self.embed = embed
        self.type_decls_by_name = type_decls_by_name
        self.func_decls_by_name = func_decls_by_name
        self.const_decls_by_name = const_decls_by_name
        self.anon_root_name = anon_root_name
        self.losses: list[dict[str, Any]] = []


def _infer_expr_json_schema(
    expr: Mapping[str, Any],
    ec: _ExportContext,
    member_schemas: Mapping[str, dict[str, Any]],
) -> dict[str, Any]:
    ek = expr.get("e")
    if ek == "lit":
        sc = expr["value"]
        sk = sc["k"]
        if sk == "null":
            return {"type": "null"}
        if sk == "bool":
            return {"type": "boolean"}
        if sk == "string":
            return {"type": "string"}
        if sk == "int":
            if ec.bigint_json == "string-pattern":
                return {"type": "string", "pattern": _INT_STRING_PATTERN}
            return {"type": "integer"}
        if sk == "float":
            return {"type": "number"}
        return {}
    if ek in ("template", "pattern"):
        return {"type": "string"}
    if ek == "quantity":
        return {
            "type": "object",
            "properties": {"value": {"type": "number"}, "unit": {"type": "string"}},
            "required": ["value", "unit"],
            "additionalProperties": False,
        }
    if ek in ("arr", "comp", "referrers"):
        return {"type": "array"}
    if ek in ("obj", "mapcomp"):
        return {"type": "object"}
    if ek == "name":
        name = str(expr["name"])
        if name in member_schemas:
            return dict(member_schemas[name])
        if name in ec.const_decls_by_name and ec.const_decls_by_name[name].get("type") is not None:
            return _export_ir_type(ec.const_decls_by_name[name]["type"], "$", ec)
        return {}
    if ek == "bin":
        op = expr.get("op")
        if op in ("==", "!=", "<", "<=", ">", ">=", "&&", "||", "matches", "in"):
            return {"type": "boolean"}
        if op == "++":
            return {"type": "string"}
        if op in ("+", "-", "*", "/", "%"):
            return {"type": "number"}
        return {}
    if ek == "un":
        return {"type": "boolean" if expr.get("op") == "!" else "number"}
    if ek == "call":
        fn = expr.get("fn")
        if isinstance(fn, Mapping):
            if fn.get("e") == "name":
                fname = str(fn["name"])
                finfo = ec.func_decls_by_name.get(fname)
                if finfo is not None and finfo.get("ret") is not None:
                    return _export_ir_type(finfo["ret"], "$", ec)
            elif fn.get("e") == "member":
                mod_x = fn.get("x")
                fn_name = fn.get("name")
                if isinstance(mod_x, Mapping) and mod_x.get("e") == "member":
                    root_x = mod_x.get("x")
                    mod_name = mod_x.get("name")
                    if (
                        isinstance(root_x, Mapping)
                        and root_x.get("e") == "name"
                        and root_x.get("name") == "std"
                    ):
                        if mod_name == "string":
                            if fn_name in ("contains", "starts_with", "ends_with"):
                                return {"type": "boolean"}
                            if fn_name == "length":
                                return {"type": "integer"}
                            return {"type": "string"}
                        if mod_name == "array" and fn_name in ("count", "length"):
                            return {"type": "integer"}
                        if mod_name == "int":
                            return {"type": "integer"}
                        if mod_name == "float":
                            return {"type": "number"}
        return {}
    return {}


def _record_rule_walk(mem: Mapping[str, Any], path: str, ec: _ExportContext) -> None:
    mk = mem.get("m")
    if mk == "assert":
        aname = str(mem["name"])
        ec.losses.append(
            {
                "kind": "semantic_constraint",
                "path": path,
                "construct": f"assert {aname}",
                "boundary": "both",
                "impact": "lossy_roundtrip",
                "detail": (
                    f'assert "{aname}" is evaluated by Decl engine '
                    "and omitted from plain JSON Schema"
                ),
            }
        )
        if _expr_has_referrers(mem.get("cond")):
            ec.losses.append(
                {
                    "kind": "reverse_query",
                    "path": path,
                    "construct": "$referrers",
                    "boundary": "both",
                    "impact": "runtime_only",
                    "detail": f'assert "{aname}" uses reverse reference query $referrers(...)',
                }
            )
    elif mk == "when":
        ec.losses.append(
            {
                "kind": "semantic_constraint",
                "path": path,
                "construct": "when",
                "boundary": "both",
                "impact": "lossy_roundtrip",
                "detail": 'conditional constraint block "when" is evaluated only by Decl engine',
            }
        )
        if _expr_has_referrers(mem.get("cond")):
            ec.losses.append(
                {
                    "kind": "reverse_query",
                    "path": path,
                    "construct": "$referrers",
                    "boundary": "both",
                    "impact": "runtime_only",
                    "detail": "when guard uses reverse reference query $referrers(...)",
                }
            )
        for sub in mem.get("body") or ():
            _record_rule_walk(sub, path, ec)


def _apply_tail_loss(
    tail: Mapping[str, Any] | None, path: str, construct: str, ec: _ExportContext
) -> None:
    if tail is None:
        return
    ec.losses.append(
        {
            "kind": "semantic_constraint",
            "path": path,
            "construct": construct,
            "boundary": "both",
            "impact": "lossy_roundtrip",
            "detail": (
                "custom diagnostic else-tail message/reference is only produced by Decl engine"
            ),
        }
    )


def _can_merge_primitive_arm(arm: Mapping[str, Any]) -> str | None:
    ty = arm.get("type")
    if isinstance(ty, str) and ty in ("string", "integer", "number"):
        return ty
    return None


def _export_ir_type(ty: Mapping[str, Any], path: str, ec: _ExportContext) -> dict[str, Any]:
    tk = ty["k"]
    if tk == "prim":
        name = ty["name"]
        if name == "string":
            return {"type": "string"}
        if name == "bool":
            return {"type": "boolean"}
        if name == "null":
            return {"type": "null"}
        if name == "float":
            return {"type": "number"}
        if name == "int":
            if ec.bigint_json == "string-pattern":
                out: dict[str, Any] = {"type": "string", "pattern": _INT_STRING_PATTERN}
                if ec.embed:
                    out["x-decl-type"] = copy.deepcopy(dict(ty))
                return out
            ec.losses.append(
                {
                    "kind": "int64_precision",
                    "path": path,
                    "construct": "int",
                    "boundary": "both",
                    "impact": "runtime_only",
                    "detail": "arbitrary-precision Decl int is narrowed to JSON integer",
                }
            )
            out = {"type": "integer"}
            if ec.embed:
                out["x-decl-type"] = copy.deepcopy(dict(ty))
            return out
        if name == "uint":
            if ec.bigint_json == "string-pattern":
                out = {"type": "string", "pattern": _UINT_STRING_PATTERN}
                if ec.embed:
                    out["x-decl-type"] = copy.deepcopy(dict(ty))
                return out
            ec.losses.append(
                {
                    "kind": "int64_precision",
                    "path": path,
                    "construct": "uint",
                    "boundary": "both",
                    "impact": "runtime_only",
                    "detail": (
                        "arbitrary-precision Decl uint is narrowed to non-negative JSON integer"
                    ),
                }
            )
            out = {"type": "integer", "minimum": 0}
            if ec.embed:
                out["x-decl-type"] = copy.deepcopy(dict(ty))
            return out
        return {}

    if tk == "lit":
        sc = ty["value"]
        ok, js_val = _scalar_to_js_value(sc)
        if not ok:
            detail = str(js_val)
            if ec.bigint_json == "string-pattern" and sc["k"] == "int":
                out = {"const": str(sc["v"])}
                if ec.embed:
                    out["x-decl-type"] = copy.deepcopy(dict(ty))
                return out
            ec.losses.append(
                {
                    "kind": "int64_precision",
                    "path": path,
                    "construct": "int_literal",
                    "boundary": "both",
                    "impact": "lossy_roundtrip",
                    "detail": detail,
                }
            )
            fval = float(int(sc["v"])) if sc["k"] == "int" else 0.0
            out = {"const": _js_num(fval)}
            if ec.embed:
                out["x-decl-type"] = copy.deepcopy(dict(ty))
            return out
        out = {"const": js_val}
        if ec.embed and sc["k"] == "float":
            out["x-decl-type"] = copy.deepcopy(dict(ty))
        return out

    if tk == "pattern":
        re_src = str(ty["re"])
        expanded = re_src
        interpolated = "${" in re_src
        if interpolated:
            try:
                expanded = ec.env.expand_pattern(re_src)
            except Exception:
                expanded = re_src
        out = {"type": "string", "pattern": expanded}
        if ec.embed and interpolated:
            out["x-decl-type"] = copy.deepcopy(dict(ty))
        return out

    if tk == "range":
        lo = ty["lo"]
        hi = ty["hi"]
        excl = bool(ty.get("excl"))
        lo_is_const_big = False
        if lo.get("k") == "const":
            try:
                lo_is_const_big = is_int(ec.env.const_num(lo["name"]))
            except Exception:
                lo_is_const_big = False
        is_int_range = lo.get("k") == "int" or hi.get("k") == "int" or lo_is_const_big
        if is_int_range:
            lo_b = _resolve_int_bound(lo, ec.env)
            hi_b = _resolve_int_bound(hi, ec.env)
            out = {"type": "integer"}
            unsafe_prec = False
            if lo_b is not None:
                if _is_safe_js_int(lo_b):
                    out["minimum"] = lo_b
                else:
                    unsafe_prec = True
            if hi_b is not None:
                if _is_safe_js_int(hi_b):
                    out["exclusiveMaximum" if excl else "maximum"] = hi_b
                else:
                    unsafe_prec = True
            if unsafe_prec or lo_b is None or hi_b is None:
                ec.losses.append(
                    {
                        "kind": "int64_precision",
                        "path": path,
                        "construct": "int_range",
                        "boundary": "both",
                        "impact": "runtime_only",
                        "detail": "integer range bounds exceed JSON safe integer range",
                    }
                )
            if ec.embed and (lo.get("k") == "const" or hi.get("k") == "const" or unsafe_prec):
                out["x-decl-type"] = copy.deepcopy(dict(ty))
            return out
        lo_f = _resolve_float_bound(lo, ec.env)
        hi_f = _resolve_float_bound(hi, ec.env)
        out = {"type": "number"}
        if lo_f is not None:
            out["minimum"] = lo_f
        if hi_f is not None:
            out["exclusiveMaximum" if excl else "maximum"] = hi_f
        if ec.embed and (lo.get("k") in ("const", "float") or hi.get("k") in ("const", "float")):
            out["x-decl-type"] = copy.deepcopy(dict(ty))
        return out

    if tk == "array":
        items = _export_ir_type(ty["elem"], f"{path}[]", ec)
        out = {"type": "array", "items": items}
        lo_b_node = ty.get("lo")
        hi_b_node = ty.get("hi")
        excl = bool(ty.get("excl"))
        if lo_b_node is not None:
            b = _resolve_int_bound(lo_b_node, ec.env)
            if b is not None and _is_safe_js_int(b):
                out["minItems"] = b
        if hi_b_node is not None:
            b = _resolve_int_bound(hi_b_node, ec.env)
            if b is not None and _is_safe_js_int(b):
                out["maxItems"] = (b - 1) if excl else b
        if ec.embed and (
            (lo_b_node is not None and lo_b_node.get("k") == "const")
            or (hi_b_node is not None and hi_b_node.get("k") == "const")
            or excl
        ):
            out["x-decl-type"] = copy.deepcopy(dict(ty))
        return out

    if tk == "map":
        val_schema = _export_ir_type(ty["val"], f"{path}[*]", ec)
        key_ty = ty["key"]
        is_plain_str_key = key_ty.get("k") == "prim" and key_ty.get("name") == "string"
        out = {"type": "object", "additionalProperties": val_schema}
        if not is_plain_str_key:
            out["propertyNames"] = _export_ir_type(key_ty, f"{path}<key>", ec)
        if ec.embed and not is_plain_str_key:
            out["x-decl-type"] = copy.deepcopy(dict(ty))
        return out

    if tk == "union":
        arms = ty.get("arms") or ()
        if arms and all(a.get("k") == "lit" for a in arms):
            enum_vals: list[Any] = []
            exact = True
            has_float = False
            for a in arms:
                sc = a["value"]
                if sc["k"] == "float":
                    has_float = True
                ok, js_val = _scalar_to_js_value(sc)
                if ok:
                    enum_vals.append(js_val)
                else:
                    exact = False
                    ec.losses.append(
                        {
                            "kind": "int64_precision",
                            "path": path,
                            "construct": "int_enum",
                            "boundary": "both",
                            "impact": "lossy_roundtrip",
                            "detail": str(js_val),
                        }
                    )
                    fval = float(int(sc["v"])) if sc["k"] == "int" else 0.0
                    enum_vals.append(_js_num(fval))
            out = {"enum": enum_vals}
            if ec.embed and (not exact or has_float):
                out["x-decl-type"] = copy.deepcopy(dict(ty))
            return out
        return {"anyOf": [_export_ir_type(a, f"{path}|{idx}", ec) for idx, a in enumerate(arms)]}

    if tk == "isect":
        arms = ty.get("arms") or ()
        arm_schemas = [_export_ir_type(a, path, ec) for a in arms]
        if arm_schemas and all(
            _can_merge_primitive_arm(s) == "string" and "enum" not in s and "const" not in s
            for s in arm_schemas
        ):
            merged: dict[str, Any] = {"type": "string"}
            merge_ok = True
            for s in arm_schemas:
                for sk, sv in s.items():
                    if sk == "type" or sk.startswith("x-decl-"):
                        continue
                    if sk in merged:
                        if merged[sk] != sv:
                            merge_ok = False
                            break
                    else:
                        merged[sk] = copy.deepcopy(sv)
                if not merge_ok:
                    break
            if merge_ok:
                if ec.embed:
                    merged["x-decl-type"] = copy.deepcopy(dict(ty))
                return merged

        if arm_schemas and all(
            _can_merge_primitive_arm(s) in ("integer", "number") for s in arm_schemas
        ):
            target_type = (
                "integer"
                if all(_can_merge_primitive_arm(s) == "integer" for s in arm_schemas)
                else "number"
            )
            merged = {"type": target_type}
            for s in arm_schemas:
                for sk, sv in s.items():
                    if sk == "type" or sk.startswith("x-decl-"):
                        continue
                    if sk == "minimum":
                        if "minimum" not in merged or sv > merged["minimum"]:
                            merged["minimum"] = sv
                    elif sk == "maximum":
                        if "maximum" not in merged or sv < merged["maximum"]:
                            merged["maximum"] = sv
                    elif sk not in merged:
                        merged[sk] = copy.deepcopy(sv)
            if ec.embed:
                merged["x-decl-type"] = copy.deepcopy(dict(ty))
            return merged

        out = {"allOf": [_export_ir_type(a, f"{path}&{idx}", ec) for idx, a in enumerate(arms)]}
        if ec.embed:
            out["x-decl-type"] = copy.deepcopy(dict(ty))
        return out

    if tk == "record":
        properties: dict[str, dict[str, Any]] = {}
        required: list[str] = []
        member_schemas: dict[str, dict[str, Any]] = {}
        hidden_rules: list[dict[str, Any]] = []
        constraint_rules: list[dict[str, Any]] = []
        member_order: list[dict[str, Any]] = []

        for mem in ty.get("members") or ():
            if ec.embed:
                member_order.append(copy.deepcopy(dict(mem)))
            mk = mem["m"]
            if mk in ("required", "optional"):
                mname = str(mem["name"])
                prop_path = f"{path}.{mname}"
                prop_schema = _export_ir_type(mem["type"], prop_path, ec)
                desc, dep = _annotations_meta(mem.get("annotations"))
                if desc is not None:
                    prop_schema["description"] = desc
                if dep:
                    prop_schema["deprecated"] = True
                if mk == "required":
                    required.append(mname)
                member_schemas[mname] = prop_schema
                properties[mname] = prop_schema
            elif mk == "defaulted":
                mname = str(mem["name"])
                prop_path = f"{path}.{mname}"
                prop_schema = _export_ir_type(mem["type"], prop_path, ec)
                desc, dep = _annotations_meta(mem.get("annotations"))
                if desc is not None:
                    prop_schema["description"] = desc
                if dep:
                    prop_schema["deprecated"] = True
                d_expr = mem["expr"]
                if d_expr.get("e") == "lit":
                    ok, js_val = _scalar_to_js_value(d_expr["value"])
                    if ok:
                        prop_schema["default"] = js_val
                    else:
                        ec.losses.append(
                            {
                                "kind": "int64_precision",
                                "path": prop_path,
                                "construct": "default",
                                "boundary": "input",
                                "impact": "lossy_roundtrip",
                                "detail": str(js_val),
                            }
                        )
                    if ec.embed and d_expr["value"].get("k") == "float":
                        prop_schema["x-decl-default"] = {"expr": copy.deepcopy(d_expr)}
                else:
                    ec.losses.append(
                        {
                            "kind": "computed_default",
                            "path": prop_path,
                            "construct": "default",
                            "boundary": "input",
                            "impact": "runtime_only",
                            "detail": (
                                f'default for "{mname}" is computed dynamically '
                                "and cannot be represented as a static JSON default"
                            ),
                        }
                    )
                    if _expr_has_referrers(d_expr):
                        ec.losses.append(
                            {
                                "kind": "reverse_query",
                                "path": prop_path,
                                "construct": "$referrers",
                                "boundary": "both",
                                "impact": "runtime_only",
                                "detail": f'default expression for "{mname}" uses $referrers(...)',
                            }
                        )
                    if ec.embed:
                        prop_schema["x-decl-default"] = {"expr": copy.deepcopy(d_expr)}
                if ec.boundary == "output":
                    required.append(mname)
                member_schemas[mname] = prop_schema
                properties[mname] = prop_schema
            elif mk == "derived":
                mname = str(mem["name"])
                prop_path = f"{path}.{mname}"
                d_expr = mem["expr"]
                ec.losses.append(
                    {
                        "kind": "derived_computation",
                        "path": prop_path,
                        "construct": f"derived {mname}",
                        "boundary": "both",
                        "impact": "runtime_only",
                        "detail": f'derived member "{mname}" is computed by Decl engine',
                    }
                )
                if _expr_has_referrers(d_expr):
                    ec.losses.append(
                        {
                            "kind": "reverse_query",
                            "path": prop_path,
                            "construct": "$referrers",
                            "boundary": "both",
                            "impact": "runtime_only",
                            "detail": f'derived member "{mname}" uses $referrers(...)',
                        }
                    )
                if mem.get("type") is not None:
                    prop_schema = _export_ir_type(mem["type"], prop_path, ec)
                else:
                    prop_schema = _infer_expr_json_schema(d_expr, ec, member_schemas)
                prop_schema["readOnly"] = True
                desc, dep = _annotations_meta(mem.get("annotations"))
                if desc is not None:
                    prop_schema["description"] = desc
                if dep:
                    prop_schema["deprecated"] = True
                if ec.embed:
                    meta: dict[str, Any] = {"expr": copy.deepcopy(d_expr)}
                    if mem.get("type") is not None:
                        meta["type"] = copy.deepcopy(mem["type"])
                    if mem.get("annotations"):
                        meta["annotations"] = copy.deepcopy(list(mem["annotations"]))
                    prop_schema["x-decl-derived"] = meta
                member_schemas[mname] = prop_schema
                properties[mname] = prop_schema
                if ec.boundary == "output":
                    required.append(mname)
            elif mk == "hidden":
                mname = str(mem["name"])
                prop_path = f"{path}.{mname}"
                ec.losses.append(
                    {
                        "kind": "hidden_member",
                        "path": prop_path,
                        "construct": f"hidden {mname}",
                        "boundary": "both",
                        "impact": "runtime_only",
                        "detail": f'hidden member "{mname}" is omitted from serialized JSON output',
                    }
                )
                if _expr_has_referrers(mem.get("expr")):
                    ec.losses.append(
                        {
                            "kind": "reverse_query",
                            "path": prop_path,
                            "construct": "$referrers",
                            "boundary": "both",
                            "impact": "runtime_only",
                            "detail": f'hidden member "{mname}" uses $referrers(...)',
                        }
                    )
                if ec.embed:
                    hidden_rules.append(copy.deepcopy(dict(mem)))
            elif mk == "context":
                var_name = str(mem["variable"])
                ec.losses.append(
                    {
                        "kind": "semantic_constraint",
                        "path": f"{path}.{var_name}",
                        "construct": f"context {var_name}",
                        "boundary": "both",
                        "impact": "lossy_roundtrip",
                        "detail": f'inherited context binding "{var_name}" is Decl-only',
                    }
                )
                if ec.embed:
                    constraint_rules.append(copy.deepcopy(dict(mem)))
            elif mk in ("assert", "when"):
                _record_rule_walk(mem, path, ec)
                if ec.embed:
                    constraint_rules.append(copy.deepcopy(dict(mem)))

        out = {"type": "object", "properties": properties}
        if required:
            out["required"] = required
        out["additionalProperties"] = bool(ty.get("open"))
        if ec.embed:
            if hidden_rules:
                out["x-decl-hidden"] = hidden_rules
            if constraint_rules:
                out["x-decl-constraints"] = constraint_rules
            out["x-decl-member-order"] = member_order
        return out

    if tk == "named":
        name = str(ty["name"])
        args = ty.get("args") or []
        preds = ty.get("preds") or []
        ext = ty.get("ext")

        if name == "ref" and len(args) == 1:
            target_disp = _type_display(args[0])
            ec.losses.append(
                {
                    "kind": "reference_target",
                    "path": path,
                    "construct": f"ref<{target_disp}>",
                    "boundary": "both",
                    "impact": "lossy_roundtrip",
                    "detail": (
                        f"typed reference target ref<{target_disp}> "
                        "is narrowed to canonical Decl path string"
                    ),
                }
            )
            out = {"type": "string", "pattern": _CANONICAL_REF_PATTERN}
            if ec.embed:
                out["x-decl-ref"] = {"target": copy.deepcopy(args[0])}
            return out

        if name == "quantity" and len(args) == 1:
            dim_disp = _type_display(args[0])
            units = _extract_unit_enum_for_dimension(args[0], ec.env)
            ec.losses.append(
                {
                    "kind": "unit_quantity",
                    "path": path,
                    "construct": f"quantity<{dim_disp}>",
                    "boundary": "both",
                    "impact": "lossy_roundtrip",
                    "detail": (
                        f"dimensional quantity<{dim_disp}> is narrowed to "
                        "{ value, unit } without unit conversion arithmetic"
                    ),
                }
            )
            unit_schema: dict[str, Any] = (
                {"type": "string", "enum": units} if units is not None else {"type": "string"}
            )
            out = {
                "type": "object",
                "properties": {"value": {"type": "number"}, "unit": unit_schema},
                "required": ["value", "unit"],
                "additionalProperties": False,
            }
            if ec.embed:
                out["x-decl-quantity"] = {"dim": copy.deepcopy(args[0])}
            return out

        if name == "map" and len(args) == 2:
            return _export_ir_type({"k": "map", "key": args[0], "val": args[1]}, path, ec)

        if name in ("int", "uint", "float", "string") and not args and ext is None:
            if not preds:
                return _export_ir_type({"k": "prim", "name": name}, path, ec)
            if name == "int":
                lo_v: int | None = None
                hi_v: int | None = None
                has_unnarrowed = False
                for pred in preds:
                    m = _match_int_pred(pred)
                    if m is None:
                        has_unnarrowed = True
                    elif m[0] == ">=":
                        lo_v = m[1] if lo_v is None else max(lo_v, m[1])
                    else:
                        hi_v = m[1] if hi_v is None else min(hi_v, m[1])
                if has_unnarrowed:
                    ec.losses.append(
                        {
                            "kind": "semantic_constraint",
                            "path": path,
                            "construct": "int refinement",
                            "boundary": "both",
                            "impact": "lossy_roundtrip",
                            "detail": (
                                "custom integer refinement predicate cannot be "
                                "expressed in JSON Schema"
                            ),
                        }
                    )
                if ec.bigint_json == "string-pattern":
                    pat = (
                        _UINT_STRING_PATTERN
                        if lo_v is not None and lo_v >= 0
                        else _INT_STRING_PATTERN
                    )
                    out = {"type": "string", "pattern": pat}
                    if ec.embed:
                        out["x-decl-type"] = copy.deepcopy(dict(ty))
                    return out
                out = {"type": "integer"}
                safe_all = True
                if lo_v is not None:
                    if _is_safe_js_int(lo_v):
                        out["minimum"] = lo_v
                    else:
                        safe_all = False
                if hi_v is not None:
                    if _is_safe_js_int(hi_v):
                        out["maximum"] = hi_v
                    else:
                        safe_all = False
                if not safe_all or lo_v is None or hi_v is None:
                    construct = "uint" if (lo_v == 0 and hi_v is None) else "int"
                    ec.losses.append(
                        {
                            "kind": "int64_precision",
                            "path": path,
                            "construct": construct,
                            "boundary": "both",
                            "impact": "runtime_only",
                            "detail": (
                                "arbitrary-precision Decl integer is narrowed to JSON integer"
                            ),
                        }
                    )
                if ec.embed:
                    out["x-decl-type"] = copy.deepcopy(dict(ty))
                return out

            if name == "string":
                out = {"type": "string"}
                has_unnarrowed = False
                min_l: int | None = None
                max_l: int | None = None
                for pred in preds:
                    sm = _match_string_length_pred(pred)
                    if sm is None:
                        has_unnarrowed = True
                    elif sm[0] == ">=":
                        min_l = sm[1] if min_l is None else max(min_l, sm[1])
                    else:
                        max_l = sm[1] if max_l is None else min(max_l, sm[1])
                if min_l is not None:
                    out["minLength"] = min_l
                if max_l is not None:
                    out["maxLength"] = max_l
                if has_unnarrowed:
                    ec.losses.append(
                        {
                            "kind": "semantic_constraint",
                            "path": path,
                            "construct": "string refinement",
                            "boundary": "both",
                            "impact": "lossy_roundtrip",
                            "detail": (
                                "custom string refinement predicate cannot be "
                                "expressed in JSON Schema"
                            ),
                        }
                    )
                if ec.embed:
                    out["x-decl-type"] = copy.deepcopy(dict(ty))
                return out

            if name == "float":
                out = {"type": "number"}
                has_unnarrowed = False
                for pred in preds:
                    fm = _match_float_pred(pred)
                    if fm is None:
                        has_unnarrowed = True
                    elif fm[0] == ">=":
                        out["minimum"] = fm[1]
                    elif fm[0] == "<=":
                        out["maximum"] = fm[1]
                    elif fm[0] == "<":
                        out["exclusiveMaximum"] = fm[1]
                    else:
                        out["exclusiveMinimum"] = fm[1]
                if has_unnarrowed:
                    ec.losses.append(
                        {
                            "kind": "semantic_constraint",
                            "path": path,
                            "construct": "float refinement",
                            "boundary": "both",
                            "impact": "lossy_roundtrip",
                            "detail": (
                                "custom float refinement predicate cannot be "
                                "expressed in JSON Schema"
                            ),
                        }
                    )
                if ec.embed:
                    out["x-decl-type"] = copy.deepcopy(dict(ty))
                return out

        if not args and ext is None and not preds:
            if ec.anon_root_name == name and name in ec.type_decls_by_name:
                return _export_ir_type(ec.type_decls_by_name[name]["type"], "$", ec)
            if name in ec.type_decls_by_name:
                return {"$ref": f"#/$defs/{name}"}

        if ext is not None or preds:
            if ext is not None and name == "__RefineBase":
                base_schema = _export_ir_type(ext, path, ec)
            else:
                base_ty = {"k": "named", "name": name, "args": list(args)}
                base_schema = _export_ir_type(base_ty, path, ec)
            if preds:
                ec.losses.append(
                    {
                        "kind": "semantic_constraint",
                        "path": path,
                        "construct": f"refinement {name}",
                        "boundary": "both",
                        "impact": "lossy_roundtrip",
                        "detail": (
                            f"type refinement predicate(s) on {name} cannot be "
                            "represented in JSON Schema"
                        ),
                    }
                )
            if ext is not None and name != "__RefineBase":
                ext_schema = _export_ir_type(ext, path, ec)
                out = {"allOf": [base_schema, ext_schema]}
                if ec.embed:
                    out["x-decl-type"] = copy.deepcopy(dict(ty))
                return out
            out = dict(base_schema)
            if ec.embed:
                out["x-decl-type"] = copy.deepcopy(dict(ty))
            return out

        return {"x-decl-type": copy.deepcopy(dict(ty))} if ec.embed else {}

    if tk == "func":
        ec.losses.append(
            {
                "kind": "semantic_constraint",
                "path": path,
                "construct": "function type",
                "boundary": "both",
                "impact": "rejected",
                "detail": "function types cannot be serialized to JSON Schema",
            }
        )
        return {"x-decl-type": copy.deepcopy(dict(ty))} if ec.embed else {}

    return {}


def _resolve_compiled_model(
    target: CompiledSchema[Any] | CompiledModel | SchemaType[Any],
) -> CompiledModel:
    if isinstance(target, CompiledSchema):
        return target.model
    if isinstance(target, CompiledModel):
        return target
    if isinstance(target, SchemaType):
        return TypeCompiler.compile(target).model
    raise TypeError(f"expected CompiledSchema, CompiledModel, or SchemaType, got {target!r}")


def to_json_schema(
    target: CompiledSchema[Any] | CompiledModel | SchemaType[Any],
    options: Mapping[str, Any] | None = None,
    *,
    target_draft: str = "draft-2020-12",
    boundary: Literal["input", "output"] = "input",
    loss_policy: Literal["report", "strict", "embed"] = "report",
    bigint_json: Literal["number", "string-pattern"] = "number",
    title: str | None = None,
    root_type: str | None = None,
) -> dict[str, Any]:
    """Export a Decl compiled schema, model, or ``SchemaType`` to JSON Schema Draft 2020-12."""
    opts = options or {}
    eff_target = str(opts.get("target", target_draft))
    if eff_target != "draft-2020-12":
        raise ValueError(f"unsupported JSON Schema target: {eff_target!r}")
    eff_boundary: Literal["input", "output"] = opts.get("boundary", boundary)
    eff_policy: Literal["report", "strict", "embed"] = opts.get(
        "loss_policy", opts.get("lossPolicy", loss_policy)
    )
    eff_bigint: Literal["number", "string-pattern"] = opts.get(
        "bigint_json", opts.get("bigintJson", bigint_json)
    )
    eff_title = opts.get("title", title)
    eff_root_type = opts.get("root_type", opts.get("rootType", root_type))

    compiled_model = _resolve_compiled_model(target)
    envelope = normalize_envelope(compiled_model.envelope)
    modules = envelope["modules"]
    entry_mod = next((m for m in modules if m["id"] == envelope["entry"]), modules[0])

    has_anon_root = any(
        d["d"] == "type" and d["name"] == "__Root" for d in entry_mod["declarations"]
    )
    has_value_input = any(
        d["d"] == "input" and d["name"] == "__value" for d in entry_mod["declarations"]
    )
    anon_root_name: str | None = "__Root" if (has_anon_root and has_value_input) else None

    type_decls_by_name: dict[str, dict[str, Any]] = {}
    type_decl_order: list[str] = []
    func_decls_by_name: dict[str, dict[str, Any]] = {}
    const_decls_by_name: dict[str, dict[str, Any]] = {}
    inputs: list[tuple[str, dict[str, Any]]] = []
    outputs: list[tuple[str, dict[str, Any]]] = []

    for mod in modules:
        is_entry = mod["id"] == entry_mod["id"]
        for d in mod["declarations"]:
            dk = d["d"]
            if dk == "type":
                tname = str(d["name"])
                if tname not in type_decls_by_name or is_entry:
                    if tname not in type_decls_by_name:
                        type_decl_order.append(tname)
                    type_decls_by_name[tname] = {
                        "params_empty": not bool(d.get("params")),
                        "type": d["type"],
                        "tail": d.get("tail"),
                        "exported": bool(d.get("exported", False)),
                        "annotations": list(d.get("annotations") or ()),
                    }
            elif dk == "func" and is_entry:
                func_decls_by_name[str(d["name"])] = {"ret": d.get("ret")}
            elif dk == "const" and is_entry:
                const_decls_by_name[str(d["name"])] = {"type": d.get("type")}
            elif dk == "input" and is_entry:
                inputs.append((str(d["name"]), d["type"]))
            elif dk == "output" and is_entry:
                outputs.append((str(d["name"]), d["type"]))

    embed = eff_policy == "embed"
    ec = _ExportContext(
        env=compiled_model.linked_entry.env,
        boundary=eff_boundary,
        bigint_json=eff_bigint,
        embed=embed,
        type_decls_by_name=type_decls_by_name,
        func_decls_by_name=func_decls_by_name,
        const_decls_by_name=const_decls_by_name,
        anon_root_name=anon_root_name,
    )

    defs: dict[str, dict[str, Any]] = {}
    for name in type_decl_order:
        if anon_root_name == name:
            continue
        info = type_decls_by_name[name]
        if not info["params_empty"]:
            continue
        def_schema = _export_ir_type(info["type"], name, ec)
        desc, dep = _annotations_meta(info["annotations"])
        if desc is not None:
            def_schema["description"] = desc
        if dep:
            def_schema["deprecated"] = True
        _apply_tail_loss(info["tail"], name, f"type {name} else", ec)
        if embed:
            decl_meta: dict[str, Any] = {"exported": info["exported"]}
            if info["tail"] is not None:
                decl_meta["tail"] = copy.deepcopy(info["tail"])
            if info["annotations"]:
                decl_meta["annotations"] = copy.deepcopy(info["annotations"])
            def_schema["x-decl-meta"] = decl_meta
        defs[name] = def_schema

    root_body: dict[str, Any] = {}
    root_desc: str | None = None
    root_deprecated = False
    root_anns: list[dict[str, Any]] | None = None
    root_tail: dict[str, Any] | None = None
    root_exported = False
    root_is_anon = False

    if eff_root_type is not None:
        if eff_root_type not in type_decls_by_name:
            raise SchemaLossError([], f'to_json_schema: unknown root_type "{eff_root_type}"')
        root_body = {"$ref": f"#/$defs/{eff_root_type}"}
    elif anon_root_name is not None and anon_root_name in type_decls_by_name:
        info = type_decls_by_name[anon_root_name]
        root_desc, root_deprecated = _annotations_meta(info["annotations"])
        root_anns = info["annotations"]
        root_tail = info["tail"]
        root_exported = info["exported"]
        root_is_anon = True
        root_body = _export_ir_type(info["type"], "$", ec)
        _apply_tail_loss(info["tail"], "$", "root else", ec)
    elif eff_boundary == "output" and len(outputs) == 1:
        o_ty = outputs[0][1]
        if o_ty.get("k") == "named" and o_ty.get("name") in type_decls_by_name:
            root_body = {"$ref": f"#/$defs/{o_ty['name']}"}
        else:
            root_body = _export_ir_type(o_ty, "$", ec)
    elif len(inputs) == 1:
        i_ty = inputs[0][1]
        if i_ty.get("k") == "named" and i_ty.get("name") in type_decls_by_name:
            root_body = {"$ref": f"#/$defs/{i_ty['name']}"}
        else:
            root_body = _export_ir_type(i_ty, "$", ec)
    elif len(inputs) > 1:
        props: dict[str, Any] = {}
        req: list[str] = []
        for inp_name, inp_ty in inputs:
            props[inp_name] = _export_ir_type(inp_ty, f"$.{inp_name}", ec)
            req.append(inp_name)
        root_body = {
            "type": "object",
            "properties": props,
            "required": req,
            "additionalProperties": False,
        }
    elif len(outputs) == 1:
        root_body = _export_ir_type(outputs[0][1], "$", ec)
    elif type_decl_order:
        root_body = {"$ref": f"#/$defs/{type_decl_order[-1]}"}

    schema: dict[str, Any] = {"$schema": DRAFT_2020_12_SCHEMA_URI}
    if eff_title is not None:
        schema["title"] = eff_title
    if root_desc is not None:
        schema["description"] = root_desc
    if root_deprecated:
        schema["deprecated"] = True
    for k, v in root_body.items():
        schema[k] = v
    if defs:
        schema["$defs"] = defs

    if embed:
        schema["x-decl-version"] = IR_VERSION
        schema["x-decl-entry"] = envelope["entry"]
        if envelope.get("extensions"):
            schema["x-decl-extensions"] = list(envelope["extensions"])
        mod_decls: list[dict[str, Any]] = []
        non_type_decls: list[dict[str, Any]] = []
        for d in entry_mod["declarations"]:
            dk = d["d"]
            meta_item: dict[str, Any] = {"d": dk}
            if "name" in d:
                meta_item["name"] = d["name"]
            if dk == "type":
                generic = bool(d.get("params"))
                meta_item["generic"] = generic
                if generic:
                    non_type_decls.append(copy.deepcopy(d))
            else:
                non_type_decls.append(copy.deepcopy(d))
            mod_decls.append(meta_item)
        schema["x-decl-module"] = {"id": entry_mod["id"], "declarations": mod_decls}
        if non_type_decls:
            schema["x-decl-decls"] = non_type_decls
        if root_is_anon and anon_root_name is not None:
            ar: dict[str, Any] = {"name": anon_root_name, "exported": root_exported}
            if root_anns:
                ar["annotations"] = copy.deepcopy(root_anns)
            if root_tail is not None:
                ar["tail"] = copy.deepcopy(root_tail)
            schema["x-decl-anon-root"] = ar
        if len(modules) > 1:
            schema["x-decl-extra-modules"] = [
                copy.deepcopy(m) for m in modules if m["id"] != entry_mod["id"]
            ]

    sorted_losses = _sort_losses(ec.losses)
    fidelity: Literal["exact", "narrowed"] = "exact" if not sorted_losses else "narrowed"
    if eff_policy == "strict" and sorted_losses:
        raise SchemaLossError(sorted_losses)

    return {"schema": schema, "losses": sorted_losses, "fidelity": fidelity}


toJsonSchema = to_json_schema


# ---------------- Import: JSON Schema Draft 2020-12 -> Decl ----------------


def _js_to_ir_scalar(value: Any) -> dict[str, Any] | None:
    if value is None:
        return {"k": "null"}
    if is_bool(value):
        return {"k": "bool", "v": value}
    if is_str(value):
        return {"k": "string", "v": value}
    if is_int(value):
        return {"k": "int", "v": str(value)}
    if is_float(value):
        if not math.isfinite(value):
            return None
        if value.is_integer():
            return {"k": "int", "v": str(int(value))}
        return {"k": "float", "v": canonical_float(value)}
    return None


def _is_json_num(val: Any) -> TypeGuard[int | float]:
    return not isinstance(val, bool) and isinstance(val, (int, float)) and math.isfinite(float(val))


def _recover_member_from_prop_schema(
    prop_name: str, prop_obj: Mapping[str, Any]
) -> dict[str, Any] | None:
    dmeta = prop_obj.get("x-decl-derived")
    if not isinstance(dmeta, Mapping) or "expr" not in dmeta:
        return None
    mem: dict[str, Any] = {
        "m": "derived",
        "name": prop_name,
        "expr": copy.deepcopy(dmeta["expr"]),
    }
    if dmeta.get("type") is not None:
        mem["type"] = copy.deepcopy(dmeta["type"])
    if dmeta.get("annotations"):
        mem["annotations"] = copy.deepcopy(list(dmeta["annotations"]))
    return mem


class _ImportContext:
    def __init__(self, defs_by_name: Mapping[str, Mapping[str, Any]]) -> None:
        self.losses: list[dict[str, Any]] = []
        self.defs_by_name = defs_by_name


def _reconstruct_ir_type_from_embed(
    node: Mapping[str, Any], ic: _ImportContext, path: str
) -> dict[str, Any]:
    if isinstance(node.get("x-decl-type"), Mapping):
        return copy.deepcopy(dict(node["x-decl-type"]))
    if isinstance(node.get("x-decl-ref"), Mapping) and isinstance(
        node["x-decl-ref"].get("target"), Mapping
    ):
        return {
            "k": "named",
            "name": "ref",
            "args": [copy.deepcopy(dict(node["x-decl-ref"]["target"]))],
        }
    if isinstance(node.get("x-decl-quantity"), Mapping) and isinstance(
        node["x-decl-quantity"].get("dim"), Mapping
    ):
        return {
            "k": "named",
            "name": "quantity",
            "args": [copy.deepcopy(dict(node["x-decl-quantity"]["dim"]))],
        }
    if isinstance(node.get("$ref"), str) and node["$ref"].startswith("#/$defs/"):
        return {"k": "named", "name": node["$ref"][len("#/$defs/") :], "args": []}
    if "const" in node:
        sc = _js_to_ir_scalar(node["const"])
        if sc is not None:
            return {"k": "lit", "value": sc}
    if isinstance(node.get("enum"), list):
        arms = [
            {"k": "lit", "value": sc}
            for item in node["enum"]
            if (sc := _js_to_ir_scalar(item)) is not None
        ]
        return {"k": "union", "arms": arms}
    if isinstance(node.get("anyOf"), list):
        return {
            "k": "union",
            "arms": [
                _reconstruct_ir_type_from_embed(a, ic, f"{path}|{idx}")
                for idx, a in enumerate(node["anyOf"])
                if isinstance(a, Mapping)
            ],
        }
    if isinstance(node.get("allOf"), list):
        return {
            "k": "isect",
            "arms": [
                _reconstruct_ir_type_from_embed(a, ic, f"{path}&{idx}")
                for idx, a in enumerate(node["allOf"])
                if isinstance(a, Mapping)
            ],
        }
    if node.get("type") == "array" or isinstance(node.get("items"), Mapping):
        elem = (
            _reconstruct_ir_type_from_embed(node["items"], ic, f"{path}[]")
            if isinstance(node.get("items"), Mapping)
            else {"k": "prim", "name": "string"}
        )
        out: dict[str, Any] = {"k": "array", "elem": elem, "excl": False}
        if _is_json_num(node.get("minItems")):
            out["lo"] = {"k": "int", "v": str(int(node["minItems"]))}
        if _is_json_num(node.get("maxItems")):
            out["hi"] = {"k": "int", "v": str(int(node["maxItems"]))}
        return out
    if node.get("type") == "object" and isinstance(node.get("x-decl-member-order"), list):
        props = node.get("properties") if isinstance(node.get("properties"), Mapping) else {}
        hidden_map: dict[str, dict[str, Any]] = {}
        for h in node.get("x-decl-hidden") or ():
            if isinstance(h, Mapping) and h.get("m") == "hidden" and isinstance(h.get("name"), str):
                hidden_map[h["name"]] = copy.deepcopy(dict(h))
        members: list[dict[str, Any]] = []
        for orig_mem in node["x-decl-member-order"]:
            if not isinstance(orig_mem, Mapping):
                continue
            mk = orig_mem.get("m")
            if mk == "hidden":
                hname = str(orig_mem["name"])
                members.append(copy.deepcopy(hidden_map.get(hname, dict(orig_mem))))
            elif mk == "derived":
                dname = str(orig_mem["name"])
                po = props.get(dname) if isinstance(props, Mapping) else None
                rec = (
                    _recover_member_from_prop_schema(dname, po) if isinstance(po, Mapping) else None
                )
                members.append(rec if rec is not None else copy.deepcopy(dict(orig_mem)))
            elif mk in ("required", "optional"):
                mname = str(orig_mem["name"])
                po = props.get(mname) if isinstance(props, Mapping) else None
                if isinstance(po, Mapping):
                    new_mem = copy.deepcopy(dict(orig_mem))
                    new_mem["type"] = _reconstruct_ir_type_from_embed(po, ic, f"{path}.{mname}")
                    members.append(new_mem)
                else:
                    members.append(copy.deepcopy(dict(orig_mem)))
            elif mk == "defaulted":
                mname = str(orig_mem["name"])
                po = props.get(mname) if isinstance(props, Mapping) else None
                if isinstance(po, Mapping):
                    new_mem = copy.deepcopy(dict(orig_mem))
                    new_mem["type"] = _reconstruct_ir_type_from_embed(po, ic, f"{path}.{mname}")
                    xdef = po.get("x-decl-default")
                    if isinstance(xdef, Mapping) and isinstance(xdef.get("expr"), Mapping):
                        new_mem["expr"] = copy.deepcopy(dict(xdef["expr"]))
                    elif "default" in po:
                        sc = _js_to_ir_scalar(po["default"])
                        if sc is not None:
                            new_mem["expr"] = {"e": "lit", "value": sc}
                    members.append(new_mem)
                else:
                    members.append(copy.deepcopy(dict(orig_mem)))
            else:
                members.append(copy.deepcopy(dict(orig_mem)))
        return {
            "k": "record",
            "members": members,
            "open": node.get("additionalProperties") is True,
        }
    if node.get("type") == "object" and not node.get("properties"):
        ap = node.get("additionalProperties")
        if isinstance(ap, Mapping):
            pn = node.get("propertyNames")
            key_ty = (
                _reconstruct_ir_type_from_embed(pn, ic, f"{path}<key>")
                if isinstance(pn, Mapping)
                else {"k": "prim", "name": "string"}
            )
            val_ty = _reconstruct_ir_type_from_embed(ap, ic, f"{path}[*]")
            return {"k": "map", "key": key_ty, "val": val_ty}
    return _convert_foreign_json_schema(node, path, ic)


def _convert_foreign_json_schema(node_raw: Any, path: str, ic: _ImportContext) -> dict[str, Any]:
    if isinstance(node_raw, bool):
        if not node_raw:
            ic.losses.append(
                {
                    "kind": "unsupported_combinator",
                    "path": path,
                    "construct": "false schema",
                    "boundary": "both",
                    "impact": "rejected",
                    "detail": (
                        "boolean false schema (never valid) has no direct Decl type equivalent"
                    ),
                }
            )
        return {
            "k": "union",
            "arms": [
                {"k": "prim", "name": "string"},
                {"k": "prim", "name": "int"},
                {"k": "prim", "name": "float"},
                {"k": "prim", "name": "bool"},
                {"k": "prim", "name": "null"},
                {"k": "array", "elem": {"k": "prim", "name": "string"}, "excl": False},
                {"k": "record", "members": [], "open": True},
            ],
        }
    if not isinstance(node_raw, Mapping):
        ic.losses.append(
            {
                "kind": "unsupported_combinator",
                "path": path,
                "construct": "invalid schema node",
                "boundary": "both",
                "impact": "rejected",
                "detail": "expected JSON Schema object or boolean",
            }
        )
        return {"k": "prim", "name": "string"}

    node = node_raw
    for uk in _UNSUPPORTED_FOREIGN_KEYS:
        if uk in node:
            ic.losses.append(
                {
                    "kind": "unsupported_combinator",
                    "path": path,
                    "construct": uk,
                    "boundary": "both",
                    "impact": "lossy_roundtrip",
                    "detail": (
                        f'JSON Schema keyword "{uk}" is not supported directly by '
                        "Decl structural types"
                    ),
                }
            )
    if node.get("uniqueItems") is True:
        ic.losses.append(
            {
                "kind": "unsupported_combinator",
                "path": path,
                "construct": "uniqueItems",
                "boundary": "both",
                "impact": "lossy_roundtrip",
                "detail": (
                    'JSON Schema "uniqueItems: true" is not enforced structurally by Decl arrays'
                ),
            }
        )

    if isinstance(node.get("$ref"), str):
        ref_str = node["$ref"]
        target_name: str | None = None
        if ref_str.startswith("#/$defs/"):
            target_name = ref_str[len("#/$defs/") :]
        elif ref_str.startswith("#/definitions/"):
            target_name = ref_str[len("#/definitions/") :]
        if target_name is not None and "/" not in target_name and target_name in ic.defs_by_name:
            return {"k": "named", "name": target_name, "args": []}
        ic.losses.append(
            {
                "kind": "unsupported_combinator",
                "path": path,
                "construct": f"$ref {ref_str}",
                "boundary": "both",
                "impact": "rejected",
                "detail": (
                    f'external or unsupported JSON Pointer $ref "{ref_str}" '
                    "cannot be linked in Decl"
                ),
            }
        )
        return {"k": "prim", "name": "string"}

    if "const" in node:
        sc = _js_to_ir_scalar(node["const"])
        if sc is not None:
            return {"k": "lit", "value": sc}
        ic.losses.append(
            {
                "kind": "unsupported_combinator",
                "path": path,
                "construct": "const object/array",
                "boundary": "both",
                "impact": "lossy_roundtrip",
                "detail": (
                    'non-scalar JSON Schema "const" cannot be lowered to a literal scalar type'
                ),
            }
        )
        return {"k": "record", "members": [], "open": True}

    if isinstance(node.get("enum"), list):
        arms: list[dict[str, Any]] = []
        for item in node["enum"]:
            sc = _js_to_ir_scalar(item)
            if sc is not None:
                arms.append({"k": "lit", "value": sc})
            else:
                ic.losses.append(
                    {
                        "kind": "unsupported_combinator",
                        "path": path,
                        "construct": "enum non-scalar",
                        "boundary": "both",
                        "impact": "lossy_roundtrip",
                        "detail": "non-scalar enum member omitted in Decl union",
                    }
                )
        if len(arms) == 1:
            return arms[0]
        if not arms:
            return {"k": "prim", "name": "null"}
        return {"k": "union", "arms": arms}

    if isinstance(node.get("anyOf"), list) and node["anyOf"]:
        converted = [
            _convert_foreign_json_schema(a, f"{path}.anyOf[{idx}]", ic)
            for idx, a in enumerate(node["anyOf"])
        ]
        return converted[0] if len(converted) == 1 else {"k": "union", "arms": converted}

    if isinstance(node.get("oneOf"), list) and node["oneOf"]:
        ic.losses.append(
            {
                "kind": "unsupported_combinator",
                "path": path,
                "construct": "oneOf",
                "boundary": "both",
                "impact": "lossy_roundtrip",
                "detail": 'JSON Schema exclusive "oneOf" is widened to Decl union type',
            }
        )
        converted = [
            _convert_foreign_json_schema(a, f"{path}.oneOf[{idx}]", ic)
            for idx, a in enumerate(node["oneOf"])
        ]
        return converted[0] if len(converted) == 1 else {"k": "union", "arms": converted}

    if isinstance(node.get("allOf"), list) and node["allOf"]:
        converted = [
            _convert_foreign_json_schema(a, f"{path}.allOf[{idx}]", ic)
            for idx, a in enumerate(node["allOf"])
        ]
        return converted[0] if len(converted) == 1 else {"k": "isect", "arms": converted}

    ty_field = node.get("type")
    if isinstance(ty_field, list):
        arms = [_convert_foreign_json_schema({**dict(node), "type": t}, path, ic) for t in ty_field]
        return arms[0] if len(arms) == 1 else {"k": "union", "arms": arms}

    ty_name = ty_field if isinstance(ty_field, str) else None
    if ty_name == "boolean":
        return {"k": "prim", "name": "bool"}
    if ty_name == "null":
        return {"k": "prim", "name": "null"}

    if (
        ty_name == "string"
        or isinstance(node.get("pattern"), str)
        or _is_json_num(node.get("minLength"))
        or _is_json_num(node.get("maxLength"))
    ):
        pattern_ir: dict[str, Any] | None = None
        if isinstance(node.get("pattern"), str):
            pat = node["pattern"]
            perr = pattern_error(pat)
            if perr is not None:
                ic.losses.append(
                    {
                        "kind": "non_portable_regex",
                        "path": path,
                        "construct": "pattern",
                        "boundary": "both",
                        "impact": "rejected",
                        "detail": f"E4119: non-portable regex /{pat}/: {perr}",
                    }
                )
            else:
                pattern_ir = {"k": "pattern", "re": pat}

        preds: list[dict[str, Any]] = []

        def make_len_pred(op: str, val: int | float) -> dict[str, Any]:
            return {
                "e": "lambda",
                "params": ["_v0"],
                "body": {
                    "e": "bin",
                    "op": op,
                    "l": {
                        "e": "call",
                        "fn": {
                            "e": "member",
                            "x": {
                                "e": "member",
                                "x": {"e": "name", "name": "std"},
                                "name": "string",
                            },
                            "name": "length",
                        },
                        "args": [{"e": "name", "name": "_v0"}],
                    },
                    "r": {"e": "lit", "value": {"k": "int", "v": str(int(val))}},
                },
            }

        if _is_json_num(node.get("minLength")):
            preds.append(make_len_pred(">=", node["minLength"]))
        if _is_json_num(node.get("maxLength")):
            preds.append(make_len_pred("<=", node["maxLength"]))

        if pattern_ir is not None and preds:
            return {
                "k": "isect",
                "arms": [
                    pattern_ir,
                    {"k": "named", "name": "string", "args": [], "preds": preds},
                ],
            }
        if pattern_ir is not None:
            return pattern_ir
        if preds:
            return {"k": "named", "name": "string", "args": [], "preds": preds}
        return {"k": "prim", "name": "string"}

    if ty_name == "integer":
        ex_min = node.get("exclusiveMinimum")
        min_v = node.get("minimum")
        lo: int | None = None
        if _is_json_num(ex_min):
            lo = math.floor(float(ex_min)) + 1
        elif _is_json_num(min_v):
            lo = math.ceil(float(min_v))

        ex_max = node.get("exclusiveMaximum")
        max_v = node.get("maximum")
        excl = _is_json_num(ex_max)
        hi: int | None = None
        if _is_json_num(ex_max):
            hi = math.ceil(float(ex_max))
        elif _is_json_num(max_v):
            hi = math.floor(float(max_v))

        if lo is not None and hi is not None:
            return {
                "k": "range",
                "lo": {"k": "int", "v": str(lo)},
                "hi": {"k": "int", "v": str(hi)},
                "excl": excl,
            }
        if lo is not None or hi is not None:
            preds = []

            def mk_std_int(fn_name: str, iv: int) -> dict[str, Any]:
                return {
                    "e": "call",
                    "fn": {
                        "e": "member",
                        "x": {"e": "member", "x": {"e": "name", "name": "std"}, "name": "int"},
                        "name": fn_name,
                    },
                    "args": [{"e": "lit", "value": {"k": "int", "v": str(iv)}}],
                }

            if lo is not None:
                preds.append(mk_std_int("at_least", lo))
            if hi is not None:
                preds.append(mk_std_int("at_most", (hi - 1) if excl else hi))
            return {"k": "named", "name": "int", "args": [], "preds": preds}
        return {"k": "prim", "name": "int"}

    if ty_name == "number":
        min_v = node.get("minimum") if _is_json_num(node.get("minimum")) else None
        ex_min = (
            node.get("exclusiveMinimum") if _is_json_num(node.get("exclusiveMinimum")) else None
        )
        max_v = node.get("maximum") if _is_json_num(node.get("maximum")) else None
        ex_max = (
            node.get("exclusiveMaximum") if _is_json_num(node.get("exclusiveMaximum")) else None
        )
        if min_v is not None and ex_min is None and (max_v is not None or ex_max is not None):
            excl = ex_max is not None
            hi_f = float(ex_max if excl else max_v)  # type: ignore[arg-type]
            lo_f = float(min_v)
            return {
                "k": "range",
                "lo": {"k": "float", "v": canonical_float(lo_f)},
                "hi": {"k": "float", "v": canonical_float(hi_f)},
                "excl": excl,
            }
        preds = []

        def mk_float_pred(op: str, num: Any) -> dict[str, Any]:
            return {
                "e": "lambda",
                "params": ["_v0"],
                "body": {
                    "e": "bin",
                    "op": op,
                    "l": {"e": "name", "name": "_v0"},
                    "r": {
                        "e": "lit",
                        "value": {"k": "float", "v": canonical_float(float(num))},
                    },
                },
            }

        if min_v is not None:
            preds.append(mk_float_pred(">=", min_v))
        if ex_min is not None:
            preds.append(mk_float_pred(">", ex_min))
        if max_v is not None:
            preds.append(mk_float_pred("<=", max_v))
        if ex_max is not None:
            preds.append(mk_float_pred("<", ex_max))
        if not preds:
            return {"k": "prim", "name": "float"}
        return {"k": "named", "name": "float", "args": [], "preds": preds}

    if ty_name == "array" or "items" in node:
        elem = (
            _convert_foreign_json_schema(node["items"], f"{path}[]", ic)
            if "items" in node
            else {"k": "prim", "name": "string"}
        )
        out: dict[str, Any] = {"k": "array", "elem": elem, "excl": False}
        if _is_json_num(node.get("minItems")):
            out["lo"] = {"k": "int", "v": str(int(node["minItems"]))}
        if _is_json_num(node.get("maxItems")):
            out["hi"] = {"k": "int", "v": str(int(node["maxItems"]))}
        return out

    if ty_name == "object" or "properties" in node or "additionalProperties" in node:
        props = node.get("properties") if isinstance(node.get("properties"), Mapping) else None
        req_set = {r for r in (node.get("required") or ()) if isinstance(r, str)}
        ap = node.get("additionalProperties")
        if not props and isinstance(ap, Mapping):
            pn = node.get("propertyNames")
            key_ty = (
                _convert_foreign_json_schema(pn, f"{path}<key>", ic)
                if isinstance(pn, Mapping)
                else {"k": "prim", "name": "string"}
            )
            val_ty = _convert_foreign_json_schema(ap, f"{path}[*]", ic)
            return {"k": "map", "key": key_ty, "val": val_ty}
        members: list[dict[str, Any]] = []
        if props:
            for k, v in props.items():
                ks = str(k)
                prop_ty = _convert_foreign_json_schema(v, f"{path}.{ks}", ic)
                anns: list[dict[str, Any]] = []
                if isinstance(v, Mapping):
                    if isinstance(v.get("description"), str):
                        anns.append(
                            {
                                "name": "doc",
                                "args": [
                                    {"e": "lit", "value": {"k": "string", "v": v["description"]}}
                                ],
                            }
                        )
                    if v.get("deprecated") is True:
                        anns.append({"name": "deprecated", "args": []})
                if ks in req_set:
                    mem: dict[str, Any] = {"m": "required", "name": ks, "type": prop_ty}
                elif isinstance(v, Mapping) and "default" in v:
                    sc = _js_to_ir_scalar(v["default"])
                    if sc is not None:
                        mem = {
                            "m": "defaulted",
                            "name": ks,
                            "type": prop_ty,
                            "expr": {"e": "lit", "value": sc},
                        }
                    else:
                        mem = {"m": "optional", "name": ks, "type": prop_ty}
                else:
                    mem = {"m": "optional", "name": ks, "type": prop_ty}
                if anns:
                    mem["annotations"] = anns
                members.append(mem)
        open_flag = (
            True if "additionalProperties" not in node else bool(node["additionalProperties"])
        )
        return {"k": "record", "members": members, "open": open_flag}

    return {"k": "record", "members": [], "open": True}


def _decl_matches_meta(item: Mapping[str, Any], d_kind: str, d_name: str | None) -> bool:
    if item.get("d") != d_kind:
        return False
    if d_name is None:
        return True
    return item.get("name") == d_name


def _import_embedded_schema(schema: Mapping[str, Any], module_id: str) -> dict[str, Any]:
    entry = str(schema.get("x-decl-entry") or module_id)
    defs_raw = schema.get("$defs")
    defs_by_name: dict[str, Mapping[str, Any]] = (
        {str(k): v for k, v in defs_raw.items() if isinstance(v, Mapping)}
        if isinstance(defs_raw, Mapping)
        else {}
    )
    ic = _ImportContext(defs_by_name)
    non_type_queue: list[dict[str, Any]] = [
        copy.deepcopy(dict(d)) for d in (schema.get("x-decl-decls") or ()) if isinstance(d, Mapping)
    ]
    anon_meta = (
        schema["x-decl-anon-root"] if isinstance(schema.get("x-decl-anon-root"), Mapping) else None
    )
    extensions: list[str] = [
        str(x) for x in (schema.get("x-decl-extensions") or ()) if isinstance(x, str)
    ]
    extra_modules: list[dict[str, Any]] = [
        copy.deepcopy(dict(m))
        for m in (schema.get("x-decl-extra-modules") or ())
        if isinstance(m, Mapping)
    ]

    def take_non_type(d_kind: str, d_name: str | None) -> dict[str, Any] | None:
        for idx, item in enumerate(non_type_queue):
            if _decl_matches_meta(item, d_kind, d_name):
                return non_type_queue.pop(idx)
        return None

    def rebuild_type_decl(name: str) -> dict[str, Any]:
        if anon_meta is not None and anon_meta.get("name") == name:
            root_ty = _reconstruct_ir_type_from_embed(schema, ic, "$")
            td: dict[str, Any] = {
                "d": "type",
                "name": name,
                "params": [],
                "type": root_ty,
                "exported": bool(anon_meta.get("exported", False)),
            }
            if anon_meta.get("annotations"):
                td["annotations"] = copy.deepcopy(list(anon_meta["annotations"]))
            if anon_meta.get("tail") is not None:
                td["tail"] = copy.deepcopy(anon_meta["tail"])
            return td
        def_node = defs_by_name.get(name)
        if def_node is None:
            fallback = take_non_type("type", name)
            if fallback is not None:
                return fallback
            raise SchemaLossError([], f'from_json_schema: missing $defs entry "{name}"')
        ty = _reconstruct_ir_type_from_embed(def_node, ic, name)
        td = {
            "d": "type",
            "name": name,
            "params": [],
            "type": ty,
            "exported": False,
        }
        meta = def_node.get("x-decl-meta")
        if isinstance(meta, Mapping):
            td["exported"] = bool(meta.get("exported", False))
            if meta.get("tail") is not None:
                td["tail"] = copy.deepcopy(meta["tail"])
            if meta.get("annotations"):
                td["annotations"] = copy.deepcopy(list(meta["annotations"]))
        return td

    decls: list[dict[str, Any]] = []
    mod_meta = schema.get("x-decl-module")
    if isinstance(mod_meta, Mapping):
        mod_id = str(mod_meta.get("id") or entry)
        for item in mod_meta.get("declarations") or ():
            if not isinstance(item, Mapping):
                continue
            d_kind = item.get("d")
            if not isinstance(d_kind, str):
                continue
            d_name = item.get("name") if isinstance(item.get("name"), str) else None
            generic = item.get("generic") is True
            if d_kind == "type" and not generic:
                if d_name is not None:
                    decls.append(rebuild_type_decl(d_name))
            else:
                nt = take_non_type(d_kind, d_name)
                if nt is not None:
                    decls.append(nt)
    else:
        mod_id = entry
        for name in defs_by_name:
            decls.append(rebuild_type_decl(name))
        decls.extend(non_type_queue)

    envelope = {
        "ir_version": IR_VERSION,
        "entry": entry,
        "modules": [{"id": mod_id, "declarations": decls}, *extra_modules],
        "extensions": extensions,
    }
    struct_diags = validate_ir_envelope(envelope, entry)
    if struct_diags:
        raise ValueError(f"from_json_schema produced invalid IR: {struct_diags[0]['message']}")
    compiled = compile_model(envelope)
    if not compiled["ok"] or compiled["model"] is None:
        first = compiled["diagnostics"][0]["message"] if compiled["diagnostics"] else "error"
        raise ValueError(f"from_json_schema: embedded IR compilation failed: {first}")
    return {"model": compiled["model"], "losses": [], "fidelity": "exact"}


def from_json_schema(
    json_schema: Mapping[str, Any] | bool,
    options: Mapping[str, Any] | None = None,
    *,
    loss_policy: Literal["report", "strict", "embed"] = "report",
    root_type: str | None = None,
    module_id: str = "<json-schema>",
) -> dict[str, Any]:
    """Import Draft 2020-12 or ``x-decl-*`` embedded JSON Schema into ``CompiledModel``."""
    opts = options or {}
    eff_policy: Literal["report", "strict", "embed"] = opts.get(
        "loss_policy", opts.get("lossPolicy", loss_policy)
    )
    eff_root_type = opts.get("root_type", opts.get("rootType", root_type))
    eff_mod_id = str(opts.get("module_id") or opts.get("moduleId") or module_id)

    if isinstance(json_schema, Mapping) and json_schema.get("x-decl-version") == IR_VERSION:
        return _import_embedded_schema(json_schema, eff_mod_id)

    if not isinstance(json_schema, Mapping):
        if isinstance(json_schema, bool):
            schema_obj: Mapping[str, Any] = {}
        else:
            raise ValueError("from_json_schema expects a JSON Schema object or boolean")
    else:
        schema_obj = json_schema

    raw_defs = schema_obj.get("$defs")
    if not isinstance(raw_defs, Mapping):
        raw_defs = schema_obj.get("definitions")
    defs_by_name: dict[str, Mapping[str, Any]] = (
        {str(k): v for k, v in raw_defs.items() if isinstance(v, Mapping)}
        if isinstance(raw_defs, Mapping)
        else {}
    )

    ic = _ImportContext(defs_by_name)
    decls: list[dict[str, Any]] = []
    for name, def_node in defs_by_name.items():
        ty = _convert_foreign_json_schema(def_node, name, ic)
        anns: list[dict[str, Any]] = []
        if isinstance(def_node.get("description"), str):
            anns.append(
                {
                    "name": "doc",
                    "args": [{"e": "lit", "value": {"k": "string", "v": def_node["description"]}}],
                }
            )
        if def_node.get("deprecated") is True:
            anns.append({"name": "deprecated", "args": []})
        td: dict[str, Any] = {"d": "type", "name": name, "type": ty, "exported": True}
        if anns:
            td["annotations"] = anns
        decls.append(td)

    ref_val = schema_obj.get("$ref")
    if (
        isinstance(ref_val, str)
        and ref_val.startswith("#/$defs/")
        and "/" not in ref_val[len("#/$defs/") :]
        and ref_val[len("#/$defs/") :] in defs_by_name
    ):
        root_type_ref = {"k": "named", "name": ref_val[len("#/$defs/") :], "args": []}
    else:
        root_ir = _convert_foreign_json_schema(json_schema, "$", ic)
        root_name = str(eff_root_type or "__Root")
        root_anns: list[dict[str, Any]] = []
        if isinstance(schema_obj.get("description"), str):
            root_anns.append(
                {
                    "name": "doc",
                    "args": [
                        {"e": "lit", "value": {"k": "string", "v": schema_obj["description"]}}
                    ],
                }
            )
        if schema_obj.get("deprecated") is True:
            root_anns.append({"name": "deprecated", "args": []})
        root_td: dict[str, Any] = {
            "d": "type",
            "name": root_name,
            "type": root_ir,
            "exported": True,
        }
        if root_anns:
            root_td["annotations"] = root_anns
        decls.append(root_td)
        root_type_ref = {"k": "named", "name": root_name, "args": []}

    decls.append({"d": "input", "name": "__value", "type": root_type_ref, "exported": True})
    envelope = {
        "ir_version": IR_VERSION,
        "entry": eff_mod_id,
        "modules": [{"id": eff_mod_id, "declarations": decls}],
        "extensions": [],
    }

    sorted_losses = _sort_losses(ic.losses)
    if eff_policy == "strict" and sorted_losses:
        raise SchemaLossError(sorted_losses)

    struct_diags = validate_ir_envelope(envelope, eff_mod_id)
    if struct_diags:
        raise ValueError(f"from_json_schema produced invalid IR: {struct_diags[0]['message']}")
    compiled = compile_model(envelope)
    if not compiled["ok"] or compiled["model"] is None:
        first = compiled["diagnostics"][0]["message"] if compiled["diagnostics"] else "error"
        raise ValueError(f"from_json_schema compilation failed: {first}")

    return {
        "model": compiled["model"],
        "losses": sorted_losses,
        "fidelity": "exact" if not sorted_losses else "narrowed",
    }


fromJsonSchema = from_json_schema


def export_hybrid_bundle(
    target: CompiledSchema[Any] | CompiledModel | SchemaType[Any],
    options: Mapping[str, Any] | None = None,
    *,
    target_draft: str = "draft-2020-12",
    boundary: Literal["input", "output"] = "input",
    loss_policy: Literal["report", "embed"] = "embed",
    bigint_json: Literal["number", "string-pattern"] = "number",
    title: str | None = None,
    root_type: str | None = None,
) -> dict[str, Any]:
    """Export both canonical ``decl-ir/v1`` IR and Draft 2020-12 JSON Schema together."""
    opts = dict(options or {})
    if "loss_policy" not in opts and "lossPolicy" not in opts:
        opts["loss_policy"] = loss_policy
    compiled_model = _resolve_compiled_model(target)
    res = to_json_schema(
        target,
        opts,
        target_draft=target_draft,
        boundary=boundary,
        bigint_json=bigint_json,
        title=title,
        root_type=root_type,
    )
    return {
        "ir": compiled_model.envelope,
        "jsonSchema": res["schema"],
        "losses": res["losses"],
        "fidelity": res["fidelity"],
    }


exportHybridBundle = export_hybrid_bundle


__all__ = [
    "DRAFT_2020_12_SCHEMA_URI",
    "SchemaLossError",
    "exportHybridBundle",
    "export_hybrid_bundle",
    "fromJsonSchema",
    "from_json_schema",
    "normalizeEnvelope",
    "normalize_envelope",
    "toJsonSchema",
    "to_json_schema",
]
