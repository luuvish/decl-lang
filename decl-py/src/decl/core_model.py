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
from .qengine.programs import Programs
from .semantics import (
    ABSENT,
    ArrV,
    JObj,
    MapV,
    RecInst,
    Ref,
    is_bool,
    is_float,
    is_int,
    is_str,
    json_str,
    parse_path,
    path_str,
    seg_text,
    sort_diags,
)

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


# ---------------- dependency graphs, runtime traces & path normalization ----------------

_HIGHER_ORDER_ARRAY_METHODS = frozenset(
    {
        "map",
        "flatMap",
        "filter",
        "all",
        "any",
        "sortBy",
        "countBy",
        "uniqueBy",
        "partition",
        "find",
        "first",
        "fold",
        "reduce",
    }
)


def normalize_trace_path(raw_path: str, strip_root: str | None = None) -> str:
    """Normalize an engine or diagnostic path string, optionally stripping a synthetic root."""
    if not raw_path:
        return ""
    try:
        segs = parse_path(raw_path, "$")
        if strip_root and segs and seg_text(segs[0]) == strip_root:
            return path_str(["$", *segs[1:]])
        return path_str(segs)
    except Exception:
        return raw_path


def normalize_path_segments(raw_path: str, strip_root: str | None = None) -> list[str | int]:
    """Extract normalized path segments from a raw Decl path string."""
    if not raw_path:
        return []
    try:
        segs = parse_path(raw_path, "$")
        tail = (
            segs[1:]
            if ((strip_root and segs and seg_text(segs[0]) == strip_root) or raw_path[:1] == "$")
            else segs
        )
        return [seg_text(s) for s in tail]
    except Exception:
        return [raw_path]


def core_diag_to_schema_issue(
    diag: Mapping[str, Any], strip_root: str | None = None
) -> dict[str, Any]:
    """Convert a ``CoreDiagnostic`` into a normalized Stage 2 ``SchemaIssue`` dict."""
    raw_path = str(diag.get("path", ""))
    decl_path = normalize_trace_path(raw_path, strip_root)
    issue: dict[str, Any] = {}
    if diag.get("code") is not None:
        issue["code"] = diag["code"]
    if diag.get("id") is not None:
        issue["id"] = diag["id"]
    issue["severity"] = diag["severity"]
    issue["message"] = diag["message"]
    issue["path"] = normalize_path_segments(raw_path, strip_root)
    issue["decl_path"] = decl_path
    return issue


def _elem_shape_of(shape: dict[str, Any]) -> dict[str, Any]:
    k = shape["k"]
    if k == "arr":
        return dict(shape["elem"])
    if k == "map":
        return dict(shape["val"])
    if k == "ref":
        return _elem_shape_of(shape["target"])
    if k == "union":
        arms = [_elem_shape_of(a) for a in shape["arms"]]
        concrete = [s for s in arms if s["k"] != "unknown"]
        if len(concrete) == 1:
            return concrete[0]
        if len(concrete) > 1:
            return {"k": "union", "arms": concrete}
        return {"k": "unknown"}
    return {"k": "unknown"}


def _arr_elem_shape(shape: dict[str, Any]) -> dict[str, Any]:
    k = shape["k"]
    if k == "arr":
        return dict(shape["elem"])
    if k == "map":
        return dict(shape["val"])
    if k == "ref":
        return _arr_elem_shape(shape["target"])
    if k == "union":
        arms = [_arr_elem_shape(a) for a in shape["arms"]]
        concrete = [s for s in arms if s["k"] != "unknown"]
        if len(concrete) == 1:
            return concrete[0]
        if len(concrete) > 1:
            return {"k": "union", "arms": concrete}
        return {"k": "unknown"}
    return {"k": "unknown"}


def _compute_transitive_map(
    keys: Sequence[str], direct: Mapping[str, Sequence[str]]
) -> dict[str, list[str]]:
    out: dict[str, list[str]] = {}
    for start in keys:
        visited: set[str] = set()
        stack = list(direct.get(start, ()))
        while stack:
            cur = stack.pop()
            if cur == start or cur in visited:
                continue
            visited.add(cur)
            for nxt in direct.get(cur, ()):
                if nxt not in visited:
                    stack.append(nxt)
        out[start] = sorted(visited)
    return out


def _std_call_path(fn: Mapping[str, Any]) -> list[str] | None:
    if fn.get("e") == "name" and fn.get("name") == "std":
        return ["std"]
    if fn.get("e") == "member" and not fn.get("safe"):
        base = _std_call_path(fn["x"])
        if base is not None:
            return [*base, str(fn["name"])]
    return None


def _strip_root_parts(
    strip_root: Mapping[str, str] | None,
) -> tuple[str | None, str | None]:
    if strip_root is None:
        return None, None
    type_name = strip_root.get("type_name") or strip_root.get("typeName")
    input_name = strip_root.get("input_name") or strip_root.get("inputName")
    return (
        type_name if isinstance(type_name, str) and type_name else None,
        input_name if isinstance(input_name, str) and input_name else None,
    )


