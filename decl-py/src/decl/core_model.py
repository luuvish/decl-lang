"""Stage 1 Semantic Core builder, compiler, validator, evaluator, and inspector
operating purely on ``decl-ir/v1`` without filesystem I/O or surface checks (``E4052``).
"""

from __future__ import annotations

import builtins as _builtins
import math
from collections.abc import Callable, Mapping, Sequence
from typing import Any

from .checker import check_semantic_module
from .ir import (
    IR_VERSION,
    canonical_float,
    diag_to_core_diagnostic,
    ir_to_decls,
    make_core_diagnostic,
    parse_json_lossless,
    validate_ir_envelope,
)
from .module import link_modules, run_universe
from .semantics import JObj, is_bool, is_float, is_int, is_str, json_str, sort_diags

# Aliases for builtin scalar types so methods named ``bool``/``int``/``float``/``str``
# on the builder classes do not shadow builtin types inside class-scope annotations.
_Bool = _builtins.bool
_Int = _builtins.int
_Float = _builtins.float
_Str = _builtins.str

# ---------------- lossless values and inputs ----------------


class _CoreValueNs:
    """Namespace of constructors for lossless ``CoreValue`` values."""

    def null(self) -> dict[_Str, Any]:
        """Construct a ``null`` CoreValue."""
        return {"k": "null"}

    def bool(self, v: _Bool) -> dict[_Str, Any]:
        """Construct a ``bool`` CoreValue."""
        if not is_bool(v):
            raise TypeError(f"expected bool for cv.bool, got {type(v).__name__}")
        return {"k": "bool", "v": v}

    def int(self, v: _Int) -> dict[_Str, Any]:
        """Construct an exact arbitrary-precision integer CoreValue."""
        if is_bool(v) or not is_int(v):
            raise TypeError(f"expected int (not bool) for cv.int, got {type(v).__name__}")
        return {"k": "int", "v": v}

    def float(self, v: _Float) -> dict[_Str, Any]:
        """Construct a finite float CoreValue (distinct from integers such as ``6`` vs ``6.0``)."""
        if is_bool(v) or not (is_float(v) or is_int(v)):
            raise TypeError(f"expected float for cv.float, got {type(v).__name__}")
        f = float(v)
        if not math.isfinite(f):
            raise ValueError(f"non-finite CoreValue float: {v!r}")
        return {"k": "float", "v": 0.0 if f == 0.0 else f}

    def str(self, v: _Str) -> dict[_Str, Any]:
        """Construct a string CoreValue."""
        if not is_str(v):
            raise TypeError(f"expected str for cv.str, got {type(v).__name__}")
        return {"k": "string", "v": v}

    def arr(self, items: Sequence[dict[_Str, Any]]) -> dict[_Str, Any]:
        """Construct an ordered array CoreValue."""
        return {"k": "array", "items": list(items)}

    def obj(
        self, entries: Sequence[tuple[_Str, dict[_Str, Any]]] | Mapping[_Str, dict[_Str, Any]]
    ) -> dict[_Str, Any]:
        """Construct an ordered object CoreValue preserving entry order."""
        pairs = list(entries.items()) if isinstance(entries, Mapping) else list(entries)
        return {"k": "object", "entries": pairs}


cv = _CoreValueNs()


def core_input_json(text: str) -> dict[str, Any]:
    """Build a ``CoreInput`` wrapping canonical UTF-8 JSON document text."""
    return {"kind": "json", "text": text}


def core_input_value(value: dict[str, Any]) -> dict[str, Any]:
    """Build a ``CoreInput`` wrapping a lossless ``CoreValue``."""
    return {"kind": "value", "value": value}


def core_value_to_json(val: dict[str, Any]) -> str:
    """Serialize a ``CoreValue`` into canonical single-line UTF-8 JSON."""
    k = val["k"]
    if k == "null":
        return "null"
    if k == "bool":
        return "true" if val["v"] else "false"
    if k == "int":
        return str(val["v"])
    if k == "float":
        return canonical_float(float(val["v"]))
    if k == "string":
        return json_str(val["v"])
    if k == "array":
        return "[" + ",".join(core_value_to_json(it) for it in val["items"]) + "]"
    if k == "object":
        return (
            "{"
            + ",".join(f"{json_str(ek)}:{core_value_to_json(ev)}" for ek, ev in val["entries"])
            + "}"
        )
    raise ValueError(f"unknown CoreValue kind: {k!r}")


def _raw_to_core_value(v: Any) -> dict[str, Any]:
    if v is None:
        return {"k": "null"}
    if is_bool(v):
        return {"k": "bool", "v": v}
    if is_int(v):
        return {"k": "int", "v": v}
    if is_float(v):
        if not math.isfinite(v):
            raise ValueError(f"non-finite float in JSON: {v!r}")
        return {"k": "float", "v": 0.0 if v == 0.0 else v}
    if is_str(v):
        return {"k": "string", "v": v}
    if isinstance(v, list):
        return {"k": "array", "items": [_raw_to_core_value(it) for it in v]}
    if isinstance(v, JObj):
        return {"k": "object", "entries": [(ek, _raw_to_core_value(ev)) for ek, ev in v.entries]}
    if isinstance(v, dict):
        return {"k": "object", "entries": [(ek, _raw_to_core_value(ev)) for ek, ev in v.items()]}
    raise ValueError(f"unsupported value in json_to_core_value: {v!r}")


def json_to_core_value(json_text: str) -> dict[str, Any]:
    """Decode UTF-8 JSON text losslessly into a ``CoreValue``."""
    return _raw_to_core_value(parse_json_lossless(json_text))


def _core_value_to_raw(val: dict[str, Any]) -> Any:
    k = val["k"]
    if k == "null":
        return None
    if k == "bool":
        v = val["v"]
        if not is_bool(v):
            raise ValueError("invalid bool CoreValue")
        return v
    if k == "int":
        v = val["v"]
        if is_bool(v) or not is_int(v):
            raise ValueError("invalid int CoreValue")
        return v
    if k == "float":
        v = val["v"]
        if is_bool(v) or not (is_float(v) or is_int(v)):
            raise ValueError("invalid float CoreValue")
        f = float(v)
        if not math.isfinite(f):
            raise ValueError("non-finite float CoreValue")
        return 0.0 if f == 0.0 else f
    if k == "string":
        v = val["v"]
        if not is_str(v):
            raise ValueError("invalid string CoreValue")
        return v
    if k == "array":
        return [_core_value_to_raw(it) for it in val["items"]]
    if k == "object":
        return JObj([(ek, _core_value_to_raw(ev)) for ek, ev in val["entries"]])
    raise ValueError(f"unknown CoreValue kind: {k!r}")