def build_static_dependency_graph(
    envelope: Mapping[str, Any],
    linked_modules: Sequence[Any],
    strip_root: Mapping[str, str] | None = None,
) -> dict[str, Any]:
    """Compute the compile-time bidirectional dependency graph for an ``IrEnvelope``."""
    strip_type, strip_input = _strip_root_parts(strip_root)
    nodes_map: dict[str, dict[str, Any]] = {}
    edge_map: dict[tuple[str, str, str], dict[str, str]] = {}

    def add_node(node: dict[str, Any]) -> None:
        nid = str(node["id"])
        if nid not in nodes_map:
            nodes_map[nid] = node

    def add_edge(from_id: str, to_id: str, via: str) -> None:
        if not from_id or not to_id or from_id == to_id:
            return
        key = (from_id, to_id, via)
        if key not in edge_map:
            edge_map[key] = {"from": from_id, "to": to_id, "via": via}

    mod_env_by_id = {lm.path: lm for lm in linked_modules}

    diag_sev: dict[str, str] = {}
    dim_decls: dict[str, str] = {}
    unit_decls: dict[str, str] = {}
    type_decls_global: dict[str, tuple[Mapping[str, Any], Mapping[str, Any]]] = {}
    func_decls_global: dict[str, Mapping[str, Any]] = {}
    const_decls_global: dict[str, Mapping[str, Any]] = {}
    diag_decls_global: dict[str, Mapping[str, Any]] = {}
    single_roots: list[str] = []

    def rename_type(name: str) -> str:
        return "$root" if strip_type and name == strip_type else name

    def type_node_id(name: str) -> str:
        return f"type:{rename_type(name)}"

    for mod in envelope["modules"]:
        mod_id = str(mod["id"])
        for decl in mod["declarations"]:
            dk = decl["d"]
            if dk == "diagnostic":
                diag_sev[decl["name"]] = decl["severity"]
                diag_decls_global[decl["name"]] = decl
                add_node(
                    {
                        "id": f"diagnostic:{decl['name']}",
                        "module": mod_id,
                        "kind": "diagnostic",
                        "severity": decl["severity"],
                    }
                )
            elif dk == "dimension":
                dim_decls[decl["name"]] = mod_id
                add_node({"id": f"dimension:{decl['name']}", "module": mod_id, "kind": "dimension"})
            elif dk == "unit":
                unit_decls[decl["name"]] = mod_id
                add_node({"id": f"unit:{decl['name']}", "module": mod_id, "kind": "unit"})
            elif dk == "const":
                const_decls_global[decl["name"]] = decl
                add_node({"id": f"const:{decl['name']}", "module": mod_id, "kind": "const"})
            elif dk == "func":
                func_decls_global[decl["name"]] = decl
                add_node({"id": f"func:{decl['name']}", "module": mod_id, "kind": "func"})
            elif dk == "input":
                if not strip_input or decl["name"] != strip_input:
                    nid = f"input:{decl['name']}"
                    add_node({"id": nid, "module": mod_id, "kind": "input"})
                    single_roots.append(nid)
            elif dk == "output":
                nid = f"output:{decl['name']}"
                add_node({"id": nid, "module": mod_id, "kind": "output"})
                single_roots.append(nid)
            elif dk == "type":
                type_decls_global[decl["name"]] = (mod, decl)
                add_node({"id": type_node_id(decl["name"]), "module": mod_id, "kind": "type"})

    def get_record_members_of_type(
        ty: Mapping[str, Any], visited: set[str] | None = None
    ) -> dict[str, Mapping[str, Any]]:
        vis = visited if visited is not None else set()
        out: dict[str, Mapping[str, Any]] = {}

        def collect_list(items: Sequence[Mapping[str, Any]]) -> None:
            for mem in items:
                mk = mem["m"]
                if mk in ("required", "optional", "defaulted", "derived", "hidden"):
                    out[mem["name"]] = mem
                elif mk == "when":
                    collect_list(mem["body"])

        tk = ty["k"]
        if tk == "record":
            collect_list(ty["members"])
        elif tk == "named":
            ext = ty.get("ext")
            if isinstance(ext, Mapping) and ext.get("k") == "record":
                base = type_decls_global.get(ty["name"]) if ty["name"] not in vis else None
                if base is not None:
                    vis.add(ty["name"])
                    out.update(get_record_members_of_type(base[1]["type"], vis))
                collect_list(ext["members"])
            elif ty["name"] not in vis:
                base = type_decls_global.get(ty["name"])
                if base is not None:
                    vis.add(ty["name"])
                    return get_record_members_of_type(base[1]["type"], vis)
        return out

    def shape_of_type(
        ty: Mapping[str, Any] | None, params: frozenset[str] = frozenset()
    ) -> dict[str, Any]:
        if ty is None:
            return {"k": "unknown"}
        tk = ty["k"]
        if tk == "named":
            tname = ty["name"]
            if tname in params:
                return {"k": "unknown"}
            args = ty.get("args", ())
            if tname == "ref" and len(args) == 1:
                return {"k": "ref", "target": shape_of_type(args[0], params)}
            if tname == "quantity":
                return {"k": "unknown"}
            ext = ty.get("ext")
            if isinstance(ext, Mapping) and ext.get("k") == "record":
                return {"k": "rec", "name": tname}
            td_pair = type_decls_global.get(tname)
            if td_pair is None:
                return {"k": "unknown"}
            td = td_pair[1]
            td_ty = td["type"]
            if td_ty["k"] == "record" or (td_ty["k"] == "named" and td_ty.get("ext") is not None):
                return {"k": "rec", "name": tname}
            next_params = set(params)
            for p in td.get("params") or ():
                next_params.add(p["name"])
            return shape_of_type(td_ty, frozenset(next_params))
        if tk == "array":
            return {"k": "arr", "elem": shape_of_type(ty["elem"], params)}
        if tk == "map":
            return {"k": "map", "val": shape_of_type(ty["val"], params)}
        if tk == "union":
            arms = [
                s for s in (shape_of_type(a, params) for a in ty["arms"]) if s["k"] != "unknown"
            ]
            if len(arms) == 1:
                return arms[0]
            if len(arms) > 1:
                return {"k": "union", "arms": arms}
            return {"k": "unknown"}
        if tk == "isect":
            for a in ty["arms"]:
                s = shape_of_type(a, params)
                if s["k"] != "unknown":
                    return s
            return {"k": "unknown"}
        return {"k": "unknown"}

    rec_member_decls: dict[str, dict[str, Mapping[str, Any]]] = {}
    parent_recs: dict[str, set[str]] = {}
    for tname, (_, decl) in type_decls_global.items():
        members_map = get_record_members_of_type(decl["type"])
        dty = decl["type"]
        if (
            members_map
            or dty["k"] == "record"
            or (
                dty["k"] == "named"
                and isinstance(dty.get("ext"), Mapping)
                and dty["ext"].get("k") == "record"
            )
        ):
            rec_member_decls[tname] = members_map
            for mem in members_map.values():
                if mem.get("type") is not None:
                    s = shape_of_type(mem["type"])

                    def register_parent(sh: Mapping[str, Any], owner: str = tname) -> None:
                        sk = sh["k"]
                        if sk == "rec":
                            parent_recs.setdefault(sh["name"], set()).add(owner)
                        elif sk == "arr":
                            register_parent(sh["elem"], owner)
                        elif sk == "map":
                            register_parent(sh["val"], owner)
                        elif sk == "union":
                            for arm in sh["arms"]:
                                register_parent(arm, owner)

                    register_parent(s)

    def member_owner_type(rec_name: str, member_name: str) -> str:
        td_pair = type_decls_global.get(rec_name)
        if td_pair is None:
            return rename_type(rec_name)
        td = td_pair[1]

        def has_own(items: Sequence[Mapping[str, Any]]) -> bool:
            for mem in items:
                if mem["m"] == "when":
                    if has_own(mem["body"]):
                        return True
                elif mem.get("name") == member_name:
                    return True
            return False

        dty = td["type"]
        if dty["k"] == "record":
            own_list: Sequence[Mapping[str, Any]] = dty["members"]
        elif (
            dty["k"] == "named"
            and isinstance(dty.get("ext"), Mapping)
            and dty["ext"].get("k") == "record"
        ):
            own_list = dty["ext"]["members"]
        else:
            own_list = ()
        if has_own(own_list):
            return rename_type(rec_name)
        if (
            dty["k"] == "named"
            and isinstance(dty.get("ext"), Mapping)
            and dty["ext"].get("k") == "record"
        ):
            return member_owner_type(dty["name"], member_name)
        return rename_type(rec_name)

    def ensure_dimension_node(dim: str, fallback_mod: str) -> str:
        nid = f"dimension:{dim}"
        if nid not in nodes_map:
            add_node(
                {
                    "id": nid,
                    "module": dim_decls.get(dim, fallback_mod),
                    "kind": "dimension",
                }
            )
        return nid

    def ensure_unit_node(unit: str, fallback_mod: str) -> str:
        nid = f"unit:{unit}"
        if nid not in nodes_map:
            add_node({"id": nid, "module": unit_decls.get(unit, fallback_mod), "kind": "unit"})
        return nid

    def resolve_const_bound(
        bound: Mapping[str, Any] | None, from_id: str, mod: Mapping[str, Any]
    ) -> None:
        if bound is None or bound.get("k") != "const":
            return
        bname = bound["name"]
        if bname in const_decls_global:
            add_edge(from_id, f"const:{bname}", "bound")
            return
        lm = mod_env_by_id.get(mod["id"])
        if lm is not None and bname in lm.env.imports:
            imp = lm.env.imports[bname]
            if imp["name"] in const_decls_global:
                add_edge(from_id, f"const:{imp['name']}", "bound")

    member_shape_cache: dict[str, dict[str, Any]] = {}
    member_shape_visiting: set[str] = set()

    def get_member_shape(rec_name: str, mem_name: str, sc: dict[str, Any]) -> dict[str, Any]:
        key = f"{rec_name}.{mem_name}"
        hit = member_shape_cache.get(key)
        if hit is not None:
            return hit
        mem = rec_member_decls.get(rec_name, {}).get(mem_name)
        if mem is None:
            return {"k": "unknown"}
        if mem.get("type") is not None:
            sh = shape_of_type(mem["type"], sc["type_params"])
            member_shape_cache[key] = sh
            return sh
        if mem["m"] in ("derived", "hidden") and key not in member_shape_visiting:
            member_shape_visiting.add(key)
            try:
                sh = walk_expr(
                    mem["expr"],
                    "",
                    {
                        "mod": sc["mod"],
                        "type_params": sc["type_params"],
                        "record_type": rec_name,
                        "locals": {},
                    },
                    "member",
                )
                member_shape_cache[key] = sh
                return sh
            finally:
                member_shape_visiting.discard(key)
        return {"k": "unknown"}

    def emit_member_read(
        from_id: str,
        target_shape: Mapping[str, Any],
        member_name: str,
        sc: dict[str, Any],
        through_ref: bool,
        member_via: str,
    ) -> dict[str, Any]:
        via = "when" if member_via == "when" else ("ref" if through_ref else member_via)
        sk = target_shape["k"]
        if sk == "ref":
            return emit_member_read(
                from_id, target_shape["target"], member_name, sc, True, member_via
            )
        if sk == "rec":
            tname = target_shape["name"]
            owner = member_owner_type(tname, member_name)
            if member_name in rec_member_decls.get(tname, {}):
                if from_id:
                    add_edge(from_id, f"{owner}.{member_name}", via)
                return get_member_shape(tname, member_name, sc)
            return {"k": "unknown"}
        if sk == "union":
            arms = [
                s
                for s in (
                    emit_member_read(from_id, a, member_name, sc, through_ref, member_via)
                    for a in target_shape["arms"]
                )
                if s["k"] != "unknown"
            ]
            if len(arms) == 1:
                return arms[0]
            if len(arms) > 1:
                return {"k": "union", "arms": arms}
            return {"k": "unknown"}
        return {"k": "unknown"}

    def walk_type_edges(
        ty: Mapping[str, Any] | None,
        from_id: str,
        sc: dict[str, Any],
        via_kind: str = "type",
    ) -> None:
        if ty is None:
            return
        tk = ty["k"]
        if tk == "range":
            resolve_const_bound(ty.get("lo"), from_id, sc["mod"])
            resolve_const_bound(ty.get("hi"), from_id, sc["mod"])
        elif tk == "array":
            resolve_const_bound(ty.get("lo"), from_id, sc["mod"])
            resolve_const_bound(ty.get("hi"), from_id, sc["mod"])
            walk_type_edges(ty["elem"], from_id, sc, via_kind)
        elif tk == "map":
            walk_type_edges(ty["key"], from_id, sc, via_kind)
            walk_type_edges(ty["val"], from_id, sc, via_kind)
        elif tk in ("union", "isect"):
            for arm in ty["arms"]:
                walk_type_edges(arm, from_id, sc, via_kind)
        elif tk == "func":
            for p in ty["params"]:
                walk_type_edges(p, from_id, sc, via_kind)
            walk_type_edges(ty["ret"], from_id, sc, via_kind)
        elif tk == "record":
            for mem in ty["members"]:
                if (
                    mem["m"] in ("required", "optional", "defaulted", "derived", "hidden")
                    and mem.get("type") is not None
                ):
                    walk_type_edges(mem["type"], from_id, sc, via_kind)
        elif tk == "named":
            tname = ty["name"]
            if tname in sc["type_params"]:
                return
            args = ty.get("args", ())
            if tname == "ref":
                for arg in args:
                    walk_type_edges(arg, from_id, sc, "ref")
            elif tname == "quantity":
                if args and args[0].get("k") == "named":
                    dim_id = ensure_dimension_node(args[0]["name"], sc["mod"]["id"])
                    add_edge(from_id, dim_id, "bound")
            else:
                if tname in type_decls_global:
                    add_edge(from_id, type_node_id(tname), via_kind)
                else:
                    lm = mod_env_by_id.get(sc["mod"]["id"])
                    if lm is not None and tname in lm.env.imports:
                        imp = lm.env.imports[tname]
                        if imp["name"] in type_decls_global:
                            add_edge(from_id, type_node_id(imp["name"]), via_kind)
                for arg in args:
                    walk_type_edges(arg, from_id, sc, via_kind)
            for pred in ty.get("preds") or ():
                walk_expr(pred, from_id, sc, "member")
            if ty.get("ext") is not None:
                walk_type_edges(ty["ext"], from_id, sc, via_kind)

    def walk_expr(
        expr: Mapping[str, Any],
        from_id: str,
        sc: dict[str, Any],
        member_via: str,
    ) -> dict[str, Any]:
        ek = expr["e"]
        if ek in ("lit", "pattern"):
            return {"k": "unknown"}
        if ek == "quantity":
            if from_id and expr["unit"] in unit_decls:
                add_edge(from_id, ensure_unit_node(expr["unit"], sc["mod"]["id"]), "bound")
            return {"k": "unknown"}
        if ek == "template":
            for part in expr["parts"]:
                if part["k"] == "expr":
                    walk_expr(part["expr"], from_id, sc, member_via)
            return {"k": "unknown"}
        if ek == "name":
            ename = expr["name"]
            if ename == "std":
                return {"k": "unknown"}
            if ename in sc["locals"]:
                return dict(sc["locals"][ename])
            rec_type = sc.get("record_type")
            if rec_type and ename in rec_member_decls.get(rec_type, {}):
                owner = member_owner_type(rec_type, ename)
                if from_id:
                    add_edge(from_id, f"{owner}.{ename}", member_via)
                return get_member_shape(rec_type, ename, sc)
            lm = mod_env_by_id.get(sc["mod"]["id"])
            target_mod = lm.env.imports.get(ename) if lm is not None else None
            resolved_name = target_mod["name"] if target_mod is not None else ename
            if resolved_name in const_decls_global:
                if from_id:
                    add_edge(
                        from_id,
                        f"const:{resolved_name}",
                        "when" if member_via == "when" else "const",
                    )
                c = const_decls_global[resolved_name]
                return shape_of_type(c["type"]) if c.get("type") is not None else {"k": "unknown"}
            if resolved_name in func_decls_global:
                if from_id:
                    add_edge(
                        from_id,
                        f"func:{resolved_name}",
                        "when" if member_via == "when" else "func",
                    )
                f = func_decls_global[resolved_name]
                return shape_of_type(f["ret"]) if f.get("ret") is not None else {"k": "unknown"}
            has_input_decl = (lm is not None and resolved_name in lm.env.inputs) or any(
                d["d"] == "input" and d["name"] == resolved_name
                for m_item in envelope["modules"]
                for d in m_item["declarations"]
            )
            if has_input_decl:
                if from_id and (not strip_input or resolved_name != strip_input):
                    add_edge(
                        from_id,
                        f"input:{resolved_name}",
                        "when" if member_via == "when" else "root",
                    )
                for m_item in envelope["modules"]:
                    for d in m_item["declarations"]:
                        if d["d"] == "input" and d["name"] == resolved_name:
                            return shape_of_type(d["type"])
            for m_item in envelope["modules"]:
                for d in m_item["declarations"]:
                    if d["d"] == "output" and d["name"] == resolved_name:
                        if from_id:
                            add_edge(
                                from_id,
                                f"output:{resolved_name}",
                                "when" if member_via == "when" else "root",
                            )
                        return shape_of_type(d["type"])
            return {"k": "unknown"}
        if ek == "ctx":
            cname = expr["name"]
            rec_type = sc.get("record_type")
            ctx_via = "when" if member_via == "when" else "context"
            if cname == "$this" and rec_type:
                if from_id:
                    add_edge(from_id, type_node_id(rec_type), ctx_via)
                return {"k": "rec", "name": rec_type}
            if cname == "$parent" and rec_type:
                parents = sorted(parent_recs.get(rec_type, ()))
                if len(parents) == 1:
                    if from_id:
                        add_edge(from_id, type_node_id(parents[0]), ctx_via)
                    return {"k": "rec", "name": parents[0]}
                if len(parents) > 1:
                    if from_id:
                        for p in parents:
                            add_edge(from_id, type_node_id(p), ctx_via)
                    return {"k": "union", "arms": [{"k": "rec", "name": p} for p in parents]}
                if from_id:
                    add_edge(from_id, type_node_id(rec_type), ctx_via)
                return {"k": "unknown"}
            if cname == "$root":
                if strip_type and strip_type in type_decls_global:
                    if from_id:
                        add_edge(from_id, type_node_id(strip_type), ctx_via)
                    return {"k": "rec", "name": strip_type}
                if len(single_roots) == 1 and from_id:
                    add_edge(from_id, single_roots[0], ctx_via)
                return {"k": "unknown"}
            return {"k": "unknown"}
        if ek == "referrers":
            lm = mod_env_by_id.get(sc["mod"]["id"])
            imp = lm.env.imports.get(expr["type"]) if lm is not None else None
            target_type = str(imp["name"]) if imp is not None else str(expr["type"])
            if from_id:
                owner = member_owner_type(target_type, expr["member"])
                ref_via = "when" if member_via == "when" else "referrers"
                if expr["member"] in rec_member_decls.get(target_type, {}):
                    add_edge(from_id, f"{owner}.{expr['member']}", ref_via)
                elif target_type in type_decls_global:
                    add_edge(from_id, type_node_id(target_type), ref_via)
            return {
                "k": "arr",
                "elem": {"k": "ref", "target": {"k": "rec", "name": target_type}},
            }
        if ek == "obj":
            for en in expr["entries"]:
                walk_expr(
                    en["expr"] if en["kind"] == "spread" else en["val"],
                    from_id,
                    sc,
                    member_via,
                )
            return {"k": "unknown"}
        if ek == "arr":
            elems: list[dict[str, Any]] = []
            for it in expr["items"]:
                sh = walk_expr(it["expr"], from_id, sc, member_via)
                elems.append(_arr_elem_shape(sh) if it["spread"] else sh)
            concrete = [s for s in elems if s["k"] != "unknown"]
            elem_sh: dict[str, Any] = (
                concrete[0]
                if len(concrete) == 1
                else {"k": "union", "arms": concrete}
                if len(concrete) > 1
                else {"k": "unknown"}
            )
            return {"k": "arr", "elem": elem_sh}
        if ek == "comp":
            l2 = dict(sc["locals"])
            sc2 = {**sc, "locals": l2}
            for cl in expr["clauses"]:
                iter_sh = walk_expr(cl["iter"], from_id, sc2, member_via)
                l2[cl["v"]] = _elem_shape_of(iter_sh)
                for flt in cl["filters"]:
                    walk_expr(flt, from_id, sc2, member_via)
            return {"k": "arr", "elem": walk_expr(expr["head"], from_id, sc2, member_via)}
        if ek == "mapcomp":
            l2 = dict(sc["locals"])
            sc2 = {**sc, "locals": l2}
            for cl in expr["clauses"]:
                iter_sh = walk_expr(cl["iter"], from_id, sc2, member_via)
                l2[cl["v"]] = _elem_shape_of(iter_sh)
                for flt in cl["filters"]:
                    walk_expr(flt, from_id, sc2, member_via)
            walk_expr(expr["key"], from_id, sc2, member_via)
            return {"k": "map", "val": walk_expr(expr["val"], from_id, sc2, member_via)}
        if ek == "bin":
            ls = walk_expr(expr["l"], from_id, sc, member_via)
            walk_expr(expr["r"], from_id, sc, member_via)
            if expr["op"] == "??":
                return ls
            return {"k": "unknown"}
        if ek == "un":
            return walk_expr(expr["x"], from_id, sc, member_via)
        if ek == "if":
            walk_expr(expr["c"], from_id, sc, member_via)
            ts = walk_expr(expr["t"], from_id, sc, member_via)
            fs = walk_expr(expr["f"], from_id, sc, member_via)
            return ts if ts["k"] != "unknown" else fs
        if ek == "lambda":
            l2 = dict(sc["locals"])
            for p in expr["params"]:
                l2[p] = {"k": "unknown"}
            walk_expr(expr["body"], from_id, {**sc, "locals": l2}, member_via)
            return {"k": "unknown"}
        if ek == "call":
            sp = _std_call_path(expr["fn"])
            if sp and len(sp) == 3 and sp[1] == "array" and sp[2] in _HIGHER_ORDER_ARRAY_METHODS:
                args = expr["args"]
                iter_sh = (
                    walk_expr(args[0], from_id, sc, member_via)
                    if len(args) >= 1
                    else {"k": "unknown"}
                )
                elem = _arr_elem_shape(iter_sh)
                m_name = sp[2]
                if m_name in ("fold", "reduce"):
                    if len(args) >= 2:
                        walk_expr(args[1], from_id, sc, member_via)
                    if len(args) >= 3:
                        cb = args[2]
                        if cb.get("e") == "lambda":
                            l2 = dict(sc["locals"])
                            cparams = cb["params"]
                            if len(cparams) >= 1:
                                l2[cparams[0]] = {"k": "unknown"}
                            if len(cparams) >= 2:
                                l2[cparams[1]] = elem
                            walk_expr(cb["body"], from_id, {**sc, "locals": l2}, member_via)
                        else:
                            walk_expr(cb, from_id, sc, member_via)
                    return {"k": "unknown"}
                body_sh: dict[str, Any] = {"k": "unknown"}
                if len(args) >= 2:
                    cb = args[1]
                    if cb.get("e") == "lambda":
                        l2 = dict(sc["locals"])
                        cparams = cb["params"]
                        if len(cparams) >= 1:
                            l2[cparams[0]] = elem
                        body_sh = walk_expr(cb["body"], from_id, {**sc, "locals": l2}, member_via)
                    else:
                        walk_expr(cb, from_id, sc, member_via)
                for extra_arg in args[2:]:
                    walk_expr(extra_arg, from_id, sc, member_via)
                if m_name in ("filter", "sortBy"):
                    return {"k": "arr", "elem": elem}
                if m_name == "map":
                    return {"k": "arr", "elem": body_sh}
                if m_name == "flatMap":
                    return {"k": "arr", "elem": _arr_elem_shape(body_sh)}
                if m_name in ("find", "first"):
                    return elem
                return {"k": "unknown"}
            walk_expr(expr["fn"], from_id, sc, member_via)
            for arg in expr["args"]:
                walk_expr(arg, from_id, sc, member_via)
            return {"k": "unknown"}
        if ek == "member":
            if expr["x"].get("e") == "name":
                lm = mod_env_by_id.get(sc["mod"]["id"])
                ns = lm.env.namespaces.get(expr["x"]["name"]) if lm is not None else None
                if ns is not None:
                    exp = ns["exports"].get(expr["name"])
                    if exp is not None:
                        exp_name = str(exp["name"])
                        if exp_name in const_decls_global:
                            if from_id:
                                add_edge(
                                    from_id,
                                    f"const:{exp_name}",
                                    "when" if member_via == "when" else "const",
                                )
                            c = const_decls_global[exp_name]
                            return (
                                shape_of_type(c["type"])
                                if c.get("type") is not None
                                else {"k": "unknown"}
                            )
                        if exp_name in func_decls_global:
                            if from_id:
                                add_edge(
                                    from_id,
                                    f"func:{exp_name}",
                                    "when" if member_via == "when" else "func",
                                )
                            f = func_decls_global[exp_name]
                            return (
                                shape_of_type(f["ret"])
                                if f.get("ret") is not None
                                else {"k": "unknown"}
                            )
                    return {"k": "unknown"}
            target_sh = walk_expr(expr["x"], from_id, sc, member_via)
            return emit_member_read(from_id, target_sh, expr["name"], sc, False, member_via)
        if ek == "index":
            target_sh = walk_expr(expr["x"], from_id, sc, member_via)
            walk_expr(expr["i"], from_id, sc, member_via)
            return _elem_shape_of(target_sh)
        if ek == "with":
            base_sh = walk_expr(expr["base"], from_id, sc, member_via)
            walk_expr(expr["patch"], from_id, sc, member_via)
            return base_sh
        if ek == "match":
            subj_sh = walk_expr(expr["subject"], from_id, sc, member_via)
            arm_shapes: list[dict[str, Any]] = []
            for arm in expr["arms"]:
                l2 = dict(sc["locals"])
                arm_var_sh = subj_sh
                if arm.get("type") is not None:
                    if from_id:
                        walk_type_edges(arm["type"], from_id, sc, "type")
                    arm_var_sh = shape_of_type(arm["type"], sc["type_params"])
                l2[arm["v"]] = arm_var_sh
                arm_shapes.append(walk_expr(arm["body"], from_id, {**sc, "locals": l2}, member_via))
            concrete = [s for s in arm_shapes if s["k"] != "unknown"]
            if len(concrete) == 1:
                return concrete[0]
            if len(concrete) > 1:
                return {"k": "union", "arms": concrete}
            return {"k": "unknown"}
        return {"k": "unknown"}

    def walk_record_decl_members(
        items: Sequence[Mapping[str, Any]],
        rec_name: str,
        sc: dict[str, Any],
        guards: list[Mapping[str, Any]],
    ) -> None:
        t_label = rename_type(rec_name)
        mod_id = str(sc["mod"]["id"])
        for mem in items:
            mk = mem["m"]
            if mk in ("required", "optional", "defaulted", "derived", "hidden"):
                mem_id = f"{t_label}.{mem['name']}"
                add_node(
                    {
                        "id": mem_id,
                        "module": mod_id,
                        "kind": "member",
                        "memberKind": mk,
                    }
                )
                for g in guards:
                    walk_expr(g, mem_id, sc, "when")
                if mem.get("type") is not None:
                    walk_type_edges(mem["type"], mem_id, sc, "type")
                if mk in ("defaulted", "derived", "hidden"):
                    walk_expr(mem["expr"], mem_id, sc, "member")
            elif mk == "assert":
                tail = mem.get("tail")
                if tail is None:
                    sev = "error"
                elif tail["t"] == "inline":
                    sev = str(tail["severity"])
                else:
                    sev = diag_sev.get(tail["name"], "error")
                assert_id = f"{t_label}#{mem['name']}"
                add_node(
                    {
                        "id": assert_id,
                        "module": mod_id,
                        "kind": "assert",
                        "severity": sev,
                    }
                )
                for g in guards:
                    walk_expr(g, assert_id, sc, "when")
                walk_expr(mem["cond"], assert_id, sc, "member")
                if tail is not None:
                    if tail["t"] == "inline":
                        for p in tail["template"]:
                            if p["k"] == "expr":
                                walk_expr(p["expr"], assert_id, sc, "member")
                    else:
                        if tail["name"] in diag_decls_global:
                            add_edge(assert_id, f"diagnostic:{tail['name']}", "diagnostic")
                        for a in tail["args"]:
                            walk_expr(a, assert_id, sc, "member")
            elif mk == "when":
                walk_record_decl_members(mem["body"], rec_name, sc, [*guards, mem["cond"]])

    for mod in envelope["modules"]:
        mod_id = str(mod["id"])
        for decl in mod["declarations"]:
            dk = decl["d"]
            if dk == "type":
                t_params = frozenset(p["name"] for p in (decl.get("params") or ()))
                t_id = type_node_id(decl["name"])
                base_sc: dict[str, Any] = {
                    "mod": mod,
                    "type_params": t_params,
                    "record_type": decl["name"],
                    "locals": {},
                }
                dty = decl["type"]
                if dty["k"] == "record":
                    walk_record_decl_members(dty["members"], decl["name"], base_sc, [])
                elif (
                    dty["k"] == "named"
                    and isinstance(dty.get("ext"), Mapping)
                    and dty["ext"].get("k") == "record"
                ):
                    if dty["name"] in type_decls_global:
                        add_edge(t_id, type_node_id(dty["name"]), "type")
                    walk_record_decl_members(dty["ext"]["members"], decl["name"], base_sc, [])
                else:
                    walk_type_edges(
                        dty,
                        t_id,
                        {"mod": mod, "type_params": t_params, "locals": {}},
                        "type",
                    )
                tail = decl.get("tail")
                if tail is not None:
                    if tail["t"] == "inline":
                        for p in tail["template"]:
                            if p["k"] == "expr":
                                walk_expr(p["expr"], t_id, base_sc, "member")
                    else:
                        if tail["name"] in diag_decls_global:
                            add_edge(t_id, f"diagnostic:{tail['name']}", "diagnostic")
                        for a in tail["args"]:
                            walk_expr(a, t_id, base_sc, "member")
            elif dk == "diagnostic":
                did = f"diagnostic:{decl['name']}"
                locals_d: dict[str, dict[str, Any]] = {}
                sc_d = {"mod": mod, "type_params": frozenset(), "locals": locals_d}
                for p in decl["params"]:
                    walk_type_edges(p["type"], did, sc_d, "type")
                    locals_d[p["name"]] = shape_of_type(p["type"])
                for p in decl["template"]:
                    if p["k"] == "expr":
                        walk_expr(p["expr"], did, sc_d, "member")
            elif dk == "const":
                cid = f"const:{decl['name']}"
                sc_c = {"mod": mod, "type_params": frozenset(), "locals": {}}
                if decl.get("type") is not None:
                    walk_type_edges(decl["type"], cid, sc_c, "type")
                walk_expr(decl["expr"], cid, sc_c, "member")
            elif dk == "func":
                fid = f"func:{decl['name']}"
                locals_f: dict[str, dict[str, Any]] = {}
                sc_f = {"mod": mod, "type_params": frozenset(), "locals": locals_f}
                for p in decl["params"]:
                    walk_type_edges(p["type"], fid, sc_f, "type")
                    locals_f[p["name"]] = shape_of_type(p["type"])
                if decl.get("ret") is not None:
                    walk_type_edges(decl["ret"], fid, sc_f, "type")
                walk_expr(decl["body"], fid, sc_f, "member")
            elif dk == "input":
                if strip_input and decl["name"] == strip_input:
                    continue
                iid = f"input:{decl['name']}"
                sc_i = {"mod": mod, "type_params": frozenset(), "locals": {}}
                walk_type_edges(decl["type"], iid, sc_i, "type")
                if decl.get("fallback") is not None:
                    walk_expr(decl["fallback"], iid, sc_i, "member")
            elif dk == "output":
                oid = f"output:{decl['name']}"
                sc_o = {"mod": mod, "type_params": frozenset(), "locals": {}}
                walk_type_edges(decl["type"], oid, sc_o, "type")
                walk_expr(decl["expr"], oid, sc_o, "member")
            elif dk == "dimension":
                dim_id = f"dimension:{decl['name']}"
                for term in decl.get("terms") or ():
                    add_edge(dim_id, ensure_dimension_node(term["name"], mod_id), "bound")
            elif dk == "unit":
                uid = f"unit:{decl['name']}"
                if decl.get("dim") is not None:
                    add_edge(uid, ensure_dimension_node(decl["dim"], mod_id), "bound")
                if decl.get("base") is not None:
                    add_edge(uid, ensure_unit_node(decl["base"], mod_id), "bound")
                if decl.get("factor") is not None:
                    walk_expr(
                        decl["factor"],
                        uid,
                        {"mod": mod, "type_params": frozenset(), "locals": {}},
                        "member",
                    )

    nodes = [nodes_map[k] for k in sorted(nodes_map)]
    edges = [edge_map[k] for k in sorted(edge_map)]
    all_ids: set[str] = {str(n["id"]) for n in nodes}
    for e_item in edges:
        all_ids.add(e_item["from"])
        all_ids.add(e_item["to"])
    sorted_ids = sorted(all_ids)
    forward_sets: dict[str, set[str]] = {nid: set() for nid in sorted_ids}
    reverse_sets: dict[str, set[str]] = {nid: set() for nid in sorted_ids}
    for e_item in edges:
        forward_sets[e_item["from"]].add(e_item["to"])
        reverse_sets[e_item["to"]].add(e_item["from"])
    forward = {nid: sorted(forward_sets[nid]) for nid in sorted_ids}
    reverse = {nid: sorted(reverse_sets[nid]) for nid in sorted_ids}
    return {
        "nodes": nodes,
        "edges": edges,
        "forward": forward,
        "reverse": reverse,
        "forwardTransitive": _compute_transitive_map(sorted_ids, forward),
        "reverseTransitive": _compute_transitive_map(sorted_ids, reverse),
    }