# ---------------- low-level IR builders (t, m, e, d) ----------------


class _TypeBuilders:
    """Constructors for portable ``IrType`` and ``IrBound`` nodes."""

    def scalar_null(self) -> dict[_Str, Any]:
        """Null ``IrScalar``."""
        return {"k": "null"}

    def scalar_bool(self, v: _Bool) -> dict[_Str, Any]:
        """Boolean ``IrScalar``."""
        return {"k": "bool", "v": bool(v)}

    def scalar_int(self, v: _Int | _Str) -> dict[_Str, Any]:
        """Integer ``IrScalar``."""
        return {"k": "int", "v": str(v)}

    def scalar_float(self, v: _Float) -> dict[_Str, Any]:
        """Finite float ``IrScalar``."""
        return {"k": "float", "v": canonical_float(float(v))}

    def scalar_str(self, v: _Str) -> dict[_Str, Any]:
        """String ``IrScalar``."""
        return {"k": "string", "v": v}

    def b_int(self, v: _Int | _Str) -> dict[_Str, Any]:
        """Integer ``IrBound``."""
        return {"k": "int", "v": str(v)}

    def b_float(self, v: _Float) -> dict[_Str, Any]:
        """Finite float ``IrBound``."""
        return {"k": "float", "v": canonical_float(float(v))}

    def b_const(self, name: _Str) -> dict[_Str, Any]:
        """Named constant ``IrBound``."""
        return {"k": "const", "name": name}

    def prim(self, name: _Str) -> dict[_Str, Any]:
        """Primitive type node by name."""
        return {"k": "prim", "name": name}

    def int(self) -> dict[_Str, Any]:
        """Primitive ``int`` type."""
        return {"k": "prim", "name": "int"}

    def uint(self) -> dict[_Str, Any]:
        """Primitive ``uint`` type."""
        return {"k": "prim", "name": "uint"}

    def float(self) -> dict[_Str, Any]:
        """Primitive ``float`` type."""
        return {"k": "prim", "name": "float"}

    def bool(self) -> dict[_Str, Any]:
        """Primitive ``bool`` type."""
        return {"k": "prim", "name": "bool"}

    def string(self) -> dict[_Str, Any]:
        """Primitive ``string`` type."""
        return {"k": "prim", "name": "string"}

    def str(self) -> dict[_Str, Any]:
        """Alias for primitive ``string`` type."""
        return {"k": "prim", "name": "string"}

    def null_type(self) -> dict[_Str, Any]:
        """Primitive ``null`` type."""
        return {"k": "prim", "name": "null"}

    def null(self) -> dict[_Str, Any]:
        """Alias for primitive ``null`` type."""
        return {"k": "prim", "name": "null"}

    def lit(self, value: dict[_Str, Any]) -> dict[_Str, Any]:
        """Literal singleton type."""
        return {"k": "lit", "value": value}

    def range(
        self, lo: dict[_Str, Any], hi: dict[_Str, Any], *, excl: _Bool = False
    ) -> dict[_Str, Any]:
        """Numeric range type ``lo..hi`` or ``lo..<hi``."""
        return {"k": "range", "lo": lo, "hi": hi, "excl": bool(excl)}

    def pattern(self, re_src: _Str) -> dict[_Str, Any]:
        """Regular-expression string type."""
        return {"k": "pattern", "re": re_src}

    def record(self, members: Sequence[dict[_Str, Any]], *, open: _Bool = False) -> dict[_Str, Any]:
        """Record type containing ordered members."""
        return {"k": "record", "members": list(members), "open": bool(open)}

    def map(self, key: dict[_Str, Any], val: dict[_Str, Any]) -> dict[_Str, Any]:
        """Key-value map type ``{[K]: V}``."""
        return {"k": "map", "key": key, "val": val}

    def array(
        self,
        elem: dict[_Str, Any],
        lo: dict[_Str, Any] | None = None,
        hi: dict[_Str, Any] | None = None,
        *,
        excl: _Bool = False,
    ) -> dict[_Str, Any]:
        """Array type with optional cardinality bounds."""
        out: dict[_Str, Any] = {"k": "array", "elem": elem}
        if lo is not None:
            out["lo"] = lo
        if hi is not None:
            out["hi"] = hi
        if excl:
            out["excl"] = True
        return out

    def union(self, arms: Sequence[dict[_Str, Any]]) -> dict[_Str, Any]:
        """Union type ``A | B``."""
        return {"k": "union", "arms": list(arms)}

    def nullable(self, base: dict[_Str, Any]) -> dict[_Str, Any]:
        """Nullable shorthand ``T | null``."""
        return {"k": "union", "arms": [base, {"k": "prim", "name": "null"}]}

    def isect(self, arms: Sequence[dict[_Str, Any]]) -> dict[_Str, Any]:
        """Intersection type ``A & B``."""
        return {"k": "isect", "arms": list(arms)}

    def func(self, params: Sequence[dict[_Str, Any]], ret: dict[_Str, Any]) -> dict[_Str, Any]:
        """Function type."""
        return {"k": "func", "params": list(params), "ret": ret}

    def named(
        self,
        name: _Str,
        args: Sequence[dict[_Str, Any]] = (),
        *,
        preds: Sequence[dict[_Str, Any]] = (),
        ext: dict[_Str, Any] | None = None,
    ) -> dict[_Str, Any]:
        """Named type reference, generic application, refinement predicates, or record extension."""
        out: dict[_Str, Any] = {"k": "named", "name": name, "args": list(args)}
        if preds:
            out["preds"] = list(preds)
        if ext is not None:
            out["ext"] = ext
        return out

    def ref(self, target: dict[_Str, Any]) -> dict[_Str, Any]:
        """Typed reference ``ref<T>``."""
        return {"k": "named", "name": "ref", "args": [target]}