def _normalize_engine_node_key(raw_key: str, strip_root: str | None = None) -> str | None:
    if raw_key.startswith("round:"):
        return None
    if raw_key.startswith("snapshot:"):
        return _normalize_engine_node_key(raw_key[9:], strip_root)
    if raw_key.startswith("const:"):
        body = raw_key[6:]
        bar = body.find("|")
        return f"const:{body[bar + 1 :] if bar >= 0 else body}"
    if raw_key.startswith("edge:"):
        parts = raw_key[5:].split("|")
        if len(parts) >= 3:
            target = normalize_trace_path("|".join(parts[2:]), strip_root)
            return f"edge:{parts[0]}|{parts[1]}|{target}"
        return raw_key
    if raw_key.startswith("assert:"):
        body = raw_key[7:]
        h = body.find("#")
        if h >= 0:
            return f"assert:{normalize_trace_path(body[:h], strip_root)}{body[h:]}"
        return f"assert:{normalize_trace_path(body, strip_root)}"
    if raw_key.startswith("root:"):
        r_name = raw_key[5:]
        return f"root:{'$' if strip_root and r_name == strip_root else r_name}"
    if raw_key.startswith("value:"):
        return f"value:{normalize_trace_path(raw_key[6:], strip_root)}"
    return normalize_trace_path(raw_key, strip_root)


def build_runtime_dependency_trace(
    entry: Any,
    eng: Any,
    diagnostics: Sequence[Mapping[str, Any]],
    strip_root: str | None = None,
) -> dict[str, Any]:
    """Construct a runtime instance, reference, constraint, and read trace."""
    issues = [core_diag_to_schema_issue(d, strip_root) for d in diagnostics]
    ok = not any(d["severity"] == "error" for d in diagnostics)
    insts: list[RecInst] = list(entry.env.registry) if entry is not None else []
    inst_by_norm_path: dict[str, RecInst] = {}
    for inst in insts:
        inst_by_norm_path[normalize_trace_path(path_str(inst.path), strip_root)] = inst

    instances: list[dict[str, Any]] = []
    instances_by_type_sets: dict[str, set[str]] = {}
    for inst in insts:
        p = normalize_trace_path(path_str(inst.path), strip_root)
        parent_path = (
            normalize_trace_path(path_str(inst.parent.path), strip_root)
            if inst.parent is not None
            else None
        )
        node: dict[str, Any] = {"path": p}
        if inst.type_name:
            node["type"] = inst.type_name
            instances_by_type_sets.setdefault(inst.type_name, set()).add(p)
        node["parent"] = parent_path
        instances.append(node)
    instances.sort(key=lambda item: str(item["path"]))
    instances_by_type = {
        ty: sorted(instances_by_type_sets[ty]) for ty in sorted(instances_by_type_sets)
    }

    refs: list[dict[str, Any]] = []
    ref_seen: set[tuple[str, str, str, str]] = set()

    def collect_ref_value(from_path: str, member: str, slot_path: str, v: Any) -> None:
        if isinstance(v, Ref):
            to_path = normalize_trace_path(path_str(v.segs), strip_root)
            target_inst = inst_by_norm_path.get(to_path)
            target_type = target_inst.type_name if target_inst is not None else None
            key = (from_path, member, slot_path, to_path)
            if key not in ref_seen:
                ref_seen.add(key)
                edge: dict[str, Any] = {
                    "from": from_path,
                    "member": member,
                    "slotPath": slot_path,
                    "to": to_path,
                }
                if target_type:
                    edge["targetType"] = target_type
                refs.append(edge)
            return
        if isinstance(v, ArrV):
            for idx, it in enumerate(v.items):
                collect_ref_value(from_path, member, f"{slot_path}[{idx}]", it)
            return
        if isinstance(v, MapV):
            for mk, mv in v.entries.items():
                collect_ref_value(from_path, member, f"{slot_path}[{json_str(mk)}]", mv)

    for inst in insts:
        from_path = normalize_trace_path(path_str(inst.path), strip_root)
        for member, slot in inst.slots.items():
            if slot.state == "ok":
                collect_ref_value(from_path, member, f"{from_path}.{member}", slot.value)

    refs.sort(key=lambda r: (str(r["from"]), str(r["slotPath"]), str(r["to"])))
    outbound_refs: dict[str, list[dict[str, Any]]] = {}
    inbound_refs: dict[str, list[dict[str, Any]]] = {}
    for r_item in refs:
        outbound_refs.setdefault(r_item["from"], []).append(r_item)
        inbound_refs.setdefault(r_item["to"], []).append(r_item)

    raw_trace: Sequence[Mapping[str, Any]] = (
        eng.constraint_trace if eng is not None and eng.constraint_trace else ()
    )
    constraints: list[dict[str, Any]] = []
    for c in raw_trace:
        norm_reads = sorted(
            {
                nk
                for r_raw in c["reads"]
                if (nk := _normalize_engine_node_key(str(r_raw), strip_root)) is not None
            }
        )
        cid = _normalize_engine_node_key(str(c["id"]), strip_root) or str(c["id"])
        entry_c: dict[str, Any] = {
            "id": cid,
            "instance": normalize_trace_path(str(c["instance"]), strip_root),
        }
        if c.get("type"):
            entry_c["type"] = c["type"]
        entry_c["name"] = c["name"]
        entry_c["severity"] = c["severity"]
        entry_c["status"] = c["status"]
        entry_c["reads"] = norm_reads
        constraints.append(entry_c)
    constraints.sort(key=lambda item: str(item["id"]))

    forward_sets: dict[str, set[str]] = {}

    def ensure_key(k: str) -> set[str]:
        s = forward_sets.get(k)
        if s is None:
            s = set()
            forward_sets[k] = s
        return s

    for c_item in constraints:
        f_set = ensure_key(str(c_item["id"]))
        for r_key in c_item["reads"]:
            f_set.add(r_key)
            ensure_key(r_key)

    raw_reads: Mapping[str, set[str]] = eng.reads if eng is not None else {}
    for reader_raw, deps_raw in raw_reads.items():
        reader = _normalize_engine_node_key(reader_raw, strip_root)
        if reader is None:
            continue
        f_set = ensure_key(reader)
        for dep_raw in deps_raw:
            dep = _normalize_engine_node_key(dep_raw, strip_root)
            if dep is None or dep == reader:
                continue
            f_set.add(dep)
            ensure_key(dep)
            if dep.startswith("edge:"):
                parts = dep[5:].split("|")
                if len(parts) >= 2:
                    edge_type, edge_member = parts[0], parts[1]
                    edge_set = ensure_key(dep)
                    for cand in insts:
                        if cand.type_name != edge_type or edge_member not in cand.slots:
                            continue
                        slot_key = (
                            f"{normalize_trace_path(path_str(cand.path), strip_root)}.{edge_member}"
                        )
                        edge_set.add(slot_key)
                        ensure_key(slot_key)

    for inst_node in instances:
        raw_inst = inst_by_norm_path.get(inst_node["path"])
        if raw_inst is None:
            continue
        for member, slot in raw_inst.slots.items():
            if not (slot.kind == "opt" and slot.state == "absent"):
                ensure_key(f"{inst_node['path']}.{member}")

    all_keys = sorted(forward_sets)
    reverse_sets: dict[str, set[str]] = {k: set() for k in all_keys}
    for reader, deps in forward_sets.items():
        for dep in deps:
            reverse_sets[dep].add(reader)
    forward = {k: sorted(forward_sets[k]) for k in all_keys}
    reverse = {k: sorted(reverse_sets[k]) for k in all_keys}
    return {
        "ok": ok,
        "issues": issues,
        "instances": instances,
        "instancesByType": instances_by_type,
        "refs": refs,
        "outboundRefs": outbound_refs,
        "inboundRefs": inbound_refs,
        "constraints": constraints,
        "forward": forward,
        "reverse": reverse,
        "forwardTransitive": _compute_transitive_map(all_keys, forward),
        "reverseTransitive": _compute_transitive_map(all_keys, reverse),
    }