class _MemberBuilders:
    """Constructors for portable ``IrMember`` nodes."""

    def _wrap(
        self,
        body: dict[str, Any],
        *,
        annotations: Sequence[dict[str, Any]] = (),
        origin: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        if annotations:
            body["annotations"] = list(annotations)
        if origin is not None:
            body["origin"] = origin
        return body

    def required(
        self,
        name: str,
        ty: dict[str, Any],
        *,
        annotations: Sequence[dict[str, Any]] = (),
        origin: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        """Required member ``name: ty``."""
        return self._wrap(
            {"m": "required", "name": name, "type": ty},
            annotations=annotations,
            origin=origin,
        )

    def optional(
        self,
        name: str,
        ty: dict[str, Any],
        *,
        annotations: Sequence[dict[str, Any]] = (),
        origin: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        """Optional member ``name?: ty``."""
        return self._wrap(
            {"m": "optional", "name": name, "type": ty},
            annotations=annotations,
            origin=origin,
        )

    def defaulted(
        self,
        name: str,
        ty: dict[str, Any],
        expr: dict[str, Any],
        *,
        annotations: Sequence[dict[str, Any]] = (),
        origin: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        """Defaulted member ``name?: ty = expr``."""
        return self._wrap(
            {"m": "defaulted", "name": name, "type": ty, "expr": expr},
            annotations=annotations,
            origin=origin,
        )

    def derived(
        self,
        name: str,
        expr: dict[str, Any],
        ty: dict[str, Any] | None = None,
        *,
        annotations: Sequence[dict[str, Any]] = (),
        origin: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        """Derived member ``name [: ty] = expr``."""
        body: dict[str, Any] = {"m": "derived", "name": name}
        if ty is not None:
            body["type"] = ty
        body["expr"] = expr
        return self._wrap(body, annotations=annotations, origin=origin)

    def hidden(
        self,
        name: str,
        expr: dict[str, Any],
        ty: dict[str, Any] | None = None,
        *,
        annotations: Sequence[dict[str, Any]] = (),
        origin: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        """Hidden helper member ``name$ [: ty] = expr``."""
        body: dict[str, Any] = {"m": "hidden", "name": name}
        if ty is not None:
            body["type"] = ty
        body["expr"] = expr
        return self._wrap(body, annotations=annotations, origin=origin)

    def context(
        self,
        variable: str,
        ty: dict[str, Any],
        *,
        annotations: Sequence[dict[str, Any]] = (),
        origin: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        """Context binding ``context $parent|$root|$key: ty``."""
        return self._wrap(
            {"m": "context", "variable": variable, "type": ty},
            annotations=annotations,
            origin=origin,
        )

    def assert_(
        self,
        name: str,
        cond: dict[str, Any],
        tail: dict[str, Any] | None = None,
        *,
        annotations: Sequence[dict[str, Any]] = (),
        origin: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        """Assertion constraint ``assert name: cond [else tail]``."""
        body: dict[str, Any] = {"m": "assert", "name": name, "cond": cond}
        if tail is not None:
            body["tail"] = tail
        return self._wrap(body, annotations=annotations, origin=origin)

    def when(
        self,
        cond: dict[str, Any],
        body: Sequence[dict[str, Any]],
        *,
        annotations: Sequence[dict[str, Any]] = (),
        origin: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        """Guarded member block ``when cond { ... }``."""
        return self._wrap(
            {"m": "when", "cond": cond, "body": list(body)},
            annotations=annotations,
            origin=origin,
        )

    def inline(self, severity: str, template: Sequence[str | dict[str, Any]]) -> dict[str, Any]:
        """Inline ``else`` diagnostic tail."""
        return {"t": "inline", "severity": severity, "template": e.t_parts(template)}

    def ref_tail(self, name: str, args: Sequence[dict[str, Any]] = ()) -> dict[str, Any]:
        """Diagnostic template reference ``else`` tail."""
        return {"t": "ref", "name": name, "args": list(args)}


class _ExprBuilders:
    """Constructors for syntax-free ``IrExpr`` nodes."""

    def null(self) -> dict[_Str, Any]:
        """``null`` literal expression."""
        return {"e": "lit", "value": {"k": "null"}}

    def bool(self, v: _Bool) -> dict[_Str, Any]:
        """Boolean literal expression."""
        return {"e": "lit", "value": {"k": "bool", "v": bool(v)}}

    def int(self, v: _Int | _Str) -> dict[_Str, Any]:
        """Arbitrary-precision integer literal expression."""
        return {"e": "lit", "value": {"k": "int", "v": str(v)}}

    def float(self, v: _Float) -> dict[_Str, Any]:
        """Finite float literal expression."""
        return {"e": "lit", "value": {"k": "float", "v": canonical_float(float(v))}}

    def str(self, v: _Str) -> dict[_Str, Any]:
        """String literal expression."""
        return {"e": "lit", "value": {"k": "string", "v": v}}

    def quantity(self, num: _Str | _Float, unit: _Str) -> dict[_Str, Any]:
        """Unit quantity literal expression."""
        num_str = num if isinstance(num, str) else canonical_float(float(num))
        return {"e": "quantity", "num": num_str, "unit": unit}

    def text(self, s: _Str) -> dict[_Str, Any]:
        """Template literal text part."""
        return {"k": "text", "v": s}

    def t_expr(self, expr: dict[_Str, Any]) -> dict[_Str, Any]:
        """Template interpolated expression part."""
        return {"k": "expr", "expr": expr}

    def t_parts(self, parts: Sequence[_Str | dict[_Str, Any]]) -> list[dict[_Str, Any]]:
        """Normalize raw strings, expressions, or template parts into ``IrTemplatePart[]``."""
        out: list[dict[_Str, Any]] = []
        for p in parts:
            if isinstance(p, str):
                out.append({"k": "text", "v": p})
            elif isinstance(p, dict) and p.get("k") in ("text", "expr"):
                out.append(p)
            else:
                out.append({"k": "expr", "expr": p})
        return out

    def template(self, parts: Sequence[_Str | dict[_Str, Any]]) -> dict[_Str, Any]:
        """Interpolated template string expression."""
        return {"e": "template", "parts": self.t_parts(parts)}

    def name(self, name: _Str) -> dict[_Str, Any]:
        """Identifier or qualified name expression."""
        return {"e": "name", "name": name}

    def ctx(self, name: _Str) -> dict[_Str, Any]:
        """Context variable expression (``$this``, ``$parent``, ``$root``, ``$key``, ``$path``)."""
        return {"e": "ctx", "name": name}

    def referrers(self, ty: _Str, member: _Str) -> dict[_Str, Any]:
        """``$referrers(ty, member)`` query expression."""
        return {"e": "referrers", "type": ty, "member": member}

    def kv(self, key: _Str, val: dict[_Str, Any]) -> dict[_Str, Any]:
        """Key-value object entry."""
        return {"kind": "kv", "key": key, "val": val}

    def obj_spread(self, expr: dict[_Str, Any]) -> dict[_Str, Any]:
        """Spread object entry."""
        return {"kind": "spread", "expr": expr}

    def obj(
        self, entries: Sequence[dict[_Str, Any]] | Mapping[_Str, dict[_Str, Any]]
    ) -> dict[_Str, Any]:
        """Object literal expression."""
        if isinstance(entries, Mapping):
            norm = [{"kind": "kv", "key": k, "val": v} for k, v in entries.items()]
        else:
            norm = list(entries)
        return {"e": "obj", "entries": norm}

    def arr_item(self, expr: dict[_Str, Any], *, spread: _Bool = False) -> dict[_Str, Any]:
        """Array element entry."""
        return {"spread": bool(spread), "expr": expr}

    def arr(self, items: Sequence[dict[_Str, Any]]) -> dict[_Str, Any]:
        """Array literal expression."""
        norm = [
            it
            if isinstance(it, dict) and "spread" in it and "expr" in it
            else {"spread": False, "expr": it}
            for it in items
        ]
        return {"e": "arr", "items": norm}

    def clause(
        self,
        v: _Str,
        iter_expr: dict[_Str, Any],
        filters: Sequence[dict[_Str, Any]] = (),
    ) -> dict[_Str, Any]:
        """Comprehension generator clause."""
        return {"v": v, "iter": iter_expr, "filters": list(filters)}

    def comp(self, head: dict[_Str, Any], clauses: Sequence[dict[_Str, Any]]) -> dict[_Str, Any]:
        """List comprehension expression."""
        return {"e": "comp", "head": head, "clauses": list(clauses)}

    def mapcomp(
        self,
        key: dict[_Str, Any],
        val: dict[_Str, Any],
        clauses: Sequence[dict[_Str, Any]],
    ) -> dict[_Str, Any]:
        """Map comprehension expression."""
        return {"e": "mapcomp", "key": key, "val": val, "clauses": list(clauses)}

    def bin(self, op: _Str, l: dict[_Str, Any], r: dict[_Str, Any]) -> dict[_Str, Any]:
        """Binary operator expression."""
        return {"e": "bin", "op": op, "l": l, "r": r}

    def un(self, op: _Str, x: dict[_Str, Any]) -> dict[_Str, Any]:
        """Unary operator expression."""
        return {"e": "un", "op": op, "x": x}

    def if_(
        self, c: dict[_Str, Any], t_expr: dict[_Str, Any], f_expr: dict[_Str, Any]
    ) -> dict[_Str, Any]:
        """Conditional ``if c then t else f`` expression."""
        return {"e": "if", "c": c, "t": t_expr, "f": f_expr}

    def lambda_(self, params: Sequence[_Str], body: dict[_Str, Any]) -> dict[_Str, Any]:
        """Lambda expression."""
        return {"e": "lambda", "params": list(params), "body": body}

    def call(self, fn: dict[_Str, Any], args: Sequence[dict[_Str, Any]] = ()) -> dict[_Str, Any]:
        """Function or diagnostic template call expression."""
        return {"e": "call", "fn": fn, "args": list(args)}

    def member(self, x: dict[_Str, Any], name: _Str, *, safe: _Bool = False) -> dict[_Str, Any]:
        """Member projection ``x.name`` or safe navigation ``x?.name``."""
        out: dict[_Str, Any] = {"e": "member", "x": x, "name": name}
        if safe:
            out["safe"] = True
        return out

    def index(self, x: dict[_Str, Any], idx: dict[_Str, Any]) -> dict[_Str, Any]:
        """Indexing expression ``x[i]``."""
        return {"e": "index", "x": x, "i": idx}

    def with_(self, base: dict[_Str, Any], patch: dict[_Str, Any]) -> dict[_Str, Any]:
        """Record override expression ``base with patch``."""
        return {"e": "with", "base": base, "patch": patch}

    def pattern(self, re_src: _Str) -> dict[_Str, Any]:
        """Regex pattern literal expression."""
        return {"e": "pattern", "re": re_src}

    def arm(
        self, v: _Str, body: dict[_Str, Any], ty: dict[_Str, Any] | None = None
    ) -> dict[_Str, Any]:
        """Single arm inside a ``match`` expression."""
        out: dict[_Str, Any] = {"v": v}
        if ty is not None:
            out["type"] = ty
        out["body"] = body
        return out

    def match(self, subject: dict[_Str, Any], arms: Sequence[dict[_Str, Any]]) -> dict[_Str, Any]:
        """Pattern-matching ``match`` expression."""
        return {"e": "match", "subject": subject, "arms": list(arms)}


class _DeclBuilders:
    """Constructors for portable ``IrDecl`` declarations and helper metadata."""

    def _finish(
        self,
        decl: dict[str, Any],
        *,
        exported: bool = False,
        annotations: Sequence[dict[str, Any]] = (),
        origin: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        if exported:
            decl["exported"] = True
        if annotations:
            decl["annotations"] = list(annotations)
        if origin is not None:
            decl["origin"] = origin
        return decl

    def annotation(
        self,
        name: str,
        args: Sequence[dict[str, Any]] = (),
        *,
        origin: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        """Annotation descriptor."""
        out: dict[str, Any] = {"name": name, "args": list(args)}
        if origin is not None:
            out["origin"] = origin
        return out

    def type_param(self, name: str, ty: dict[str, Any] | None = None) -> dict[str, Any]:
        """Generic type/value parameter descriptor."""
        out: dict[str, Any] = {"name": name}
        if ty is not None:
            out["type"] = ty
        return out

    def typed_param(self, name: str, ty: dict[str, Any]) -> dict[str, Any]:
        """Typed parameter descriptor for ``func`` and ``diagnostic`` declarations."""
        return {"name": name, "type": ty}

    def type_decl(
        self,
        name: str,
        ty: dict[str, Any],
        *,
        params: Sequence[dict[str, Any]] = (),
        tail: dict[str, Any] | None = None,
        exported: bool = False,
        annotations: Sequence[dict[str, Any]] = (),
        origin: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        """``type`` declaration."""
        out: dict[str, Any] = {"d": "type", "name": name}
        if params:
            out["params"] = list(params)
        out["type"] = ty
        if tail is not None:
            out["tail"] = tail
        return self._finish(out, exported=exported, annotations=annotations, origin=origin)

    def const_decl(
        self,
        name: str,
        expr: dict[str, Any],
        *,
        ty: dict[str, Any] | None = None,
        exported: bool = False,
        annotations: Sequence[dict[str, Any]] = (),
        origin: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        """``const`` declaration."""
        out: dict[str, Any] = {"d": "const", "name": name}
        if ty is not None:
            out["type"] = ty
        out["expr"] = expr
        return self._finish(out, exported=exported, annotations=annotations, origin=origin)

    def func_decl(
        self,
        name: str,
        params: Sequence[dict[str, Any]],
        body: dict[str, Any],
        *,
        ret: dict[str, Any] | None = None,
        exported: bool = False,
        annotations: Sequence[dict[str, Any]] = (),
        origin: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        """``func`` declaration."""
        out: dict[str, Any] = {"d": "func", "name": name, "params": list(params)}
        if ret is not None:
            out["ret"] = ret
        out["body"] = body
        return self._finish(out, exported=exported, annotations=annotations, origin=origin)

    def output(
        self,
        name: str,
        ty: dict[str, Any],
        expr: dict[str, Any],
        *,
        exported: bool = False,
        annotations: Sequence[dict[str, Any]] = (),
        origin: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        """``output`` root declaration."""
        return self._finish(
            {"d": "output", "name": name, "type": ty, "expr": expr},
            exported=exported,
            annotations=annotations,
            origin=origin,
        )

    def input(
        self,
        name: str,
        ty: dict[str, Any],
        *,
        fallback: dict[str, Any] | None = None,
        exported: bool = False,
        annotations: Sequence[dict[str, Any]] = (),
        origin: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        """``input`` root declaration."""
        out: dict[str, Any] = {"d": "input", "name": name, "type": ty}
        if fallback is not None:
            out["fallback"] = fallback
        return self._finish(out, exported=exported, annotations=annotations, origin=origin)

    def diagnostic(
        self,
        name: str,
        params: Sequence[dict[str, Any]],
        severity: str,
        template: Sequence[str | dict[str, Any]],
        *,
        exported: bool = False,
        annotations: Sequence[dict[str, Any]] = (),
        origin: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        """``diagnostic`` template declaration."""
        return self._finish(
            {
                "d": "diagnostic",
                "name": name,
                "params": list(params),
                "severity": severity,
                "template": e.t_parts(template),
            },
            exported=exported,
            annotations=annotations,
            origin=origin,
        )

    def dimension(
        self,
        name: str,
        terms: Sequence[dict[str, Any]] | None = None,
        *,
        exported: bool = False,
        annotations: Sequence[dict[str, Any]] = (),
        origin: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        """``dimension`` declaration."""
        out: dict[str, Any] = {"d": "dimension", "name": name}
        if terms is not None:
            out["terms"] = list(terms)
        return self._finish(out, exported=exported, annotations=annotations, origin=origin)

    def unit(
        self,
        name: str,
        *,
        dim: str | None = None,
        factor: dict[str, Any] | None = None,
        base: str | None = None,
        exported: bool = False,
        annotations: Sequence[dict[str, Any]] = (),
        origin: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        """``unit`` declaration."""
        out: dict[str, Any] = {"d": "unit", "name": name}
        if dim is not None:
            out["dim"] = dim
        if factor is not None:
            out["factor"] = factor
        if base is not None:
            out["base"] = base
        return self._finish(out, exported=exported, annotations=annotations, origin=origin)

    def import_(
        self,
        from_id: str,
        *,
        names: Sequence[dict[str, Any]] | None = None,
        ns: str | None = None,
        annotations: Sequence[dict[str, Any]] = (),
        origin: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        """``import`` declaration."""
        out: dict[str, Any] = {"d": "import", "from": from_id}
        if names is not None:
            out["names"] = list(names)
        if ns is not None:
            out["ns"] = ns
        return self._finish(out, annotations=annotations, origin=origin)

    def re_export(
        self,
        from_id: str,
        names: Sequence[dict[str, Any]],
        *,
        annotations: Sequence[dict[str, Any]] = (),
        origin: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        """``export ... from`` declaration."""
        return self._finish(
            {"d": "re_export", "from": from_id, "names": list(names)},
            annotations=annotations,
            origin=origin,
        )


t = _TypeBuilders()
e = _ExprBuilders()
m = _MemberBuilders()
d = _DeclBuilders()


class ModelBuilder:
    """Imperative builder for assembling one ``IrModule`` without `.decl` parsing."""

    def __init__(self, module_id: str = "<model>", *, origin: dict[str, Any] | None = None) -> None:
        self.module_id = module_id
        self.origin = origin
        self.declarations: list[dict[str, Any]] = []

    def push(self, decl: dict[str, Any]) -> ModelBuilder:
        """Append a prebuilt ``IrDecl``."""
        self.declarations.append(decl)
        return self

    def required(self, name: str, ty: dict[str, Any], **kw: Any) -> dict[str, Any]:
        """Shorthand forwarding to ``m.required``."""
        return m.required(name, ty, **kw)

    def optional(self, name: str, ty: dict[str, Any], **kw: Any) -> dict[str, Any]:
        """Shorthand forwarding to ``m.optional``."""
        return m.optional(name, ty, **kw)

    def defaulted(
        self, name: str, ty: dict[str, Any], expr: dict[str, Any], **kw: Any
    ) -> dict[str, Any]:
        """Shorthand forwarding to ``m.defaulted``."""
        return m.defaulted(name, ty, expr, **kw)

    def derived(
        self, name: str, expr: dict[str, Any], ty: dict[str, Any] | None = None, **kw: Any
    ) -> dict[str, Any]:
        """Shorthand forwarding to ``m.derived``."""
        return m.derived(name, expr, ty, **kw)

    def hidden(
        self, name: str, expr: dict[str, Any], ty: dict[str, Any] | None = None, **kw: Any
    ) -> dict[str, Any]:
        """Shorthand forwarding to ``m.hidden``."""
        return m.hidden(name, expr, ty, **kw)

    def context(self, variable: str, ty: dict[str, Any], **kw: Any) -> dict[str, Any]:
        """Shorthand forwarding to ``m.context``."""
        return m.context(variable, ty, **kw)

    def assert_(
        self, name: str, cond: dict[str, Any], tail: dict[str, Any] | None = None, **kw: Any
    ) -> dict[str, Any]:
        """Shorthand forwarding to ``m.assert_``."""
        return m.assert_(name, cond, tail, **kw)

    def when(
        self, cond: dict[str, Any], body: Sequence[dict[str, Any]], **kw: Any
    ) -> dict[str, Any]:
        """Shorthand forwarding to ``m.when``."""
        return m.when(cond, body, **kw)

    def type(self, name: str, ty: dict[str, Any], **kw: Any) -> ModelBuilder:
        """Append a ``type`` declaration."""
        self.declarations.append(d.type_decl(name, ty, **kw))
        return self

    def const(self, name: str, expr: dict[str, Any], **kw: Any) -> ModelBuilder:
        """Append a ``const`` declaration."""
        self.declarations.append(d.const_decl(name, expr, **kw))
        return self

    def func(
        self, name: str, params: Sequence[dict[str, Any]], body: dict[str, Any], **kw: Any
    ) -> ModelBuilder:
        """Append a ``func`` declaration."""
        self.declarations.append(d.func_decl(name, params, body, **kw))
        return self

    def output(
        self, name: str, ty: dict[str, Any], expr: dict[str, Any], **kw: Any
    ) -> ModelBuilder:
        """Append an ``output`` declaration."""
        self.declarations.append(d.output(name, ty, expr, **kw))
        return self

    def input(self, name: str, ty: dict[str, Any], **kw: Any) -> ModelBuilder:
        """Append an ``input`` declaration."""
        self.declarations.append(d.input(name, ty, **kw))
        return self

    def diagnostic(
        self,
        name: str,
        params: Sequence[dict[str, Any]],
        severity: str,
        template: Sequence[str | dict[str, Any]],
        **kw: Any,
    ) -> ModelBuilder:
        """Append a ``diagnostic`` template declaration."""
        self.declarations.append(d.diagnostic(name, params, severity, template, **kw))
        return self

    def dimension(
        self, name: str, terms: Sequence[dict[str, Any]] | None = None, **kw: Any
    ) -> ModelBuilder:
        """Append a ``dimension`` declaration."""
        self.declarations.append(d.dimension(name, terms, **kw))
        return self

    def unit(self, name: str, **kw: Any) -> ModelBuilder:
        """Append a ``unit`` declaration."""
        self.declarations.append(d.unit(name, **kw))
        return self

    def import_(self, from_id: str, **kw: Any) -> ModelBuilder:
        """Append an ``import`` declaration."""
        self.declarations.append(d.import_(from_id, **kw))
        return self

    def re_export(self, from_id: str, names: Sequence[dict[str, Any]], **kw: Any) -> ModelBuilder:
        """Append a ``re_export`` declaration."""
        self.declarations.append(d.re_export(from_id, names, **kw))
        return self

    def build_module(self) -> dict[str, Any]:
        """Produce the finished ``IrModule`` dictionary."""
        out: dict[str, Any] = {"id": self.module_id, "declarations": list(self.declarations)}
        if self.origin is not None:
            out["origin"] = self.origin
        return out


def define_model(
    module_id: str = "<model>",
    build: Callable[[ModelBuilder], None] | None = None,
    *,
    origin: dict[str, Any] | None = None,
    extensions: Sequence[str] = (),
) -> dict[str, Any]:
    """Build a single-module ``IrEnvelope`` programmatically via ``ModelBuilder``."""
    builder = ModelBuilder(module_id, origin=origin)
    if build is not None:
        build(builder)
    return {
        "ir_version": IR_VERSION,
        "entry": module_id,
        "modules": [builder.build_module()],
        "extensions": list(extensions),
    }


def define_universe(
    entry: str,
    modules: Sequence[dict[str, Any]],
    *,
    extensions: Sequence[str] = (),
) -> dict[str, Any]:
    """Compose multiple ``IrModule`` dictionaries into a multi-module ``IrEnvelope``."""
    return {
        "ir_version": IR_VERSION,
        "entry": entry,
        "modules": list(modules),
        "extensions": list(extensions),
    }


# ---------------- structural model summary ----------------


def _type_name_summary(ty: dict[str, Any]) -> str:
    k = ty["k"]
    if k == "named":
        args = ty.get("args") or []
        return (
            f"{ty['name']}<{','.join(_type_name_summary(a) for a in args)}>"
            if args
            else str(ty["name"])
        )
    if k == "array":
        return f"{_type_name_summary(ty['elem'])}[]"
    if k == "map":
        return f"{{[{_type_name_summary(ty['key'])}]:{_type_name_summary(ty['val'])}}}"
    if k == "prim":
        return str(ty["name"])
    if k in ("union", "isect"):
        sep = "|" if k == "union" else "&"
        return sep.join(_type_name_summary(a) for a in ty["arms"])
    return str(k)


def _collect_refs_in_type(ty: dict[str, Any], out: list[str]) -> None:
    k = ty["k"]
    if k == "named":
        args = ty.get("args") or []
        if ty["name"] == "ref" and args:
            out.append(_type_name_summary(args[0]))
        for a in args:
            _collect_refs_in_type(a, out)
        if ty.get("ext") is not None:
            _collect_refs_in_type(ty["ext"], out)
    elif k == "array":
        _collect_refs_in_type(ty["elem"], out)
    elif k == "map":
        _collect_refs_in_type(ty["key"], out)
        _collect_refs_in_type(ty["val"], out)
    elif k in ("union", "isect"):
        for a in ty["arms"]:
            _collect_refs_in_type(a, out)
    elif k == "func":
        for p in ty["params"]:
            _collect_refs_in_type(p, out)
        _collect_refs_in_type(ty["ret"], out)
    elif k == "record":
        for mem in ty["members"]:
            if mem.get("type") is not None:
                _collect_refs_in_type(mem["type"], out)


def _collect_referrers_in_expr(expr: dict[str, Any], out: list[tuple[str, str]]) -> None:
    k = expr["e"]
    if k == "referrers":
        out.append((str(expr["type"]), str(expr["member"])))
    elif k == "template":
        for p in expr["parts"]:
            if p["k"] == "expr":
                _collect_referrers_in_expr(p["expr"], out)
    elif k == "obj":
        for en in expr["entries"]:
            _collect_referrers_in_expr(en["expr"] if en["kind"] == "spread" else en["val"], out)
    elif k == "arr":
        for it in expr["items"]:
            _collect_referrers_in_expr(it["expr"], out)
    elif k == "comp":
        _collect_referrers_in_expr(expr["head"], out)
        for c in expr["clauses"]:
            _collect_referrers_in_expr(c["iter"], out)
            for flt in c["filters"]:
                _collect_referrers_in_expr(flt, out)
    elif k == "mapcomp":
        _collect_referrers_in_expr(expr["key"], out)
        _collect_referrers_in_expr(expr["val"], out)
        for c in expr["clauses"]:
            _collect_referrers_in_expr(c["iter"], out)
            for flt in c["filters"]:
                _collect_referrers_in_expr(flt, out)
    elif k == "bin":
        _collect_referrers_in_expr(expr["l"], out)
        _collect_referrers_in_expr(expr["r"], out)
    elif k in ("un", "member"):
        _collect_referrers_in_expr(expr["x"], out)
    elif k == "if":
        _collect_referrers_in_expr(expr["c"], out)
        _collect_referrers_in_expr(expr["t"], out)
        _collect_referrers_in_expr(expr["f"], out)
    elif k == "lambda":
        _collect_referrers_in_expr(expr["body"], out)
    elif k == "call":
        _collect_referrers_in_expr(expr["fn"], out)
        for a in expr["args"]:
            _collect_referrers_in_expr(a, out)
    elif k == "index":
        _collect_referrers_in_expr(expr["x"], out)
        _collect_referrers_in_expr(expr["i"], out)
    elif k == "with":
        _collect_referrers_in_expr(expr["base"], out)
        _collect_referrers_in_expr(expr["patch"], out)
    elif k == "match":
        _collect_referrers_in_expr(expr["subject"], out)
        for arm in expr["arms"]:
            _collect_referrers_in_expr(arm["body"], out)


def _tail_severity(tail: dict[str, Any] | None, diag_sev: dict[str, str]) -> str:
    if tail is None:
        return "error"
    if tail["t"] == "inline":
        return str(tail["severity"])
    return diag_sev.get(tail["name"], "error")


def _summarize_record(
    members_list: Sequence[dict[str, Any]],
    diag_sev: dict[str, str],
    members_out: list[dict[str, Any]],
    refs_out: list[dict[str, Any]],
    referrers_out: list[dict[str, Any]],
    constraints_out: list[dict[str, Any]],
) -> None:
    for mem in members_list:
        mk = mem["m"]
        if mk in ("required", "optional"):
            members_out.append({"name": mem["name"], "kind": mk, "has_type": True})
            targets: list[str] = []
            _collect_refs_in_type(mem["type"], targets)
            for tgt in targets:
                refs_out.append({"member": mem["name"], "target": tgt})
        elif mk == "defaulted":
            members_out.append({"name": mem["name"], "kind": "defaulted", "has_type": True})
            targets = []
            _collect_refs_in_type(mem["type"], targets)
            for tgt in targets:
                refs_out.append({"member": mem["name"], "target": tgt})
            rq: list[tuple[str, str]] = []
            _collect_referrers_in_expr(mem["expr"], rq)
            for st, sm in rq:
                referrers_out.append(
                    {"in_member": mem["name"], "source_type": st, "source_member": sm}
                )
        elif mk in ("derived", "hidden"):
            has_ty = mem.get("type") is not None
            members_out.append({"name": mem["name"], "kind": mk, "has_type": has_ty})
            if has_ty:
                targets = []
                _collect_refs_in_type(mem["type"], targets)
                for tgt in targets:
                    refs_out.append({"member": mem["name"], "target": tgt})
            rq = []
            _collect_referrers_in_expr(mem["expr"], rq)
            for st, sm in rq:
                referrers_out.append(
                    {"in_member": mem["name"], "source_type": st, "source_member": sm}
                )
        elif mk == "assert":
            constraints_out.append(
                {"name": mem["name"], "severity": _tail_severity(mem.get("tail"), diag_sev)}
            )
        elif mk == "when":
            _summarize_record(
                mem["body"], diag_sev, members_out, refs_out, referrers_out, constraints_out
            )


def _build_summary(envelope: dict[str, Any], portable: bool) -> dict[str, Any]:
    diag_sev: dict[str, str] = {}
    for mod in envelope["modules"]:
        for decl in mod["declarations"]:
            if decl["d"] == "diagnostic":
                diag_sev[decl["name"]] = decl["severity"]

    mod_summaries: list[dict[str, Any]] = []
    for mod in envelope["modules"]:
        types: list[dict[str, Any]] = []
        inputs: list[dict[str, Any]] = []
        outputs: list[dict[str, Any]] = []
        diagnostics: list[dict[str, Any]] = []
        for decl in mod["declarations"]:
            dk = decl["d"]
            if dk == "type":
                members: list[dict[str, Any]] = []
                refs: list[dict[str, Any]] = []
                referrers: list[dict[str, Any]] = []
                constraints: list[dict[str, Any]] = []
                ty = decl["type"]
                rec: dict[str, Any] | None = None
                if ty["k"] == "record":
                    rec = ty
                elif (
                    ty["k"] == "named" and ty.get("ext") is not None and ty["ext"]["k"] == "record"
                ):
                    rec = ty["ext"]
                if rec is not None:
                    _summarize_record(
                        rec["members"], diag_sev, members, refs, referrers, constraints
                    )
                if decl.get("tail") is not None:
                    constraints.append(
                        {"name": decl["name"], "severity": _tail_severity(decl["tail"], diag_sev)}
                    )
                types.append(
                    {
                        "name": decl["name"],
                        "exported": bool(decl.get("exported")),
                        "params": [p["name"] for p in decl.get("params") or []],
                        "kind": str(ty["k"]),
                        "open": bool(rec["open"]) if rec is not None else False,
                        "members": members,
                        "refs": refs,
                        "referrers": referrers,
                        "constraints": constraints,
                    }
                )
            elif dk == "input":
                inputs.append(
                    {
                        "name": decl["name"],
                        "exported": bool(decl.get("exported")),
                        "has_fallback": decl.get("fallback") is not None,
                    }
                )
            elif dk == "output":
                outputs.append({"name": decl["name"], "exported": bool(decl.get("exported"))})
            elif dk == "diagnostic":
                diagnostics.append(
                    {
                        "name": decl["name"],
                        "severity": decl["severity"],
                        "exported": bool(decl.get("exported")),
                    }
                )
        mod_summaries.append(
            {
                "id": mod["id"],
                "types": types,
                "inputs": inputs,
                "outputs": outputs,
                "diagnostics": diagnostics,
            }
        )
    return {
        "ir_version": envelope["ir_version"],
        "entry": envelope["entry"],
        "portable": portable,
        "modules": mod_summaries,
    }


# ---------------- CompiledModel & compile_model ----------------


class CompiledModel:
    """Compiled, static-checked Decl universe ready for validation, evaluation, and inspection."""

    def __init__(
        self,
        entry_id: str,
        entry_file: str,
        units_meta: list[dict[str, Any]],
        compile_diags: list[dict[str, Any]],
        summary: dict[str, Any],
        portable: bool,
    ) -> None:
        self._entry_id = entry_id
        self._entry_file = entry_file
        self._units_meta = units_meta
        self._compile_diags = compile_diags
        self._summary = summary
        self._portable = portable

    def check(self) -> list[dict[str, Any]]:
        """Return static diagnostics produced during linking and semantic checking."""
        return list(self._compile_diags)

    def inspect(self) -> dict[str, Any]:
        """Return the deterministic structural summary of the compiled model."""
        return self._summary

    def _bind_inputs(
        self,
        modules: list[Any],
        inputs: Mapping[str, dict[str, Any]] | None,
    ) -> tuple[list[dict[str, Any]], dict[str, Any] | None]:
        binds: list[dict[str, Any]] = []
        for name, src in (inputs or {}).items():
            mod = next((item for item in modules if name in item.env.inputs), None)
            if mod is None:
                return [], make_core_diagnostic(
                    self._entry_file,
                    "error",
                    f"no input named {name}",
                    name,
                    code="E5002",
                )
            try:
                if not isinstance(src, Mapping):
                    raise TypeError("CoreInput must be a mapping")
                kind = src.get("kind")
                if kind == "json":
                    raw = parse_json_lossless(str(src["text"]))
                elif kind == "value":
                    raw = _core_value_to_raw(src["value"])
                else:
                    raise ValueError(f"unknown CoreInput kind: {kind!r}")
            except Exception as err:
                return [], make_core_diagnostic(
                    self._entry_file,
                    "error",
                    f"bound document cannot be parsed: {err}",
                    name,
                    code="E6004",
                )
            binds.append({"module": mod, "input": name, "raw": raw})
        return binds, None

    def _run_with_inputs(
        self, inputs: Mapping[str, dict[str, Any]] | None
    ) -> tuple[Any, Any, list[dict[str, Any]]]:
        linked = link_modules([u["unit"] for u in self._units_meta], self._entry_id)
        entry = linked.get("entry")
        if entry is None:
            return None, None, list(self._compile_diags)
        binds, bind_err = self._bind_inputs(linked["modules"], inputs)
        if bind_err is not None:
            return None, None, [*self._compile_diags, bind_err]
        ran = run_universe(linked["modules"], entry, binds)
        runtime_diags = [diag_to_core_diagnostic(self._entry_file, diag) for diag in ran["diags"]]
        return entry, ran["eng"], [*self._compile_diags, *runtime_diags]

    def validate(self, inputs: Mapping[str, dict[str, Any]] | None = None) -> dict[str, Any]:
        """Validate bound inputs (or fallbacks) and return compile/runtime diagnostics."""
        _entry, _eng, diagnostics = self._run_with_inputs(inputs)
        return {
            "ok": not any(diag["severity"] == "error" for diag in diagnostics),
            "diagnostics": diagnostics,
            "portable": self._portable,
        }

    def evaluate(
        self,
        *,
        inputs: Mapping[str, dict[str, Any]] | None = None,
        outputs: Sequence[str] | None = None,
    ) -> dict[str, Any]:
        """Evaluate requested or exported entry outputs into JSON strings and ``CoreValue``s."""
        entry, eng, diagnostics = self._run_with_inputs(inputs)
        if entry is None or eng is None or any(diag["severity"] == "error" for diag in diagnostics):
            return {
                "ok": False,
                "outputs_json": {},
                "outputs_value": {},
                "diagnostics": diagnostics,
                "portable": self._portable,
            }
        names = (
            list(outputs)
            if outputs is not None
            else [o["name"] for o in entry.env.outputs if o.get("exported")]
        )
        outputs_json: dict[str, str] = {}
        outputs_value: dict[str, dict[str, Any]] = {}
        for name in names:
            if name not in entry.env.roots:
                return {
                    "ok": False,
                    "outputs_json": {},
                    "outputs_value": {},
                    "diagnostics": [
                        *diagnostics,
                        make_core_diagnostic(
                            self._entry_file,
                            "error",
                            f"no root named {name}",
                            name,
                            code="E5002",
                        ),
                    ],
                    "portable": self._portable,
                }
            json_text = eng.serialize(entry.env.roots[name], name)
            outputs_json[name] = json_text
            outputs_value[name] = json_to_core_value(json_text)
        return {
            "ok": True,
            "outputs_json": outputs_json,
            "outputs_value": outputs_value,
            "diagnostics": diagnostics,
            "portable": self._portable,
        }


def compile_model(
    envelope: dict[str, Any], *, allow_extensions: Sequence[str] = ()
) -> dict[str, Any]:
    """Compile and statically validate an ``IrEnvelope`` without filesystem I/O or ``E4052``."""
    mods = envelope.get("modules") if isinstance(envelope, Mapping) else None
    entry_id = envelope.get("entry") if isinstance(envelope, Mapping) else None
    entry_mod = (
        next(
            (item for item in mods if isinstance(item, Mapping) and item.get("id") == entry_id),
            None,
        )
        if isinstance(mods, list)
        else None
    )
    entry_origin = entry_mod.get("origin") if isinstance(entry_mod, Mapping) else None
    raw_src = entry_origin.get("source") if isinstance(entry_origin, Mapping) else None
    entry_file = (
        raw_src
        if isinstance(raw_src, str) and raw_src
        else (entry_id if isinstance(entry_id, str) and entry_id else "<ir>")
    )
    structural = validate_ir_envelope(envelope, entry_file)
    raw_exts = envelope.get("extensions") if isinstance(envelope, Mapping) else None
    portable = isinstance(raw_exts, list) and len(raw_exts) == 0
    if structural:
        return {"ok": False, "model": None, "diagnostics": structural, "portable": portable}

    allowed = set(allow_extensions)
    disallowed = [ext for ext in envelope["extensions"] if ext not in allowed]
    if disallowed:
        return {
            "ok": False,
            "model": None,
            "diagnostics": [
                make_core_diagnostic(
                    entry_file,
                    "error",
                    f'non-portable extension "{ext}" is not permitted in portable compilation mode',
                    "$.extensions",
                    code="E1003",
                )
                for ext in disallowed
            ],
            "portable": False,
        }

    units_meta: list[dict[str, Any]] = []
    for mod in envelope["modules"]:
        decls = ir_to_decls(mod)
        decl_sources: dict[int, str] = {}
        for raw_decl, ast_decl in zip(mod["declarations"], decls, strict=True):
            orig_src = (raw_decl.get("origin") or {}).get("source")
            if orig_src and ast_decl.get("loc") is not None:
                decl_sources[id(ast_decl["loc"])] = orig_src
        mod_orig = mod.get("origin")
        units_meta.append(
            {
                "id": mod["id"],
                "default_source": mod_orig["source"]
                if isinstance(mod_orig, Mapping)
                else mod["id"],
                "decl_sources": decl_sources,
                "unit": {"id": mod["id"], "decls": decls},
            }
        )
    meta_by_id = {u["id"]: u for u in units_meta}

    linked = link_modules([u["unit"] for u in units_meta], envelope["entry"])

    def tag_meta_diag(meta: dict[str, Any] | None, diag: dict[str, Any]) -> dict[str, Any]:
        loc = diag.get("loc")
        file = (
            meta["decl_sources"].get(id(loc)) if meta is not None and loc is not None else None
        ) or (meta["default_source"] if meta is not None else entry_file)
        return diag_to_core_diagnostic(file, diag)

    entry_meta = meta_by_id.get(envelope["entry"])
    diagnostics = [tag_meta_diag(entry_meta, diag) for diag in sort_diags(linked["diags"])]
    for linked_mod in linked["modules"]:
        meta = meta_by_id.get(linked_mod.path)
        for diag in check_semantic_module(linked_mod.decls, linked_mod.env):
            diagnostics.append(tag_meta_diag(meta, diag))

    if any(diag["severity"] == "error" for diag in diagnostics) or linked.get("entry") is None:
        return {"ok": False, "model": None, "diagnostics": diagnostics, "portable": portable}

    summary = _build_summary(envelope, portable)
    model = CompiledModel(
        envelope["entry"],
        entry_file,
        units_meta,
        diagnostics,
        summary,
        portable,
    )
    return {"ok": True, "model": model, "diagnostics": diagnostics, "portable": portable}