def _engine_value_to_core_value(eng: Any, val: Any, root_name: str) -> dict[str, Any]:
    if val is None:
        return cv.null()
    if is_bool(val):
        return cv.bool(val)
    if is_int(val):
        return cv.int(val)
    if is_float(val):
        if not math.isfinite(val):
            return cv.null()
        return cv.float(0.0 if val == 0.0 else val)
    if isinstance(val, Ref):
        return cv.str(path_str(val.segs, root_name))
    if is_str(val):
        return cv.str(val)
    if isinstance(val, ArrV):
        return cv.arr([_engine_value_to_core_value(eng, item, root_name) for item in val.items])
    if isinstance(val, MapV):
        return cv.obj(
            [(k, _engine_value_to_core_value(eng, mv, root_name)) for k, mv in val.entries.items()]
        )
    if isinstance(val, RecInst):
        for s in val.slots.values():
            if not s.hidden and s.state not in ("ok", "absent", "invalid"):
                return json_to_core_value(eng.serialize(val, root_name))
        entries: list[tuple[str, dict[str, Any]]] = []
        seen: set[str] = set()
        for k in val.entry_order:
            if k in val.slots:
                s = val.slots[k]
                if not s.hidden and s.kind != "der" and s.state == "ok" and s.value is not ABSENT:
                    seen.add(k)
                    entries.append((k, _engine_value_to_core_value(eng, s.value, root_name)))
            elif k in val.extras:
                seen.add(k)
                entries.append((k, _engine_value_to_core_value(eng, val.extras[k], root_name)))
        for k, s in val.slots.items():
            if k in seen or s.hidden or s.kind == "der" or s.state != "ok" or s.value is ABSENT:
                continue
            seen.add(k)
            entries.append((k, _engine_value_to_core_value(eng, s.value, root_name)))
        for k, ev in val.extras.items():
            if k not in seen:
                seen.add(k)
                entries.append((k, _engine_value_to_core_value(eng, ev, root_name)))
        for k, s in val.slots.items():
            if k in seen or s.hidden or s.state != "ok" or s.value is ABSENT:
                continue
            entries.append((k, _engine_value_to_core_value(eng, s.value, root_name)))
        return cv.obj(entries)
    return json_to_core_value(eng.serialize(val, root_name))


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
        envelope: dict[str, Any],
        linked_modules: list[Any],
        linked_entry: Any,
    ) -> None:
        self._entry_id = entry_id
        self._entry_file = entry_file
        self._units_meta = units_meta
        self._compile_diags = compile_diags
        self._summary = summary
        self._portable = portable
        self._envelope = envelope
        self._linked_modules = linked_modules
        self._linked_entry = linked_entry
        self._programs_cache = Programs()
        self._static_deps_cache: dict[tuple[str, str], dict[str, Any]] = {}

    @property
    def envelope(self) -> dict[str, Any]:
        """Return the ``decl-ir/v1`` envelope this model was compiled from."""
        return self._envelope

    @property
    def linked_modules(self) -> list[Any]:
        """Return linked module instances owned by this compiled model."""
        return self._linked_modules

    @property
    def linked_entry(self) -> Any:
        """Return the linked entry module."""
        return self._linked_entry

    @property
    def programs_cache(self) -> Programs:
        """Return the retained compiled query-engine ``Programs`` cache."""
        return self._programs_cache

    def _resolve_input_rt(self, input_name: str) -> Any:
        for mod in self._linked_modules:
            if input_name in mod.env.inputs:
                decl = mod.env.inputs[input_name]
                return mod.env.resolve(decl["type"])
        return None

    def check(self) -> list[dict[str, Any]]:
        """Return static diagnostics produced during linking and semantic checking."""
        return list(self._compile_diags)

    def inspect(self) -> dict[str, Any]:
        """Return the deterministic structural summary of the compiled model."""
        return self._summary

    def dependencies(self, *, strip_root: Mapping[str, str] | None = None) -> dict[str, Any]:
        """Return the compile-time forward/reverse dependency graph across all symbols."""
        st_type, st_input = _strip_root_parts(strip_root)
        cache_key = (st_type or "", st_input or "")
        hit = self._static_deps_cache.get(cache_key)
        if hit is None:
            hit = build_static_dependency_graph(self._envelope, self._linked_modules, strip_root)
            self._static_deps_cache[cache_key] = hit
        return hit

    def deps_of(
        self,
        node_id: str,
        *,
        transitive: bool = False,
        strip_root: Mapping[str, str] | None = None,
    ) -> list[str]:
        """Return direct or transitive upstream dependencies read or referenced by ``node_id``."""
        graph = self.dependencies(strip_root=strip_root)
        mapping = graph["forwardTransitive"] if transitive else graph["forward"]
        return list(mapping.get(node_id, ()))

    def dependents_of(
        self,
        node_id: str,
        *,
        transitive: bool = False,
        strip_root: Mapping[str, str] | None = None,
    ) -> list[str]:
        """Return direct or transitive downstream dependents impacted by ``node_id``."""
        graph = self.dependencies(strip_root=strip_root)
        mapping = graph["reverseTransitive"] if transitive else graph["reverse"]
        return list(mapping.get(node_id, ()))

    def _reset_linked_universe(self) -> None:
        self._linked_entry.env.roots.clear()
        self._linked_entry.env.registry.clear()
        self._linked_entry.env.diagnostics.clear()
        for mod in self._linked_modules:
            mod.env.muted = 0
            mod.env.on_const_diag = None
            for c in mod.env.consts.values():
                c["state"] = "unforced"
                c.pop("value", None)

    def _bind_inputs(
        self,
        modules: Sequence[Any],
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
            kind = src.get("kind") if isinstance(src, Mapping) else None
            try:
                if not isinstance(src, Mapping):
                    raise TypeError("CoreInput must be a mapping")
                if kind == "json":
                    raw = parse_json_lossless(str(src["text"]))
                elif kind == "value":
                    raw = _core_value_to_raw(src["value"])
                else:
                    raise ValueError(f"unknown CoreInput kind: {kind!r}")
            except Exception as err:
                msg = (
                    "bound document is not well-formed JSON"
                    if kind == "json"
                    else f"bound document cannot be parsed: {err}"
                )
                return [], make_core_diagnostic(
                    self._entry_file,
                    "error",
                    msg,
                    name,
                    code="E6004",
                )
            binds.append({"module": mod, "input": name, "raw": raw})
        return binds, None

    def _run_with_inputs(
        self,
        inputs: Mapping[str, dict[str, Any]] | None,
        *,
        track: bool = False,
        trace_per_constraint: bool = False,
    ) -> tuple[Any, Any, list[dict[str, Any]]]:
        self._reset_linked_universe()
        binds, bind_err = self._bind_inputs(self._linked_modules, inputs)
        if bind_err is not None:
            return self._linked_entry, None, [*self._compile_diags, bind_err]
        ran = run_universe(
            self._linked_modules,
            self._linked_entry,
            binds,
            track=track,
            trace_per_constraint=trace_per_constraint,
            programs=self._programs_cache,
        )
        runtime_diags = [diag_to_core_diagnostic(self._entry_file, diag) for diag in ran["diags"]]
        return self._linked_entry, ran["eng"], [*self._compile_diags, *runtime_diags]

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
        return self._evaluate_with_mode(inputs=inputs, outputs=outputs, include_json=True)

    def evaluate_value_only(
        self,
        *,
        inputs: Mapping[str, dict[str, Any]] | None = None,
        outputs: Sequence[str] | None = None,
    ) -> dict[str, Any]:
        """Evaluate requested or exported entry outputs directly to ``CoreValue``s without JSON."""
        return self._evaluate_with_mode(inputs=inputs, outputs=outputs, include_json=False)

    def _evaluate_with_mode(
        self,
        *,
        inputs: Mapping[str, dict[str, Any]] | None = None,
        outputs: Sequence[str] | None = None,
        include_json: bool = True,
    ) -> dict[str, Any]:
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
            root_val = entry.env.roots[name]
            if include_json:
                json_text = eng.serialize(root_val, name)
                outputs_json[name] = json_text
                outputs_value[name] = json_to_core_value(json_text)
            else:
                outputs_value[name] = _engine_value_to_core_value(eng, root_val, name)
        return {
            "ok": True,
            "outputs_json": outputs_json,
            "outputs_value": outputs_value,
            "diagnostics": diagnostics,
            "portable": self._portable,
        }

    def trace_dependencies(
        self,
        inputs: Mapping[str, dict[str, Any]] | None = None,
        *,
        strip_root: str | None = None,
        outputs: Sequence[str] | None = None,
    ) -> dict[str, Any]:
        """Execute an opt-in tracked run returning instances, refs, constraints, and read maps."""
        entry, eng, diagnostics = self._run_with_inputs(
            inputs, track=True, trace_per_constraint=True
        )
        trace = build_runtime_dependency_trace(entry, eng, diagnostics, strip_root)
        if trace["ok"] and entry is not None and eng is not None:
            names = (
                list(outputs)
                if outputs is not None
                else [o["name"] for o in entry.env.outputs if o.get("exported")]
            )
            if names:
                outputs_json: dict[str, str] = {}
                outputs_value: dict[str, dict[str, Any]] = {}
                for name in names:
                    if name in entry.env.roots:
                        json_text = eng.serialize(entry.env.roots[name], name)
                        outputs_json[name] = json_text
                        outputs_value[name] = json_to_core_value(json_text)
                trace["outputs_json"] = outputs_json
                trace["outputs_value"] = outputs_value
        return trace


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
        linked_mod.env.on_const_diag = None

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
        envelope,
        linked["modules"],
        linked["entry"],
    )
    return {"ok": True, "model": model, "diagnostics": diagnostics, "portable": portable}
