"""Canonical syntax- and parser-free schema and validator frontend.

Provides ``Type.*``, symbolic expressions (``Expr``, ``F``, ``FieldProxy``,
``tpl``, ``ctx``, ``std``), constraints (``Assert``, ``When``, ``Diagnostic``),
dataclass / ``TypedDict`` inspection (``schema_from_type``), ``TypeCompiler``,
and ``CompiledSchema`` backed directly by ``decl-ir/v1`` and cached
``CompiledModel`` instances without ever importing ``decl.parse`` or
``tree_sitter``.
"""

from __future__ import annotations

import ast
import contextlib
import dataclasses
import inspect
import math
import textwrap
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from typing import (
    Annotated,
    Any,
    Generic,
    Literal,
    NoReturn,
    TypeVar,
    Union,
    cast,
    get_args,
    get_origin,
    get_type_hints,
    is_typeddict,
)

from .core_model import (
    CompiledModel,
    compile_model,
    core_diag_to_schema_issue,
    core_input_json,
    core_input_value,
    normalize_path_segments,
)
from .ir import IR_VERSION, canonical_float, parse_json_lossless, validate_ir_envelope
from .semantics import ABSENT as _CORE_ABSENT
from .semantics import (
    Key,
    is_bool,
    is_float,
    is_int,
    is_str,
    path_str,
    seg_text,
    sort_diags,
)

T = TypeVar("T")
U = TypeVar("U")
_ModelT = TypeVar("_ModelT")

_MAX_SAFE_F64_INT = 9007199254740991
_Bool = bool
_Int = int
_Float = float
_Str = str


# ---------------- sentinels, scalars & errors ----------------


class _UnsetType:
    """Singleton sentinel type distinguishing omitted keys from explicit ``None``."""

    __slots__ = ()

    def __repr__(self) -> str:
        return "UNSET"

    def __bool__(self) -> bool:
        return False


UNSET = _UnsetType()
ABSENT = UNSET


class RefPath(str):
    """Typed reference path string preserving Decl canonical-place identity."""

    def __repr__(self) -> str:
        """Return debug representation."""
        return f"RefPath({super().__repr__()})"


class QuantityValue(dict[str, Any]):
    """Unit quantity value carrying a numeric magnitude and unit symbol."""

    def __init__(self, value: float, unit: str) -> None:
        super().__init__(value=value, unit=unit)

    @property
    def value(self) -> float:
        """Numeric magnitude of the quantity."""
        return float(self["value"]) if isinstance(self["value"], (int, float)) else self["value"]

    @property
    def unit(self) -> str:
        """Unit symbol of the quantity."""
        return str(self["unit"])

    def __repr__(self) -> str:
        """Return debug representation."""
        return f"QuantityValue(value={self['value']!r}, unit={self['unit']!r})"


class SchemaError(Exception):
    """Exception raised when ``CompiledSchema.parse`` or schema compilation fails."""

    def __init__(self, issues: Sequence[dict[str, Any]], message: str | None = None) -> None:
        self.issues: list[dict[str, Any]] = list(issues)
        self.diagnostics: list[dict[str, Any]] = self.issues
        summary = message or (
            str(self.issues[0].get("message", "schema validation failed"))
            if self.issues
            else "schema validation failed"
        )
        super().__init__(summary)


# ---------------- deterministic binder hygiene ----------------

_binder_depth = 0


def _with_binder(
    as_name: str | None, fn: Callable[[str], dict[str, Any]]
) -> tuple[str, dict[str, Any]]:
    global _binder_depth
    if as_name is not None:
        param = as_name
        body = fn(param)
        return param, body
    param = f"_v{_binder_depth}"
    _binder_depth += 1
    try:
        body = fn(param)
    finally:
        _binder_depth -= 1
    return param, body


# ---------------- literal lifting & IR expression builders ----------------


def _exact_float(n: int) -> bool:
    if abs(n) <= 9007199254740992:
        return True
    try:
        f = float(n)
    except OverflowError:
        return False
    return math.isfinite(f) and int(f) == n


def lift_literal_to_ir(value: Any) -> dict[str, Any]:
    """Lift a Python scalar, sequence, mapping, or ``QuantityValue`` into ``IrExpr``."""
    if isinstance(value, Expr):
        return value.ir
    if value is None:
        return {"e": "lit", "value": {"k": "null"}}
    if isinstance(value, bool):
        return {"e": "lit", "value": {"k": "bool", "v": value}}
    if isinstance(value, int):
        return {"e": "lit", "value": {"k": "int", "v": str(value)}}
    if isinstance(value, float):
        if not math.isfinite(value):
            raise ValueError(f"non-finite float literal: {value!r}")
        return {"e": "lit", "value": {"k": "float", "v": canonical_float(value)}}
    if isinstance(value, str):
        return {"e": "lit", "value": {"k": "string", "v": value}}
    if isinstance(value, QuantityValue):
        if not math.isfinite(float(value.value)):
            raise ValueError(f"non-finite quantity magnitude: {value.value!r}")
        return {"e": "quantity", "num": canonical_float(float(value.value)), "unit": value.unit}
    if isinstance(value, (list, tuple)):
        return {
            "e": "arr",
            "items": [{"spread": False, "expr": to_ir_expr(x)} for x in value],
        }
    if isinstance(value, Mapping):
        entries = []
        for k, v in value.items():
            if v is not UNSET:
                entries.append({"kind": "kv", "key": str(k), "val": to_ir_expr(v)})
        return {"e": "obj", "entries": entries}
    raise TypeError(f"cannot lift value of type {type(value).__name__} to Decl IR expression")


def _lift_scalar_ir(value: Any) -> dict[str, Any]:
    if value is None:
        return {"k": "null"}
    if isinstance(value, bool):
        return {"k": "bool", "v": value}
    if isinstance(value, int):
        return {"k": "int", "v": str(value)}
    if isinstance(value, float):
        if not math.isfinite(value):
            raise ValueError(f"non-finite float literal: {value!r}")
        return {"k": "float", "v": canonical_float(value)}
    if isinstance(value, str):
        return {"k": "string", "v": value}
    raise TypeError(f"expected scalar literal, got {type(value).__name__}")


def _collect_refs_any(value: Any, out: list[SchemaType[Any]]) -> None:
    if isinstance(value, Expr):
        out.extend(value.refs)
    elif isinstance(value, SpreadItem):
        out.extend(value.expr.refs)
    elif isinstance(value, (list, tuple)):
        for item in value:
            _collect_refs_any(item, out)
    elif isinstance(value, Mapping):
        for item in value.values():
            if item is not UNSET:
                _collect_refs_any(item, out)


def to_ir_expr(value: Any) -> dict[str, Any]:
    """Convert an ``Expr`` or liftable Python literal into an ``IrExpr`` dict."""
    if isinstance(value, Expr):
        return value.ir
    if isinstance(value, SpreadItem):
        raise TypeError("Expr.spread(...) can only be used inside Expr.arr(...) or Expr.obj(...)")
    return lift_literal_to_ir(value)


@dataclass(frozen=True)
class SpreadItem(Generic[T]):
    """Symbolic array/object spread wrapper created by ``Expr.spread``."""

    expr: Expr[T]


class Expr(Generic[T]):
    """Typed symbolic expression AST node lowered deterministically to ``IrExpr``."""

    __slots__ = ("ir", "refs")
    __hash__ = None  # type: ignore[assignment]

    def __init__(self, ir: dict[str, Any], refs: Sequence[SchemaType[Any]] = ()) -> None:
        self.ir: dict[str, Any] = ir
        self.refs: list[SchemaType[Any]] = list(refs)

    def __bool__(self) -> NoReturn:
        """Disallow Python truthiness on symbolic expressions."""
        raise TypeError(
            "Symbolic Decl Expr cannot be evaluated as a Python bool; "
            "use '&', '|', '~', or Expr.and_/or_/not_."
        )

    def _bin(self, op: str, rhs: Any) -> Expr[Any]:
        refs: list[SchemaType[Any]] = list(self.refs)
        _collect_refs_any(rhs, refs)
        return Expr({"e": "bin", "op": op, "l": self.ir, "r": to_ir_expr(rhs)}, refs)

    def _rbin(self, op: str, lhs: Any) -> Expr[Any]:
        refs: list[SchemaType[Any]] = []
        _collect_refs_any(lhs, refs)
        refs.extend(self.refs)
        return Expr({"e": "bin", "op": op, "l": to_ir_expr(lhs), "r": self.ir}, refs)

    # Python operator overloads
    def __eq__(self, other: Any) -> Expr[bool]:  # type: ignore[override]
        """Symbolic equality ``==``."""
        return self._bin("==", other)

    def __ne__(self, other: Any) -> Expr[bool]:  # type: ignore[override]
        """Symbolic inequality ``!=``."""
        return self._bin("!=", other)

    def __lt__(self, other: Any) -> Expr[bool]:
        """Symbolic less-than ``<``."""
        return self._bin("<", other)

    def __le__(self, other: Any) -> Expr[bool]:
        """Symbolic less-than-or-equal ``<=``."""
        return self._bin("<=", other)

    def __gt__(self, other: Any) -> Expr[bool]:
        """Symbolic greater-than ``>``."""
        return self._bin(">", other)

    def __ge__(self, other: Any) -> Expr[bool]:
        """Symbolic greater-than-or-equal ``>=``."""
        return self._bin(">=", other)

    def __add__(self, other: Any) -> Expr[Any]:
        """Symbolic addition ``+``."""
        return self._bin("+", other)

    def __radd__(self, other: Any) -> Expr[Any]:
        """Reflected symbolic addition ``+``."""
        return self._rbin("+", other)

    def __sub__(self, other: Any) -> Expr[Any]:
        """Symbolic subtraction ``-``."""
        return self._bin("-", other)

    def __rsub__(self, other: Any) -> Expr[Any]:
        """Reflected symbolic subtraction ``-``."""
        return self._rbin("-", other)

    def __mul__(self, other: Any) -> Expr[Any]:
        """Symbolic multiplication ``*``."""
        return self._bin("*", other)

    def __rmul__(self, other: Any) -> Expr[Any]:
        """Reflected symbolic multiplication ``*``."""
        return self._rbin("*", other)

    def __truediv__(self, other: Any) -> Expr[Any]:
        """Symbolic division ``/``."""
        return self._bin("/", other)

    def __rtruediv__(self, other: Any) -> Expr[Any]:
        """Reflected symbolic division ``/``."""
        return self._rbin("/", other)

    def __mod__(self, other: Any) -> Expr[Any]:
        """Symbolic modulo ``%``."""
        return self._bin("%", other)

    def __rmod__(self, other: Any) -> Expr[Any]:
        """Reflected symbolic modulo ``%``."""
        return self._rbin("%", other)

    def __neg__(self) -> Expr[Any]:
        """Symbolic unary negation ``-``."""
        return Expr({"e": "un", "op": "-", "x": self.ir}, self.refs)

    def __and__(self, other: Any) -> Expr[bool]:
        """Symbolic logical AND ``&&``."""
        return self._bin("&&", other)

    def __rand__(self, other: Any) -> Expr[bool]:
        """Reflected symbolic logical AND ``&&``."""
        return self._rbin("&&", other)

    def __or__(self, other: Any) -> Expr[bool]:
        """Symbolic logical OR ``||``."""
        return self._bin("||", other)

    def __ror__(self, other: Any) -> Expr[bool]:
        """Reflected symbolic logical OR ``||``."""
        return self._rbin("||", other)

    def __invert__(self) -> Expr[bool]:
        """Symbolic logical NOT ``!``."""
        return Expr({"e": "un", "op": "!", "x": self.ir}, self.refs)

    def __getitem__(self, idx: Any) -> Expr[Any]:
        """Symbolic index access ``x[idx]``."""
        return self.at(idx)

    def __getattr__(self, name: str) -> Expr[Any]:
        """Symbolic property access ``x.name``."""
        if name.startswith("_"):
            raise AttributeError(name)
        return self.prop(name)

    # Fluent symbolic methods (cross-language parity + snake_case aliases)
    def eq(self, rhs: Any) -> Expr[bool]:
        """Equality comparison (``==``)."""
        return self._bin("==", rhs)

    def ne(self, rhs: Any) -> Expr[bool]:
        """Inequality comparison (``!=``)."""
        return self._bin("!=", rhs)

    def lt(self, rhs: Any) -> Expr[bool]:
        """Less-than comparison (``<``)."""
        return self._bin("<", rhs)

    def le(self, rhs: Any) -> Expr[bool]:
        """Less-than-or-equal comparison (``<=``)."""
        return self._bin("<=", rhs)

    def gt(self, rhs: Any) -> Expr[bool]:
        """Greater-than comparison (``>``)."""
        return self._bin(">", rhs)

    def ge(self, rhs: Any) -> Expr[bool]:
        """Greater-than-or-equal comparison (``>=``)."""
        return self._bin(">=", rhs)

    def add(self, rhs: Any) -> Expr[Any]:
        """Addition or string concatenation (``+``)."""
        return self._bin("+", rhs)

    def sub(self, rhs: Any) -> Expr[Any]:
        """Subtraction (``-``)."""
        return self._bin("-", rhs)

    def mul(self, rhs: Any) -> Expr[Any]:
        """Multiplication (``*``)."""
        return self._bin("*", rhs)

    def div(self, rhs: Any) -> Expr[Any]:
        """Division (``/``)."""
        return self._bin("/", rhs)

    def mod(self, rhs: Any) -> Expr[Any]:
        """Modulo remainder (``%``)."""
        return self._bin("%", rhs)

    def bit_and(self, rhs: Any) -> Expr[Any]:
        """Bitwise AND (``&``)."""
        return self._bin("&", rhs)

    bitAnd = bit_and

    def bit_or(self, rhs: Any) -> Expr[Any]:
        """Bitwise OR (``|``)."""
        return self._bin("|", rhs)

    bitOr = bit_or

    def bit_xor(self, rhs: Any) -> Expr[Any]:
        """Bitwise XOR (``^``)."""
        return self._bin("^", rhs)

    bitXor = bit_xor

    def shl(self, rhs: Any) -> Expr[Any]:
        """Bitwise left shift (``<<``)."""
        return self._bin("<<", rhs)

    def shr(self, rhs: Any) -> Expr[Any]:
        """Bitwise right shift (``>>``)."""
        return self._bin(">>", rhs)

    def and_(self, rhs: Any) -> Expr[bool]:
        """Logical conjunction (``&&``)."""
        return self._bin("&&", rhs)

    def or_(self, rhs: Any) -> Expr[bool]:
        """Logical disjunction (``||``)."""
        return self._bin("||", rhs)

    def coalesce(self, rhs: Any) -> Expr[Any]:
        """Null/absent coalescing (``??``)."""
        return self._bin("??", rhs)

    def has(self, key: str) -> Expr[bool]:
        """Member/map-key presence check (``x has "key"``)."""
        return self._bin("has", {"e": "lit", "value": {"k": "string", "v": key}})

    def in_(self, container: Any) -> Expr[bool]:
        """Container membership test (``x in container``)."""
        return self._bin("in", container)

    def matches(self, pattern: str | Expr[Any]) -> Expr[bool]:
        """Portable anchored regex match (``x matches /.../``)."""
        if isinstance(pattern, Expr):
            p_ir = pattern.ir
            p_refs = list(pattern.refs)
        else:
            p_ir = {"e": "pattern", "re": pattern}
            p_refs = []
        return Expr({"e": "bin", "op": "matches", "l": self.ir, "r": p_ir}, [*self.refs, *p_refs])

    def not_(self) -> Expr[bool]:
        """Logical negation (``!x``)."""
        return Expr({"e": "un", "op": "!", "x": self.ir}, self.refs)

    def neg(self) -> Expr[Any]:
        """Arithmetic negation (``-x``)."""
        return Expr({"e": "un", "op": "-", "x": self.ir}, self.refs)

    def bit_not(self) -> Expr[Any]:
        """Bitwise NOT (``~x``)."""
        return Expr({"e": "un", "op": "~", "x": self.ir}, self.refs)

    bitNot = bit_not

    def prop(self, name: str) -> Expr[Any]:
        """Record member access (``x.name``)."""
        return Expr({"e": "member", "x": self.ir, "name": name}, self.refs)

    def opt_prop(self, name: str) -> Expr[Any]:
        """Optional-safe member access (``x?.name``)."""
        return Expr({"e": "member", "x": self.ir, "name": name, "safe": True}, self.refs)

    optProp = opt_prop

    def at(self, idx: Any) -> Expr[Any]:
        """Array/map indexing (``x[idx]``)."""
        i_refs: list[SchemaType[Any]] = []
        _collect_refs_any(idx, i_refs)
        return Expr({"e": "index", "x": self.ir, "i": to_ir_expr(idx)}, [*self.refs, *i_refs])

    def with_(self, patch: Mapping[str, Any] | Expr[Any]) -> Expr[T]:
        """Immutable record update (``x with { ... }``)."""
        if isinstance(patch, Expr):
            p_ir = patch.ir
            p_refs = list(patch.refs)
        else:
            p_ir, p_refs = _to_obj_ir_and_refs(patch)
        return Expr({"e": "with", "base": self.ir, "patch": p_ir}, [*self.refs, *p_refs])

    def if_then_else(self, then_expr: Any, else_expr: Any) -> Expr[Any]:
        """Conditional expression (``if self then then_expr else else_expr``)."""
        return _expr_if(self, then_expr, else_expr)

    ifThenElse = if_then_else

    def select(
        self,
        project: Callable[[Expr[Any]], Any] | Expr[Any],
        *,
        where: Callable[[Expr[Any]], Any] | Expr[Any] | None = None,
        as_: str | None = None,
    ) -> Expr[list[Any]]:
        """List comprehension ``[project(s) for s in self if where(s)]``."""
        extra_refs: list[SchemaType[Any]] = list(self.refs)
        filters: list[dict[str, Any]] = []

        def build(v: str) -> dict[str, Any]:
            sym: Expr[Any] = Expr({"e": "name", "name": v})
            if where is not None:
                w_res = where(sym) if callable(where) else where
                _collect_refs_any(w_res, extra_refs)
                filters.append(to_ir_expr(w_res))
            p_res = project(sym) if callable(project) else project
            _collect_refs_any(p_res, extra_refs)
            return to_ir_expr(p_res)

        param, head_ir = _with_binder(as_, build)
        return Expr(
            {
                "e": "comp",
                "head": head_ir,
                "clauses": [{"v": param, "iter": self.ir, "filters": filters}],
            },
            extra_refs,
        )

    def to_map(
        self,
        key_fn: Callable[[Expr[Any]], Any] | Expr[Any],
        val_fn: Callable[[Expr[Any]], Any] | Expr[Any],
        *,
        where: Callable[[Expr[Any]], Any] | Expr[Any] | None = None,
        as_: str | None = None,
    ) -> Expr[dict[str, Any]]:
        """Map comprehension ``{ key_fn(s): val_fn(s) for s in self if where(s) }``."""
        extra_refs: list[SchemaType[Any]] = list(self.refs)
        filters: list[dict[str, Any]] = []
        key_ir: dict[str, Any] = {"e": "lit", "value": {"k": "string", "v": ""}}

        def build(v: str) -> dict[str, Any]:
            nonlocal key_ir
            sym: Expr[Any] = Expr({"e": "name", "name": v})
            if where is not None:
                w_res = where(sym) if callable(where) else where
                _collect_refs_any(w_res, extra_refs)
                filters.append(to_ir_expr(w_res))
            k_res = key_fn(sym) if callable(key_fn) else key_fn
            v_res = val_fn(sym) if callable(val_fn) else val_fn
            _collect_refs_any(k_res, extra_refs)
            _collect_refs_any(v_res, extra_refs)
            key_ir = to_ir_expr(k_res)
            return to_ir_expr(v_res)

        param, val_ir = _with_binder(as_, build)
        return Expr(
            {
                "e": "mapcomp",
                "key": key_ir,
                "val": val_ir,
                "clauses": [{"v": param, "iter": self.ir, "filters": filters}],
            },
            extra_refs,
        )

    toMap = to_map

    # Static constructors matching TypeScript Expr.* & Python snake_case
    @staticmethod
    def lit(val: Any) -> Expr[Any]:
        """Build a scalar literal expression."""
        return Expr({"e": "lit", "value": _lift_scalar_ir(val)})

    @staticmethod
    def int(val: _Int) -> Expr[_Int]:
        """Build an arbitrary-precision integer literal expression."""
        if isinstance(val, _Bool) or not isinstance(val, _Int):
            raise TypeError(f"Expr.int expects int, got {type(val).__name__}")
        return Expr({"e": "lit", "value": {"k": "int", "v": str(val)}})

    @staticmethod
    def float(val: _Float | _Int) -> Expr[_Float]:
        """Build a finite float literal expression."""
        if isinstance(val, _Bool) or not isinstance(val, (_Int, _Float)):
            raise TypeError(f"Expr.float expects float, got {type(val).__name__}")
        fval = float(val)
        if not math.isfinite(fval):
            raise ValueError(f"Expr.float expects finite number, got {val!r}")
        return Expr({"e": "lit", "value": {"k": "float", "v": canonical_float(fval)}})

    @staticmethod
    def str(val: _Str) -> Expr[_Str]:
        """Build a string literal expression."""
        return Expr({"e": "lit", "value": {"k": "string", "v": str(val)}})

    string = str

    @staticmethod
    def bool(val: _Bool) -> Expr[_Bool]:
        """Build a boolean literal expression."""
        return Expr({"e": "lit", "value": {"k": "bool", "v": bool(val)}})

    @staticmethod
    def null() -> Expr[None]:
        """Build a null literal expression."""
        return Expr({"e": "lit", "value": {"k": "null"}})

    @staticmethod
    def qty(num: _Float | _Int | _Str, unit: _Str) -> Expr[QuantityValue]:
        """Build a unit quantity expression ``<num><unit>``."""
        if isinstance(num, str):
            parsed = float(num)
            if not math.isfinite(parsed):
                raise ValueError(f"Expr.qty expects finite number, got {num!r}")
            num_lex = canonical_float(parsed)
        else:
            fval = float(num)
            if not math.isfinite(fval):
                raise ValueError(f"Expr.qty expects finite number, got {num!r}")
            num_lex = canonical_float(fval)
        return Expr({"e": "quantity", "num": num_lex, "unit": unit})

    quantity = qty

    @staticmethod
    def pattern(re_src: _Str) -> Expr[Any]:
        """Build a portable regex pattern expression."""
        return Expr({"e": "pattern", "re": re_src})

    @staticmethod
    def var(name: _Str) -> Expr[Any]:
        """Build an identifier expression referencing a member, binding, or declaration."""
        return Expr({"e": "name", "name": name})

    name = var

    @staticmethod
    def from_ir(ir: dict[_Str, Any]) -> Expr[Any]:
        """Wrap a raw ``IrExpr`` dict in an ``Expr``."""
        return Expr(ir)

    fromIr = from_ir

    @staticmethod
    def spread(expr: Expr[Any]) -> SpreadItem[Any]:
        """Wrap an expression for spreading into ``Expr.arr`` or ``Expr.obj``."""
        return SpreadItem(expr=expr)

    @staticmethod
    def arr(*items: Any) -> Expr[list[Any]]:
        """Build an array expression supporting ``Expr.spread(...)`` elements."""
        refs: list[SchemaType[Any]] = []
        ir_items: list[dict[_Str, Any]] = []
        for item in items:
            if isinstance(item, SpreadItem):
                refs.extend(item.expr.refs)
                ir_items.append({"spread": True, "expr": item.expr.ir})
            else:
                _collect_refs_any(item, refs)
                ir_items.append({"spread": False, "expr": to_ir_expr(item)})
        return Expr({"e": "arr", "items": ir_items}, refs)

    array = arr

    @staticmethod
    def obj(
        entries: Mapping[_Str, Any], spreads: Sequence[SpreadItem[Any]] = ()
    ) -> Expr[dict[_Str, Any]]:
        """Build a record/object literal expression with optional spreads."""
        ir_expr, refs = _to_obj_ir_and_refs(entries, spreads)
        return Expr(ir_expr, refs)

    object = obj

    @staticmethod
    def if_(cond: Any, then_expr: Any, else_expr: Any) -> Expr[Any]:
        """Build a conditional expression ``if cond then then_expr else else_expr``."""
        return _expr_if(cond, then_expr, else_expr)

    cond = if_

    @staticmethod
    def let_(
        bindings: Mapping[_Str, Any], body: Callable[[dict[_Str, Expr[Any]]], Any]
    ) -> Expr[Any]:
        """Build a lexical binding encoded as a hygienic immediate lambda application."""
        refs: list[SchemaType[Any]] = []
        params: list[_Str] = []
        args: list[dict[_Str, Any]] = []
        bound_vars: dict[_Str, Expr[Any]] = {}
        for k, v in bindings.items():
            params.append(k)
            _collect_refs_any(v, refs)
            args.append(to_ir_expr(v))
            bound_vars[k] = Expr({"e": "name", "name": k})
        res = body(bound_vars)
        _collect_refs_any(res, refs)
        return Expr(
            {
                "e": "call",
                "fn": {"e": "lambda", "params": params, "body": to_ir_expr(res)},
                "args": args,
            },
            refs,
        )

    @staticmethod
    def fn(fn: Callable[..., Any], *, params: Sequence[_Str] | None = None) -> Expr[Any]:
        """Build a lambda expression ``(params) => body`` with hygienic binders."""
        refs: list[SchemaType[Any]] = []
        if params is not None and len(params) > 0:
            syms: list[Expr[Any]] = [Expr({"e": "name", "name": p}) for p in params]
            res = fn(*syms)
            _collect_refs_any(res, refs)
            return Expr({"e": "lambda", "params": list(params), "body": to_ir_expr(res)}, refs)
        arity = len(inspect.signature(fn).parameters)
        if arity == 2:
            return _lambda2(fn)
        return _lambda1(fn)

    @staticmethod
    def call(fn: Expr[Any], *args: Any) -> Expr[Any]:
        """Build a function call expression ``fn(args...)``."""
        refs = list(fn.refs)
        ir_args: list[dict[_Str, Any]] = []
        for a in args:
            _collect_refs_any(a, refs)
            ir_args.append(to_ir_expr(a))
        return Expr({"e": "call", "fn": fn.ir, "args": ir_args}, refs)

    @staticmethod
    def arm(
        arm_type: SchemaType[Any] | _Str,
        body: Callable[[Expr[Any]], Any] | Any,
        *,
        as_name: _Str | None = None,
    ) -> dict[_Str, Any]:
        """Build a typed ``Expr.match`` arm descriptor."""
        refs = [] if isinstance(arm_type, str) else [arm_type]
        return {"type": arm_type, "as": as_name, "body": body, "refs": refs}

    @staticmethod
    def otherwise(
        body: Callable[[Expr[Any]], Any] | Any,
        *,
        as_name: _Str | None = None,
    ) -> dict[_Str, Any]:
        """Build a wildcard fallback ``Expr.match`` arm descriptor."""
        return {"as": as_name, "body": body}

    @staticmethod
    def match(subject: Any, arms: Sequence[Mapping[_Str, Any]]) -> Expr[Any]:
        """Build a type-pattern ``match`` expression across typed or wildcard arms."""
        refs: list[SchemaType[Any]] = []
        _collect_refs_any(subject, refs)
        ir_arms: list[dict[_Str, Any]] = []
        for arm_spec in arms:
            arm_type = arm_spec.get("type")
            as_name = arm_spec.get("as")
            body_fn = arm_spec["body"]
            arm_refs = arm_spec.get("refs") or ()
            refs.extend(arm_refs)
            ty_ir: dict[_Str, Any] | None = None
            if isinstance(arm_type, SchemaType):
                refs.append(arm_type)
                arm_name = arm_type.meta.get("name")
                ty_ir = (
                    {"k": "named", "name": arm_name, "args": []} if arm_name else dict(arm_type.ir)
                )
            elif isinstance(arm_type, str):
                ty_ir = {"k": "named", "name": arm_type, "args": []}

            def build_arm(v: _Str, bfn: Any = body_fn) -> dict[_Str, Any]:
                sym: Expr[Any] = Expr({"e": "name", "name": v})
                res = bfn(sym) if callable(bfn) else bfn
                _collect_refs_any(res, refs)
                return to_ir_expr(res)

            param, body_ir = _with_binder(as_name, build_arm)
            arm_obj: dict[_Str, Any] = {"v": param}
            if ty_ir is not None:
                arm_obj["type"] = ty_ir
            arm_obj["body"] = body_ir
            ir_arms.append(arm_obj)
        return Expr({"e": "match", "subject": to_ir_expr(subject), "arms": ir_arms}, refs)

    @staticmethod
    def all(xs: Any, pred: Callable[[Expr[Any]], Any], *, as_: _Str | None = None) -> Expr[_Bool]:
        """Universal quantifier shorthand lowering to ``std.array.all``."""
        return _std_call("array", "all", [xs, _lambda1(pred, as_)])

    forall = all

    @staticmethod
    def any(xs: Any, pred: Callable[[Expr[Any]], Any], *, as_: _Str | None = None) -> Expr[_Bool]:
        """Existential quantifier shorthand lowering to ``std.array.any``."""
        return _std_call("array", "any", [xs, _lambda1(pred, as_)])

    exists = any

    @staticmethod
    def comp(
        clauses: Sequence[Mapping[_Str, Any]],
        head: Callable[[dict[_Str, Expr[Any]]], Any] | Any,
    ) -> Expr[list[Any]]:
        """Build a multi-clause list comprehension ``[head for v in iter if ...]``."""
        refs: list[SchemaType[Any]] = []
        env_syms: dict[_Str, Expr[Any]] = {}
        ir_clauses: list[dict[_Str, Any]] = []
        for cl in clauses:
            vname = str(cl.get("as") or cl.get("v"))
            it_expr = cl["iter"]
            _collect_refs_any(it_expr, refs)
            sym: Expr[Any] = Expr({"e": "name", "name": vname})
            env_syms[vname] = sym
            filters_ir: list[dict[_Str, Any]] = []
            for f in cl.get("filters") or cl.get("where") or ():
                f_res = f(sym, env_syms) if callable(f) else f
                _collect_refs_any(f_res, refs)
                filters_ir.append(to_ir_expr(f_res))
            ir_clauses.append({"v": vname, "iter": to_ir_expr(it_expr), "filters": filters_ir})
        h_res = head(env_syms) if callable(head) else head
        _collect_refs_any(h_res, refs)
        return Expr({"e": "comp", "head": to_ir_expr(h_res), "clauses": ir_clauses}, refs)

    @staticmethod
    def map_comp(
        clauses: Sequence[Mapping[_Str, Any]],
        key_fn: Callable[[dict[_Str, Expr[Any]]], Any] | Any,
        val_fn: Callable[[dict[_Str, Expr[Any]]], Any] | Any,
    ) -> Expr[dict[_Str, Any]]:
        """Build a multi-clause map comprehension ``{ k: v for ... if ... }``."""
        refs: list[SchemaType[Any]] = []
        env_syms: dict[_Str, Expr[Any]] = {}
        ir_clauses: list[dict[_Str, Any]] = []
        for cl in clauses:
            vname = str(cl.get("as") or cl.get("v"))
            it_expr = cl["iter"]
            _collect_refs_any(it_expr, refs)
            sym: Expr[Any] = Expr({"e": "name", "name": vname})
            env_syms[vname] = sym
            filters_ir: list[dict[_Str, Any]] = []
            for f in cl.get("filters") or cl.get("where") or ():
                f_res = f(sym, env_syms) if callable(f) else f
                _collect_refs_any(f_res, refs)
                filters_ir.append(to_ir_expr(f_res))
            ir_clauses.append({"v": vname, "iter": to_ir_expr(it_expr), "filters": filters_ir})
        k_res = key_fn(env_syms) if callable(key_fn) else key_fn
        v_res = val_fn(env_syms) if callable(val_fn) else val_fn
        _collect_refs_any(k_res, refs)
        _collect_refs_any(v_res, refs)
        return Expr(
            {
                "e": "mapcomp",
                "key": to_ir_expr(k_res),
                "val": to_ir_expr(v_res),
                "clauses": ir_clauses,
            },
            refs,
        )

    mapComp = map_comp


SchemaExpr = Expr


class FieldProxy:
    """Symbolic field proxy where ``F.x`` yields ``Expr({'e': 'name', 'name': 'x'})``."""

    def __getattr__(self, name: str) -> Expr[Any]:
        """Resolve attribute access ``F.x`` into a symbolic identifier expression."""
        if name.startswith("_"):
            raise AttributeError(name)
        return Expr({"e": "name", "name": name})

    def __getitem__(self, name: str) -> Expr[Any]:
        """Resolve item access ``F['x']`` into a symbolic identifier expression."""
        return Expr({"e": "name", "name": name})

    def var(self, name: str) -> Expr[Any]:
        """Build an identifier expression by explicit string name."""
        return Expr({"e": "name", "name": name})


F = FieldProxy()


def _expr_if(cond: Any, then_expr: Any, else_expr: Any) -> Expr[Any]:
    refs: list[SchemaType[Any]] = []
    _collect_refs_any(cond, refs)
    _collect_refs_any(then_expr, refs)
    _collect_refs_any(else_expr, refs)
    return Expr(
        {"e": "if", "c": to_ir_expr(cond), "t": to_ir_expr(then_expr), "f": to_ir_expr(else_expr)},
        refs,
    )


def _to_obj_ir_and_refs(
    entries: Mapping[str, Any], spreads: Sequence[SpreadItem[Any]] = ()
) -> tuple[dict[str, Any], list[SchemaType[Any]]]:
    refs: list[SchemaType[Any]] = []
    ir_entries: list[dict[str, Any]] = []
    for sp in spreads:
        refs.extend(sp.expr.refs)
        ir_entries.append({"kind": "spread", "expr": sp.expr.ir})
    for key, val in entries.items():
        if val is UNSET:
            continue
        _collect_refs_any(val, refs)
        ir_entries.append({"kind": "kv", "key": key, "val": to_ir_expr(val)})
    return {"e": "obj", "entries": ir_entries}, refs


def _std_member(ns: str, fn_name: str) -> dict[str, Any]:
    return {
        "e": "member",
        "x": {"e": "member", "x": {"e": "name", "name": "std"}, "name": ns},
        "name": fn_name,
    }


def _std_call(ns: str, fn_name: str, args: Sequence[Any]) -> Expr[Any]:
    refs: list[SchemaType[Any]] = []
    ir_args: list[dict[str, Any]] = []
    for a in args:
        _collect_refs_any(a, refs)
        ir_args.append(to_ir_expr(a))
    return Expr({"e": "call", "fn": _std_member(ns, fn_name), "args": ir_args}, refs)


def _lambda1(fn: Callable[[Expr[Any]], Any] | Expr[Any], as_name: str | None = None) -> Expr[Any]:
    if isinstance(fn, Expr) and not callable(fn):
        return fn
    refs: list[SchemaType[Any]] = []

    def build(v: str) -> dict[str, Any]:
        res = fn(Expr({"e": "name", "name": v}))
        _collect_refs_any(res, refs)
        return to_ir_expr(res)

    param, body = _with_binder(as_name, build)
    return Expr({"e": "lambda", "params": [param], "body": body}, refs)


def _lambda2(fn: Callable[[Expr[Any], Expr[Any]], Any]) -> Expr[Any]:
    global _binder_depth
    refs: list[SchemaType[Any]] = []
    p1 = f"_v{_binder_depth}"
    p2 = f"_v{_binder_depth + 1}"
    _binder_depth += 2
    try:
        res = fn(Expr({"e": "name", "name": p1}), Expr({"e": "name", "name": p2}))
        _collect_refs_any(res, refs)
        body = to_ir_expr(res)
    finally:
        _binder_depth -= 2
    return Expr({"e": "lambda", "params": [p1, p2], "body": body}, refs)


def tpl(*parts: Any) -> Expr[str]:
    """Build a Decl template string expression ``tpl(F.name, ":", F.port)``."""
    ir_parts: list[dict[str, Any]] = []
    refs: list[SchemaType[Any]] = []
    for part in parts:
        if isinstance(part, str):
            if part == "":
                continue
            if ir_parts and ir_parts[-1]["k"] == "text":
                ir_parts[-1]["v"] = str(ir_parts[-1]["v"]) + part
            else:
                ir_parts.append({"k": "text", "v": part})
        elif isinstance(part, Expr):
            refs.extend(part.refs)
            ir_parts.append({"k": "expr", "expr": part.ir})
        else:
            _collect_refs_any(part, refs)
            ir_parts.append({"k": "expr", "expr": to_ir_expr(part)})
    return Expr({"e": "template", "parts": ir_parts}, refs)


class _CtxNamespace:
    """Decl context expressions (``$this``, ``$parent``, ``$root``, ``$key``, ``$path``)."""

    @property
    def this(self) -> Expr[Any]:
        """Current instance context (``$this``)."""
        return Expr({"e": "ctx", "name": "$this"})

    @property
    def parent(self) -> Expr[Any]:
        """Enclosing parent instance context (``$parent``)."""
        return Expr({"e": "ctx", "name": "$parent"})

    @property
    def root(self) -> Expr[Any]:
        """Document root context (``$root``)."""
        return Expr({"e": "ctx", "name": "$root"})

    @property
    def key(self) -> Expr[str]:
        """Enclosing map key context (``$key``)."""
        return Expr({"e": "ctx", "name": "$key"})

    @property
    def path(self) -> Expr[str]:
        """Current canonical path string context (``$path``)."""
        return Expr({"e": "ctx", "name": "$path"})

    def referrers(self, target_type: SchemaType[Any] | str, member: str) -> Expr[list[Any]]:
        """Reverse reference query ``$referrers(Type, member)``."""
        if isinstance(target_type, str):
            return Expr({"e": "referrers", "type": target_type, "member": member})
        name = str(target_type.meta.get("name") or target_type.meta.get("ref_target_name") or "")
        if not name:
            raise ValueError(
                "ctx.referrers expects a type name string or a named SchemaType; "
                "pass type name in TypeCompiler"
            )
        return Expr({"e": "referrers", "type": name, "member": member}, [target_type])


ctx = _CtxNamespace()


class _StdArrayNs:
    def count(self, xs: Any) -> Expr[int]:
        return _std_call("array", "count", [xs])

    def all(
        self, xs: Any, pred: Callable[[Expr[Any]], Any] | Expr[Any], *, as_: str | None = None
    ) -> Expr[bool]:
        return _std_call("array", "all", [xs, _lambda1(pred, as_)])

    def any(
        self, xs: Any, pred: Callable[[Expr[Any]], Any] | Expr[Any], *, as_: str | None = None
    ) -> Expr[bool]:
        return _std_call("array", "any", [xs, _lambda1(pred, as_)])

    def filter(
        self, xs: Any, pred: Callable[[Expr[Any]], Any] | Expr[Any], *, as_: str | None = None
    ) -> Expr[list[Any]]:
        return _std_call("array", "filter", [xs, _lambda1(pred, as_)])

    def all_distinct(self, xs: Any) -> Expr[bool]:
        return _std_call("array", "all_distinct", [xs])

    allDistinct = all_distinct

    def sum(self, xs: Any) -> Expr[Any]:
        return _std_call("array", "sum", [xs])

    def fold(
        self, xs: Any, init: Any, fn: Callable[[Expr[Any], Expr[Any]], Any] | Expr[Any]
    ) -> Expr[Any]:
        fn_expr = fn if isinstance(fn, Expr) else _lambda2(fn)
        return _std_call("array", "fold", [xs, init, fn_expr])

    def sort(self, xs: Any) -> Expr[list[Any]]:
        return _std_call("array", "sort", [xs])

    def sort_by(
        self, xs: Any, key_fn: Callable[[Expr[Any]], Any] | Expr[Any], *, as_: str | None = None
    ) -> Expr[list[Any]]:
        return _std_call("array", "sort_by", [xs, _lambda1(key_fn, as_)])

    sortBy = sort_by

    def unique(self, xs: Any) -> Expr[list[Any]]:
        return _std_call("array", "unique", [xs])

    def reverse(self, xs: Any) -> Expr[list[Any]]:
        return _std_call("array", "reverse", [xs])


class _StdStringNs:
    def length(self, s: Any) -> Expr[int]:
        return _std_call("string", "length", [s])

    def of(self, v: Any) -> Expr[str]:
        return _std_call("string", "of", [v])

    def join(self, xs: Any, sep: Any) -> Expr[str]:
        return _std_call("string", "join", [xs, sep])

    def starts_with(self, s: Any, prefix: Any) -> Expr[bool]:
        return _std_call("string", "starts_with", [s, prefix])

    startsWith = starts_with

    def ends_with(self, s: Any, suffix: Any) -> Expr[bool]:
        return _std_call("string", "ends_with", [s, suffix])

    endsWith = ends_with

    def contains(self, s: Any, substr: Any) -> Expr[bool]:
        return _std_call("string", "contains", [s, substr])

    def split(self, s: Any, sep: Any) -> Expr[list[str]]:
        return _std_call("string", "split", [s, sep])


class _StdMapNs:
    def keys(self, m: Any) -> Expr[list[str]]:
        return _std_call("map", "keys", [m])

    def values(self, m: Any) -> Expr[list[Any]]:
        return _std_call("map", "values", [m])

    def entries(self, m: Any) -> Expr[list[dict[str, Any]]]:
        return _std_call("map", "entries", [m])


class _StdMathNs:
    def abs(self, x: Any) -> Expr[Any]:
        return _std_call("math", "abs", [x])

    def min(self, a: Any, b: Any) -> Expr[Any]:
        return _std_call("math", "min", [a, b])

    def max(self, a: Any, b: Any) -> Expr[Any]:
        return _std_call("math", "max", [a, b])

    def clog2(self, n: Any) -> Expr[int]:
        return _std_call("math", "clog2", [n])

    def floor(self, x: Any) -> Expr[int]:
        return _std_call("math", "floor", [x])

    def ceil(self, x: Any) -> Expr[int]:
        return _std_call("math", "ceil", [x])

    def round(self, x: Any) -> Expr[int]:
        return _std_call("math", "round", [x])


class _StdIntNs:
    def of(self, x: Any) -> Expr[int]:
        return _std_call("int", "of", [x])

    def at_least(self, n: Any) -> Expr[Any]:
        return _std_call("int", "at_least", [n])

    atLeast = at_least

    def at_most(self, n: Any) -> Expr[Any]:
        return _std_call("int", "at_most", [n])

    atMost = at_most


class _StdFloatNs:
    def of(self, x: Any) -> Expr[float]:
        return _std_call("float", "of", [x])


class _StdObjectNs:
    def merge(self, a: Any, b: Any) -> Expr[dict[str, Any]]:
        return _std_call("object", "merge", [a, b])


class _StdRefNs:
    def path(self, r: Any) -> Expr[str]:
        return _std_call("ref", "path", [r])


class _StdNamespace:
    """Symbolic wrappers for Decl's standard library (``std.*``)."""

    array = _StdArrayNs()
    string = _StdStringNs()
    str = string
    map = _StdMapNs()
    math = _StdMathNs()
    int = _StdIntNs()
    float = _StdFloatNs()
    object = _StdObjectNs()
    ref = _StdRefNs()


std = _StdNamespace()


# ---------------- Diagnostic, Assert & When ----------------


@dataclass(frozen=True)
class DiagnosticCallTail:
    """Invocation of a declared ``DiagnosticDef`` usable inside ``Assert(..., diag=...)``."""

    definition: DiagnosticDef
    args: list[Expr[Any]]


class DiagnosticDef:
    """Declared diagnostic template definition callable to instantiate an ``else`` tail."""

    def __init__(
        self,
        diag_name: str,
        params: list[tuple[str, SchemaType[Any]]],
        severity: Literal["error", "warn", "info"],
        template: list[dict[str, Any]],
        refs: list[SchemaType[Any]],
    ) -> None:
        self.diag_name = diag_name
        self.params = params
        self.severity = severity
        self.template = template
        self.refs = refs

    def __call__(self, *args: Any) -> DiagnosticCallTail:
        """Instantiate this diagnostic with symbolic or literal argument values."""
        expr_args = [a if isinstance(a, Expr) else Expr(to_ir_expr(a)) for a in args]
        return DiagnosticCallTail(definition=self, args=expr_args)


def Diagnostic(
    name: str,
    params: Sequence[tuple[str, SchemaType[Any]] | Mapping[str, Any]],
    *,
    severity: Literal["error", "warn", "info"] = "error",
    message: Callable[..., Expr[str]] | Expr[str] | str,
) -> DiagnosticDef:
    """Define a reusable parameterized Decl ``diagnostic`` declaration."""
    norm_params: list[tuple[str, SchemaType[Any]]] = []
    param_map: dict[str, Expr[Any]] = {}
    refs: list[SchemaType[Any]] = []
    for item in params:
        if isinstance(item, tuple):
            pname, ptype = item
        else:
            pname, ptype = str(item["name"]), item["type"]
        norm_params.append((pname, ptype))
        refs.append(ptype)
        param_map[pname] = Expr({"e": "name", "name": pname})

    if callable(message):
        sig = inspect.signature(message)
        param_names = list(sig.parameters)
        if len(param_names) == 0:
            msg_expr = message()
        elif len(param_names) == 1:
            p0 = param_names[0]
            if p0 in param_map:
                msg_expr = message(param_map[p0])
            elif p0 not in ("p", "params", "params_obj", "args") and len(norm_params) == 1:
                msg_expr = message(param_map[norm_params[0][0]])
            else:
                msg_expr = message(_ParamScope(param_map))
        else:
            msg_expr = message(*(param_map[pname] for pname, _ in norm_params))
    elif isinstance(message, Expr):
        msg_expr = message
    else:
        msg_expr = tpl(str(message))

    if isinstance(msg_expr, Expr) and msg_expr.ir.get("e") == "template":
        template = list(msg_expr.ir["parts"])
        refs.extend(msg_expr.refs)
    elif isinstance(msg_expr, Expr):
        template = [{"k": "expr", "expr": msg_expr.ir}]
        refs.extend(msg_expr.refs)
    else:
        template = [{"k": "text", "v": str(msg_expr)}]

    return DiagnosticDef(
        diag_name=name, params=norm_params, severity=severity, template=template, refs=refs
    )


class _ParamScope:
    def __init__(self, mapping: dict[str, Expr[Any]]) -> None:
        self._mapping = mapping

    def __getattr__(self, name: str) -> Expr[Any]:
        if name in self._mapping:
            return self._mapping[name]
        raise AttributeError(name)

    def __getitem__(self, name: str) -> Expr[Any]:
        return self._mapping[name]


@dataclass(frozen=True)
class AssertRule:
    """Constraint rule declaration for ``Type.Object`` or ``When``."""

    name: str
    cond: Expr[bool]
    tail: dict[str, Any] | None
    diag_refs: list[DiagnosticDef]
    refs: list[SchemaType[Any]]


def Assert(
    name: str,
    cond: Expr[bool] | bool,
    message: Expr[str] | str | None = None,
    *,
    severity: Literal["error", "warn", "info"] = "error",
    diag: DiagnosticCallTail | None = None,
) -> AssertRule:
    """Construct a record constraint ``assert <name>: <cond> [else ...]``."""
    cond_expr = cond if isinstance(cond, Expr) else Expr.bool(bool(cond))
    refs: list[SchemaType[Any]] = list(cond_expr.refs)
    diag_refs: list[DiagnosticDef] = []
    tail: dict[str, Any] | None = None
    if diag is not None:
        diag_refs.append(diag.definition)
        refs.extend(diag.definition.refs)
        for a in diag.args:
            refs.extend(a.refs)
        tail = {"t": "ref", "name": diag.definition.diag_name, "args": [a.ir for a in diag.args]}
    elif message is not None:
        if isinstance(message, Expr):
            refs.extend(message.refs)
            if message.ir.get("e") == "template":
                parts = list(message.ir["parts"])
            else:
                parts = [{"k": "expr", "expr": message.ir}]
        else:
            parts = [{"k": "text", "v": str(message)}] if message != "" else []
        tail = {"t": "inline", "severity": severity, "template": parts}
    return AssertRule(name=name, cond=cond_expr, tail=tail, diag_refs=diag_refs, refs=refs)


@dataclass(frozen=True)
class WhenRule:
    """Conditional block ``when (<cond>) { ... }`` for ``Type.Object``."""

    cond: Expr[bool]
    members: list[dict[str, Any]]
    diag_refs: list[DiagnosticDef]
    refs: list[SchemaType[Any]]


def _extract_rules(
    rules: (
        Callable[[Any], Mapping[str, Any]]
        | Mapping[str, Any]
        | Sequence[AssertRule | WhenRule]
        | None
    ),
    prop_names: Sequence[str],
    *,
    derived: Mapping[str, Any] | None = None,
    asserts: Sequence[AssertRule] | None = None,
    when: Sequence[WhenRule] | None = None,
    hidden: Mapping[str, Any] | None = None,
    context: Mapping[str, SchemaType[Any]] | None = None,
) -> tuple[
    list[dict[str, Any]],
    dict[str, SchemaType[Any]],
    list[DiagnosticDef],
    list[SchemaType[Any]],
]:
    spec: dict[str, Any] = {}
    if callable(rules):
        scope = _SchemaScopeProxy(prop_names)
        spec = dict(rules(scope))
    elif isinstance(rules, Sequence) and not isinstance(rules, (str, bytes)):
        seq_asserts: list[AssertRule] = []
        seq_when: list[WhenRule] = []
        for item in rules:
            if isinstance(item, AssertRule):
                seq_asserts.append(item)
            elif isinstance(item, WhenRule):
                seq_when.append(item)
            else:
                raise TypeError(f"Expected AssertRule or WhenRule in rule sequence, got {item!r}")
        if seq_asserts:
            spec["asserts"] = seq_asserts
        if seq_when:
            spec["when"] = seq_when
    elif rules is not None:
        spec = dict(rules)
    if derived is not None:
        spec["derived"] = {**(spec.get("derived") or {}), **derived}
    if asserts is not None:
        spec["asserts"] = [*list(spec.get("asserts") or ()), *asserts]
    if when is not None:
        spec["when"] = [*list(spec.get("when") or ()), *when]
    if hidden is not None:
        spec["hidden"] = {**(spec.get("hidden") or {}), **hidden}
    if context is not None:
        spec["context"] = {**(spec.get("context") or {}), **context}

    members: list[dict[str, Any]] = []
    derived_types: dict[str, SchemaType[Any]] = {}
    diag_refs: list[DiagnosticDef] = []
    refs: list[SchemaType[Any]] = []

    for var_name, c_type in (spec.get("context") or {}).items():
        refs.append(c_type)
        members.append({"m": "context", "variable": var_name, "type": dict(c_type.ir)})

    for d_name, d_spec in (spec.get("derived") or {}).items():
        if isinstance(d_spec, tuple) and len(d_spec) == 2:
            d_type, d_expr_raw = d_spec
            derived_types[d_name] = d_type
            refs.append(d_type)
            _collect_refs_any(d_expr_raw, refs)
            members.append(
                {
                    "m": "derived",
                    "name": d_name,
                    "type": dict(d_type.ir),
                    "expr": to_ir_expr(d_expr_raw),
                }
            )
        else:
            _collect_refs_any(d_spec, refs)
            members.append({"m": "derived", "name": d_name, "expr": to_ir_expr(d_spec)})

    for h_name, h_spec in (spec.get("hidden") or {}).items():
        if isinstance(h_spec, tuple) and len(h_spec) == 2:
            h_type, h_expr_raw = h_spec
            refs.append(h_type)
            _collect_refs_any(h_expr_raw, refs)
            members.append(
                {
                    "m": "hidden",
                    "name": h_name,
                    "type": dict(h_type.ir),
                    "expr": to_ir_expr(h_expr_raw),
                }
            )
        else:
            _collect_refs_any(h_spec, refs)
            members.append({"m": "hidden", "name": h_name, "expr": to_ir_expr(h_spec)})

    for a in spec.get("asserts") or ():
        diag_refs.extend(a.diag_refs)
        refs.extend(a.refs)
        entry: dict[str, Any] = {"m": "assert", "name": a.name, "cond": a.cond.ir}
        if a.tail is not None:
            entry["tail"] = a.tail
        members.append(entry)

    for w in spec.get("when") or ():
        diag_refs.extend(w.diag_refs)
        refs.extend(w.refs)
        members.append({"m": "when", "cond": w.cond.ir, "body": w.members})

    return members, derived_types, diag_refs, refs


def When(
    cond: Expr[bool] | bool,
    rules: (
        Callable[[Any], Mapping[str, Any]]
        | Mapping[str, Any]
        | Sequence[AssertRule | WhenRule]
        | None
    ) = None,
    *,
    derived: Mapping[str, Any] | None = None,
    asserts: Sequence[AssertRule] | None = None,
    when: Sequence[WhenRule] | None = None,
    hidden: Mapping[str, Any] | None = None,
    context: Mapping[str, SchemaType[Any]] | None = None,
) -> WhenRule:
    """Construct a conditional ``when (<cond>) { ... }`` block."""
    cond_expr = cond if isinstance(cond, Expr) else Expr.bool(bool(cond))
    members, _dt, diag_refs, body_refs = _extract_rules(
        rules,
        (),
        derived=derived,
        asserts=asserts,
        when=when,
        hidden=hidden,
        context=context,
    )
    return WhenRule(
        cond=cond_expr,
        members=members,
        diag_refs=diag_refs,
        refs=[*cond_expr.refs, *body_refs],
    )


class _SchemaScopeProxy:
    def __init__(self, prop_names: Sequence[str]) -> None:
        self._prop_names = set(prop_names)

    def __getattr__(self, name: str) -> Expr[Any]:
        if name.startswith("_"):
            raise AttributeError(name)
        return Expr({"e": "name", "name": name})

    def __getitem__(self, name: str) -> Expr[Any]:
        return Expr({"e": "name", "name": name})


# ---------------- SchemaType descriptors & Type.* builders ----------------


def _make_annotations(
    description: str | None = None, deprecated: bool = False
) -> list[dict[str, Any]]:
    anns: list[dict[str, Any]] = []
    if description is not None:
        anns.append(
            {"name": "doc", "args": [{"e": "lit", "value": {"k": "string", "v": description}}]}
        )
    if deprecated:
        anns.append({"name": "deprecated", "args": []})
    return anns


class SchemaType(Generic[T]):
    """Immutable data-first schema descriptor carrying ``decl-ir/v1`` metadata."""

    __slots__ = ("annotations", "ir", "meta")
    __hash__ = None  # type: ignore[assignment]

    def __init__(
        self,
        ir: dict[str, Any],
        meta: dict[str, Any],
        annotations: list[dict[str, Any]] | None = None,
    ) -> None:
        self.ir: dict[str, Any] = ir
        self.meta: dict[str, Any] = meta
        self.annotations: list[dict[str, Any]] = list(annotations) if annotations else []

    def __eq__(self, other: object) -> bool:
        """Compare schema descriptors by object identity."""
        return self is other


def _make_schema(
    kind: str,
    ir: dict[str, Any],
    *,
    name: str | None = None,
    description: str | None = None,
    deprecated: bool = False,
    **meta_extra: Any,
) -> SchemaType[Any]:
    anns = _make_annotations(description, deprecated)
    meta: dict[str, Any] = {"kind": kind}
    if name is not None:
        meta["name"] = name
    if description is not None:
        meta["description"] = description
    if deprecated:
        meta["deprecated"] = True
    meta.update(meta_extra)
    return SchemaType(ir=ir, meta=meta, annotations=anns)


def _bound_int(n: int) -> dict[str, Any]:
    if isinstance(n, bool) or not isinstance(n, int):
        raise TypeError(f"integer bound expects int, got {type(n).__name__}")
    return {"k": "int", "v": str(n)}


def _bound_float(n: float | int) -> dict[str, Any]:
    fval = float(n)
    if not math.isfinite(fval):
        raise ValueError(f"float bound expects finite number, got {n!r}")
    return {"k": "float", "v": canonical_float(fval)}


def _props_to_ir_members(props: Mapping[str, SchemaType[Any]]) -> list[dict[str, Any]]:
    members: list[dict[str, Any]] = []
    for k, ps in props.items():
        anns = list(ps.annotations)
        inner_ty = (
            ps.meta["inner_schema"].ir
            if (ps.meta.get("optional") or ps.meta.get("has_default"))
            else ps.ir
        )
        if ps.meta.get("has_default"):
            dflt = ps.meta["default_raw"]
            dflt_ir = dflt.ir if isinstance(dflt, Expr) else lift_literal_to_ir(dflt)
            mem: dict[str, Any] = {"m": "defaulted", "name": k, "type": inner_ty, "expr": dflt_ir}
        elif ps.meta.get("optional"):
            mem = {"m": "optional", "name": k, "type": inner_ty}
        else:
            mem = {"m": "required", "name": k, "type": inner_ty}
        if anns:
            mem["annotations"] = anns
        members.append(mem)
    return members


class _TypeNamespace:
    """Canonical TypeBox-style data-first ``Type.*`` schema builders."""

    @staticmethod
    def String(
        *,
        pattern: str | None = None,
        min_length: int | None = None,
        max_length: int | None = None,
        name: str | None = None,
        description: str | None = None,
        deprecated: bool = False,
    ) -> SchemaType[str]:
        """String schema with optional portable regex pattern and length bounds."""
        preds: list[dict[str, Any]] = []
        if min_length is not None:
            preds.append(
                {
                    "e": "lambda",
                    "params": ["_v0"],
                    "body": {
                        "e": "bin",
                        "op": ">=",
                        "l": {
                            "e": "call",
                            "fn": _std_member("string", "length"),
                            "args": [{"e": "name", "name": "_v0"}],
                        },
                        "r": {"e": "lit", "value": {"k": "int", "v": str(int(min_length))}},
                    },
                }
            )
        if max_length is not None:
            preds.append(
                {
                    "e": "lambda",
                    "params": ["_v0"],
                    "body": {
                        "e": "bin",
                        "op": "<=",
                        "l": {
                            "e": "call",
                            "fn": _std_member("string", "length"),
                            "args": [{"e": "name", "name": "_v0"}],
                        },
                        "r": {"e": "lit", "value": {"k": "int", "v": str(int(max_length))}},
                    },
                }
            )
        if pattern is not None and preds:
            ir: dict[str, Any] = {
                "k": "isect",
                "arms": [
                    {"k": "pattern", "re": pattern},
                    {"k": "named", "name": "string", "args": [], "preds": preds},
                ],
            }
            return _make_schema(
                "pattern", ir, name=name, description=description, deprecated=deprecated
            )
        if pattern is not None:
            return _make_schema(
                "pattern",
                {"k": "pattern", "re": pattern},
                name=name,
                description=description,
                deprecated=deprecated,
            )
        if preds:
            return _make_schema(
                "string",
                {"k": "named", "name": "string", "args": [], "preds": preds},
                name=name,
                description=description,
                deprecated=deprecated,
            )
        return _make_schema(
            "string",
            {"k": "prim", "name": "string"},
            name=name,
            description=description,
            deprecated=deprecated,
        )

    @staticmethod
    def Pattern(
        re_src: str,
        *,
        name: str | None = None,
        description: str | None = None,
        deprecated: bool = False,
    ) -> SchemaType[str]:
        """Regex pattern string schema ``/re_src/``."""
        return _make_schema(
            "pattern",
            {"k": "pattern", "re": re_src},
            name=name,
            description=description,
            deprecated=deprecated,
        )

    @staticmethod
    def Integer(
        *,
        minimum: int | None = None,
        maximum: int | None = None,
        exclusive_minimum: int | None = None,
        exclusive_maximum: int | None = None,
        name: str | None = None,
        description: str | None = None,
        deprecated: bool = False,
    ) -> SchemaType[int]:
        """Arbitrary-precision signed integer schema with optional interval bounds."""
        lo = (exclusive_minimum + 1) if exclusive_minimum is not None else minimum
        excl = exclusive_maximum is not None
        hi = exclusive_maximum if exclusive_maximum is not None else maximum
        if lo is not None and hi is not None:
            return _make_schema(
                "int",
                {"k": "range", "lo": _bound_int(lo), "hi": _bound_int(hi), "excl": excl},
                name=name,
                description=description,
                deprecated=deprecated,
                int_bounded=True,
            )
        preds: list[dict[str, Any]] = []
        if lo is not None:
            preds.append(
                {
                    "e": "call",
                    "fn": _std_member("int", "at_least"),
                    "args": [{"e": "lit", "value": _bound_int(lo)}],
                }
            )
        if hi is not None:
            adj_hi = (hi - 1) if excl else hi
            preds.append(
                {
                    "e": "call",
                    "fn": _std_member("int", "at_most"),
                    "args": [{"e": "lit", "value": _bound_int(adj_hi)}],
                }
            )
        ir: dict[str, Any] = (
            {"k": "named", "name": "int", "args": [], "preds": preds}
            if preds
            else {"k": "prim", "name": "int"}
        )
        return _make_schema(
            "int", ir, name=name, description=description, deprecated=deprecated, int_bounded=True
        )

    @staticmethod
    def Uint(
        *,
        minimum: int | None = None,
        maximum: int | None = None,
        exclusive_minimum: int | None = None,
        exclusive_maximum: int | None = None,
        name: str | None = None,
        description: str | None = None,
        deprecated: bool = False,
    ) -> SchemaType[int]:
        """Non-negative integer schema (``uint``)."""
        eff_lo = (exclusive_minimum + 1) if exclusive_minimum is not None else minimum
        if eff_lo is not None and eff_lo < 0:
            raise ValueError(f"Type.Uint minimum cannot be negative: {eff_lo}")
        excl = exclusive_maximum is not None
        hi = exclusive_maximum if exclusive_maximum is not None else maximum
        if eff_lo is not None and hi is not None:
            return _make_schema(
                "uint",
                {"k": "range", "lo": _bound_int(eff_lo), "hi": _bound_int(hi), "excl": excl},
                name=name,
                description=description,
                deprecated=deprecated,
                int_bounded=True,
                uint_flag=True,
            )
        if eff_lo is not None or hi is not None:
            lo_val = 0 if eff_lo is None else eff_lo
            preds = [
                {
                    "e": "call",
                    "fn": _std_member("int", "at_least"),
                    "args": [{"e": "lit", "value": _bound_int(lo_val)}],
                }
            ]
            if hi is not None:
                adj_hi = (hi - 1) if excl else hi
                preds.append(
                    {
                        "e": "call",
                        "fn": _std_member("int", "at_most"),
                        "args": [{"e": "lit", "value": _bound_int(adj_hi)}],
                    }
                )
            return _make_schema(
                "uint",
                {"k": "named", "name": "int", "args": [], "preds": preds},
                name=name,
                description=description,
                deprecated=deprecated,
                int_bounded=True,
                uint_flag=True,
            )
        return _make_schema(
            "uint",
            {
                "k": "named",
                "name": "int",
                "args": [],
                "preds": [
                    {
                        "e": "call",
                        "fn": _std_member("int", "at_least"),
                        "args": [{"e": "lit", "value": {"k": "int", "v": "0"}}],
                    }
                ],
            },
            name=name,
            description=description,
            deprecated=deprecated,
            int_bounded=True,
            uint_flag=True,
        )

    @staticmethod
    def BigInt(
        *,
        minimum: int | None = None,
        maximum: int | None = None,
        exclusive_minimum: int | None = None,
        exclusive_maximum: int | None = None,
        name: str | None = None,
        description: str | None = None,
        deprecated: bool = False,
    ) -> SchemaType[int]:
        """Arbitrary-precision integer schema explicitly immune to bit-width narrowing."""
        lo = (exclusive_minimum + 1) if exclusive_minimum is not None else minimum
        excl = exclusive_maximum is not None
        hi = exclusive_maximum if exclusive_maximum is not None else maximum
        if lo is not None and hi is not None:
            return _make_schema(
                "bigint",
                {"k": "range", "lo": _bound_int(lo), "hi": _bound_int(hi), "excl": excl},
                name=name,
                description=description,
                deprecated=deprecated,
                bigint=True,
            )
        preds: list[dict[str, Any]] = []
        if lo is not None:
            preds.append(
                {
                    "e": "call",
                    "fn": _std_member("int", "at_least"),
                    "args": [{"e": "lit", "value": _bound_int(lo)}],
                }
            )
        if hi is not None:
            adj_hi = (hi - 1) if excl else hi
            preds.append(
                {
                    "e": "call",
                    "fn": _std_member("int", "at_most"),
                    "args": [{"e": "lit", "value": _bound_int(adj_hi)}],
                }
            )
        ir = (
            {"k": "named", "name": "int", "args": [], "preds": preds}
            if preds
            else {"k": "prim", "name": "int"}
        )
        return _make_schema(
            "bigint", ir, name=name, description=description, deprecated=deprecated, bigint=True
        )

    @staticmethod
    def Number(
        *,
        minimum: float | int | None = None,
        maximum: float | int | None = None,
        exclusive_minimum: float | int | None = None,
        exclusive_maximum: float | int | None = None,
        name: str | None = None,
        description: str | None = None,
        deprecated: bool = False,
    ) -> SchemaType[float]:
        """Finite IEEE-754 binary64 floating-point schema (``float``)."""
        if (
            minimum is not None
            and exclusive_minimum is None
            and (maximum is not None or exclusive_maximum is not None)
        ):
            excl = exclusive_maximum is not None
            hi_val = exclusive_maximum if exclusive_maximum is not None else maximum
            assert hi_val is not None
            return _make_schema(
                "float",
                {
                    "k": "range",
                    "lo": _bound_float(minimum),
                    "hi": _bound_float(hi_val),
                    "excl": excl,
                },
                name=name,
                description=description,
                deprecated=deprecated,
                float_flag=True,
            )
        preds: list[dict[str, Any]] = []

        def mk_pred(op: str, val: float | int) -> dict[str, Any]:
            return {
                "e": "lambda",
                "params": ["_v0"],
                "body": {
                    "e": "bin",
                    "op": op,
                    "l": {"e": "name", "name": "_v0"},
                    "r": {"e": "lit", "value": _bound_float(val)},
                },
            }

        if minimum is not None:
            preds.append(mk_pred(">=", minimum))
        if exclusive_minimum is not None:
            preds.append(mk_pred(">", exclusive_minimum))
        if maximum is not None:
            preds.append(mk_pred("<=", maximum))
        if exclusive_maximum is not None:
            preds.append(mk_pred("<", exclusive_maximum))
        ir = (
            {"k": "named", "name": "float", "args": [], "preds": preds}
            if preds
            else {"k": "prim", "name": "float"}
        )
        return _make_schema(
            "float",
            ir,
            name=name,
            description=description,
            deprecated=deprecated,
            float_flag=True,
        )

    @staticmethod
    def Boolean(
        *,
        name: str | None = None,
        description: str | None = None,
        deprecated: bool = False,
    ) -> SchemaType[bool]:
        """Boolean schema."""
        return _make_schema(
            "bool",
            {"k": "prim", "name": "bool"},
            name=name,
            description=description,
            deprecated=deprecated,
        )

    @staticmethod
    def Null(
        *,
        name: str | None = None,
        description: str | None = None,
        deprecated: bool = False,
    ) -> SchemaType[None]:
        """Null schema."""
        return _make_schema(
            "null",
            {"k": "prim", "name": "null"},
            name=name,
            description=description,
            deprecated=deprecated,
        )

    @staticmethod
    def Literal(
        val: str | int | float | bool | None,
        *,
        name: str | None = None,
        description: str | None = None,
        deprecated: bool = False,
    ) -> SchemaType[Any]:
        """Singleton literal value schema."""
        sc = _lift_scalar_ir(val)
        return _make_schema(
            "lit",
            {"k": "lit", "value": sc},
            name=name,
            description=description,
            deprecated=deprecated,
            bigint=isinstance(val, int)
            and not isinstance(val, bool)
            and abs(val) > _MAX_SAFE_F64_INT,
            float_flag=isinstance(val, float),
        )

    @staticmethod
    def Enum(
        values: Sequence[str | int | float | bool | None],
        *,
        name: str | None = None,
        description: str | None = None,
        deprecated: bool = False,
    ) -> SchemaType[Any]:
        """Union of literal scalar schemas."""
        arms = [Type.Literal(v) for v in values]
        return _make_schema(
            "union",
            {"k": "union", "arms": [a.ir for a in arms]},
            name=name,
            description=description,
            deprecated=deprecated,
            arms=arms,
        )

    @staticmethod
    def Range(
        lo: float | int,
        hi: float | int,
        *,
        exclusive: bool = False,
        name: str | None = None,
        description: str | None = None,
        deprecated: bool = False,
    ) -> SchemaType[Any]:
        """Closed or half-open integer/float interval schema ``lo..hi`` / ``lo..<hi``."""
        is_float_range = isinstance(lo, float) or isinstance(hi, float)
        if is_float_range:
            return _make_schema(
                "range",
                {"k": "range", "lo": _bound_float(lo), "hi": _bound_float(hi), "excl": exclusive},
                name=name,
                description=description,
                deprecated=deprecated,
                float_flag=True,
            )
        return _make_schema(
            "range",
            {"k": "range", "lo": _bound_int(int(lo)), "hi": _bound_int(int(hi)), "excl": exclusive},
            name=name,
            description=description,
            deprecated=deprecated,
            int_bounded=True,
        )

    @staticmethod
    def Quantity(
        dimension: str,
        *,
        name: str | None = None,
        description: str | None = None,
        deprecated: bool = False,
    ) -> SchemaType[QuantityValue]:
        """Dimensional quantity schema ``quantity<dimension>``."""
        return _make_schema(
            "quantity",
            {
                "k": "named",
                "name": "quantity",
                "args": [{"k": "named", "name": dimension, "args": []}],
            },
            name=name,
            description=description,
            deprecated=deprecated,
        )

    @staticmethod
    def Array(
        elem: SchemaType[T],
        *,
        min_items: int | None = None,
        max_items: int | None = None,
        exclusive_max: bool = False,
        name: str | None = None,
        description: str | None = None,
        deprecated: bool = False,
    ) -> SchemaType[list[T]]:
        """Homogeneous array schema with optional cardinality bounds."""
        ir: dict[str, Any] = {"k": "array", "elem": elem.ir}
        if min_items is not None:
            ir["lo"] = _bound_int(min_items)
        if max_items is not None:
            ir["hi"] = _bound_int(max_items)
        if exclusive_max:
            ir["excl"] = True
        return _make_schema(
            "array",
            ir,
            name=name,
            description=description,
            deprecated=deprecated,
            elem_schema=elem,
        )

    @staticmethod
    def Map(
        key: SchemaType[str],
        val: SchemaType[T],
        *,
        name: str | None = None,
        description: str | None = None,
        deprecated: bool = False,
    ) -> SchemaType[dict[str, T]]:
        """Dictionary / map schema ``{ [key]: val }``."""
        return _make_schema(
            "map",
            {"k": "map", "key": key.ir, "val": val.ir},
            name=name,
            description=description,
            deprecated=deprecated,
            key_schema=key,
            val_schema=val,
        )

    @staticmethod
    def Object(
        properties: Mapping[str, SchemaType[Any]],
        rules: (
            Callable[[Any], Mapping[str, Any]]
            | Mapping[str, Any]
            | Sequence[AssertRule | WhenRule]
            | None
        ) = None,
        *,
        derived: Mapping[str, Any] | None = None,
        asserts: Sequence[AssertRule] | None = None,
        when: Sequence[WhenRule] | None = None,
        hidden: Mapping[str, Any] | None = None,
        context: Mapping[str, SchemaType[Any]] | None = None,
        additional_properties: bool = False,
        name: str | None = None,
        description: str | None = None,
        deprecated: bool = False,
    ) -> SchemaType[dict[str, Any]]:
        """Record/object schema supporting Optional, Default, derived, assert, and when."""
        prop_dict = dict(properties)
        prop_members = _props_to_ir_members(prop_dict)
        rule_members, derived_types, diag_refs, extra_refs = _extract_rules(
            rules,
            list(prop_dict.keys()),
            derived=derived,
            asserts=asserts,
            when=when,
            hidden=hidden,
            context=context,
        )
        return _make_schema(
            "object",
            {
                "k": "record",
                "members": [*prop_members, *rule_members],
                "open": bool(additional_properties),
            },
            name=name,
            description=description,
            deprecated=deprecated,
            prop_schemas=prop_dict,
            derived_types=derived_types,
            additional_properties=bool(additional_properties),
            diag_refs=diag_refs,
            extra_refs=extra_refs,
        )

    @staticmethod
    def Union(
        arms: Sequence[SchemaType[Any]],
        *,
        name: str | None = None,
        description: str | None = None,
        deprecated: bool = False,
    ) -> SchemaType[Any]:
        """Discriminated union schema ``A | B | ...``."""
        arm_list = list(arms)
        return _make_schema(
            "union",
            {"k": "union", "arms": [a.ir for a in arm_list]},
            name=name,
            description=description,
            deprecated=deprecated,
            arms=arm_list,
        )

    @staticmethod
    def Intersect(
        arms: Sequence[SchemaType[Any]],
        *,
        name: str | None = None,
        description: str | None = None,
        deprecated: bool = False,
    ) -> SchemaType[Any]:
        """Intersection schema ``A & B & ...``."""
        arm_list = list(arms)
        return _make_schema(
            "isect",
            {"k": "isect", "arms": [a.ir for a in arm_list]},
            name=name,
            description=description,
            deprecated=deprecated,
            arms=arm_list,
        )

    @staticmethod
    def Nullable(
        inner: SchemaType[T],
        *,
        name: str | None = None,
        description: str | None = None,
        deprecated: bool = False,
    ) -> SchemaType[T | None]:
        """Nullable schema ``T | null``."""
        null_schema = Type.Null()
        return _make_schema(
            "nullable",
            {"k": "union", "arms": [inner.ir, {"k": "prim", "name": "null"}]},
            name=name,
            description=description if description is not None else inner.meta.get("description"),
            deprecated=deprecated or bool(inner.meta.get("deprecated")),
            nullable_inner=inner,
            arms=[inner, null_schema],
        )

    @staticmethod
    def Optional(inner: SchemaType[T]) -> SchemaType[T | _UnsetType]:
        """Mark an object property optional (absent/omittable key)."""
        desc = inner.meta.get("description")
        dep = bool(inner.meta.get("deprecated"))
        return _make_schema(
            "optional",
            dict(inner.ir),
            description=desc,
            deprecated=dep,
            optional=True,
            inner_schema=inner,
        )

    @staticmethod
    def Default(inner: SchemaType[T], default: Any) -> SchemaType[T]:
        """Attach a Tier 0 literal or Tier 1 symbolic fallback expression to an object property."""
        desc = inner.meta.get("description")
        dep = bool(inner.meta.get("deprecated"))
        return _make_schema(
            "default",
            dict(inner.ir),
            description=desc,
            deprecated=dep,
            optional=True,
            has_default=True,
            default_raw=default,
            inner_schema=inner,
        )

    @staticmethod
    def Ref(
        target: SchemaType[Any] | str,
        *,
        name: str | None = None,
        description: str | None = None,
        deprecated: bool = False,
    ) -> SchemaType[RefPath]:
        """Typed canonical-path reference schema ``ref<Target>``."""
        if isinstance(target, str):
            return _make_schema(
                "ref",
                {"k": "named", "name": "ref", "args": [{"k": "named", "name": target, "args": []}]},
                name=name,
                description=description,
                deprecated=deprecated,
                ref_target_name=target,
            )
        target_name = str(target.meta.get("name") or "")
        arg_ir = {"k": "named", "name": target_name, "args": []} if target_name else dict(target.ir)
        return _make_schema(
            "ref",
            {"k": "named", "name": "ref", "args": [arg_ir]},
            name=name,
            description=description,
            deprecated=deprecated,
            ref_target=target,
            ref_target_name=target_name or None,
        )

    @staticmethod
    def RefType(
        type_name: str,
        target: SchemaType[T] | None = None,
        *,
        description: str | None = None,
        deprecated: bool = False,
    ) -> SchemaType[T]:
        """Reference a named declaration ``type_name`` within ``TypeCompiler.compile``."""
        return _make_schema(
            "reftype",
            {"k": "named", "name": type_name, "args": []},
            description=description,
            deprecated=deprecated,
            ref_target=target,
            ref_target_name=type_name,
        )

    @staticmethod
    def Refine(
        base: SchemaType[T],
        pred: Callable[[Expr[T]], Any] | Expr[Any],
        *,
        as_: str | None = None,
        refine_name: str | None = None,
        name: str | None = None,
        description: str | None = None,
        deprecated: bool = False,
    ) -> SchemaType[T]:
        """Attach a predicate refinement ``base where pred``."""
        pred_expr = _lambda1(pred, as_) if callable(pred) else pred
        base_ir = base.ir
        bk = base_ir.get("k")
        if bk == "named":
            ir: dict[str, Any] = {
                "k": "named",
                "name": base_ir["name"],
                "args": list(base_ir.get("args") or ()),
                "preds": [*list(base_ir.get("preds") or ()), pred_expr.ir],
            }
            if base_ir.get("ext") is not None:
                ir["ext"] = base_ir["ext"]
        elif bk == "prim":
            ir = {
                "k": "named",
                "name": base_ir["name"],
                "args": [],
                "preds": [pred_expr.ir],
            }
        elif refine_name is not None:
            ir = {
                "k": "named",
                "name": refine_name,
                "args": [],
                "preds": [pred_expr.ir],
            }
        else:
            ir = {
                "k": "named",
                "name": "__RefineBase",
                "args": [],
                "preds": [pred_expr.ir],
                "ext": dict(base_ir),
            }
        return _make_schema(
            "refine",
            ir,
            name=name,
            description=description,
            deprecated=deprecated,
            inner_schema=base,
            extra_refs=list(pred_expr.refs),
            bigint=bool(base.meta.get("bigint")),
            int_bounded=bool(base.meta.get("int_bounded")),
            uint_flag=bool(base.meta.get("uint_flag")),
            float_flag=bool(base.meta.get("float_flag")),
            refine_name=refine_name,
        )


Type = _TypeNamespace()


# ---------------- Python @dataclass / TypedDict introspection ----------------


def _extract_attr_docstrings(cls: type[Any]) -> dict[str, str]:
    """Extract PEP 257 string-literal attribute docstrings from a class definition."""
    docs: dict[str, str] = {}
    try:
        src = textwrap.dedent(inspect.getsource(cls))
        tree = ast.parse(src)
    except (OSError, TypeError, SyntaxError):
        return docs
    cls_node = next(
        (n for n in tree.body if isinstance(n, ast.ClassDef) and n.name == cls.__name__), None
    )
    if cls_node is None:
        return docs
    body = cls_node.body
    for idx, stmt in enumerate(body[:-1]):
        if not isinstance(stmt, ast.AnnAssign) or not isinstance(stmt.target, ast.Name):
            continue
        nxt = body[idx + 1]
        if (
            isinstance(nxt, ast.Expr)
            and isinstance(nxt.value, ast.Constant)
            and isinstance(nxt.value.value, str)
        ):
            docs[stmt.target.id] = inspect.cleandoc(nxt.value.value)
    return docs


def _merge_doc(s: SchemaType[Any], doc: str | None) -> SchemaType[Any]:
    if not doc or s.meta.get("description") is not None:
        return s
    anns = [*_make_annotations(doc, False), *s.annotations]
    meta = {**s.meta, "description": doc}
    return SchemaType(ir=s.ir, meta=meta, annotations=anns)


def _hint_to_schema(
    hint: Any,
    seen: dict[type[Any], SchemaType[Any]],
) -> SchemaType[Any]:
    origin = get_origin(hint)
    args = get_args(hint)

    if origin is Annotated:
        base_hint, *extras = args
        override: SchemaType[Any] | None = None
        doc_extra: str | None = None
        for ex in extras:
            if isinstance(ex, SchemaType):
                override = ex
            elif isinstance(ex, str) and doc_extra is None:
                doc_extra = ex
        base_schema = override if override is not None else _hint_to_schema(base_hint, seen)
        return _merge_doc(base_schema, doc_extra)

    if origin is Literal:
        vals = list(args)
        return Type.Literal(vals[0]) if len(vals) == 1 else Type.Enum(vals)

    # PEP 604 `X | Y` or `typing.Union`
    union_types: list[Any] = [Union]
    try:
        import types

        union_types.append(types.UnionType)
    except Exception:
        pass
    if origin in union_types:
        has_unset = any(a is _UnsetType for a in args)
        rest = [a for a in args if a is not _UnsetType]
        if not rest:
            return Type.Null()
        has_none = any(a is type(None) for a in rest)
        non_none = [a for a in rest if a is not type(None)]
        if has_none and len(non_none) == 1:
            inner_s: SchemaType[Any] = Type.Nullable(_hint_to_schema(non_none[0], seen))
        elif len(non_none) == 1:
            inner_s = _hint_to_schema(non_none[0], seen)
        else:
            inner_s = Type.Union([_hint_to_schema(a, seen) for a in rest])
        return Type.Optional(inner_s) if has_unset else inner_s

    if origin is list or origin is Sequence:
        elem_hint = args[0] if args else Any
        return Type.Array(_hint_to_schema(elem_hint, seen))

    if origin is dict or origin is Mapping:
        key_hint = args[0] if len(args) >= 1 else str
        val_hint = args[1] if len(args) >= 2 else Any
        return Type.Map(_hint_to_schema(key_hint, seen), _hint_to_schema(val_hint, seen))

    if str(origin).endswith(("NotRequired", "Required")) and args:
        return _hint_to_schema(args[0], seen)

    if hint is str:
        return Type.String()
    if hint is bool:
        return Type.Boolean()
    if hint is int:
        return Type.Integer()
    if hint is float:
        return Type.Number()
    if hint is type(None) or hint is None:
        return Type.Null()
    if hint is RefPath:
        return Type.String()
    if hint is QuantityValue:
        return Type.Object({"value": Type.Number(), "unit": Type.String()})

    if isinstance(hint, type) and (dataclasses.is_dataclass(hint) or is_typeddict(hint)):
        if hint in seen:
            return Type.RefType(hint.__name__, seen[hint])
        return schema_from_type(hint, _seen=seen)

    raise TypeError(f"unsupported Python type annotation for Decl schema: {hint!r}")


def schema_from_type(
    cls: type[_ModelT],
    *,
    name: str | None = None,
    description: str | None = None,
    rules: Callable[[Any], Mapping[str, Any]] | Mapping[str, Any] | None = None,
    derived: Mapping[str, Any] | None = None,
    asserts: Sequence[AssertRule] | None = None,
    when: Sequence[WhenRule] | None = None,
    hidden: Mapping[str, Any] | None = None,
    context: Mapping[str, SchemaType[Any]] | None = None,
    additional_properties: bool = False,
    _seen: dict[type[Any], SchemaType[Any]] | None = None,
) -> SchemaType[_ModelT]:
    """Derive a ``SchemaType`` from a ``@dataclass`` or ``TypedDict`` definition."""
    if not dataclasses.is_dataclass(cls) and not is_typeddict(cls):
        raise TypeError(f"schema_from_type expects a @dataclass or TypedDict, got {cls!r}")

    seen = dict(_seen) if _seen is not None else {}
    hints = get_type_hints(cls, include_extras=True)
    attr_docs = _extract_attr_docstrings(cls)
    cls_doc = description if description is not None else inspect.getdoc(cls)
    props: dict[str, SchemaType[Any]] = {}

    if dataclasses.is_dataclass(cls):
        dc_fields = {f.name: f for f in dataclasses.fields(cls)}
        for fname, hint in hints.items():
            f_schema = _hint_to_schema(hint, seen)
            dc_f = dc_fields.get(fname)
            if dc_f is not None:
                if dc_f.default is UNSET:
                    if not f_schema.meta.get("optional"):
                        f_schema = Type.Optional(f_schema)
                elif dc_f.default is not dataclasses.MISSING:
                    if (
                        f_schema.meta.get("optional")
                        and f_schema.meta.get("inner_schema") is not None
                    ):
                        f_schema = f_schema.meta["inner_schema"]
                    f_schema = Type.Default(f_schema, dc_f.default)
            f_schema = _merge_doc(f_schema, attr_docs.get(fname))
            props[fname] = f_schema
    else:
        optional_keys = set(getattr(cls, "__optional_keys__", ()))
        for fname, hint in hints.items():
            origin = get_origin(hint)
            is_not_req = fname in optional_keys or str(origin).endswith("NotRequired")
            f_schema = _hint_to_schema(hint, seen)
            if is_not_req and not f_schema.meta.get("optional"):
                f_schema = Type.Optional(f_schema)
            f_schema = _merge_doc(f_schema, attr_docs.get(fname))
            props[fname] = f_schema

    obj = Type.Object(
        props,
        rules=rules,
        derived=derived,
        asserts=asserts,
        when=when,
        hidden=hidden,
        context=context,
        additional_properties=additional_properties,
        name=name if name is not None else cls.__name__,
        description=cls_doc,
    )
    seen[cls] = obj
    return cast("SchemaType[_ModelT]", obj)


# ---------------- IR envelope assembly & structural check ----------------


def _find_schema_named(
    s: SchemaType[Any],
    named_schemas: dict[int, str],
    diags: dict[str, DiagnosticDef],
    schemas_by_name: dict[str, SchemaType[Any]],
    auto_count: list[int],
    visited: set[int],
) -> None:
    sid = id(s)
    if sid in visited:
        return
    visited.add(sid)

    s_name = s.meta.get("name")
    if isinstance(s_name, str) and s_name and s_name not in schemas_by_name:
        schemas_by_name[s_name] = s
        named_schemas[sid] = s_name

    for d in s.meta.get("diag_refs") or ():
        if d.diag_name not in diags:
            diags[d.diag_name] = d
            for r in d.refs:
                _find_schema_named(r, named_schemas, diags, schemas_by_name, auto_count, visited)

    kind = s.meta.get("kind")
    if kind == "reftype":
        target = s.meta.get("ref_target")
        tname = s.meta.get("ref_target_name")
        if target is not None and isinstance(tname, str) and tname:
            if tname not in schemas_by_name:
                schemas_by_name[tname] = target
                named_schemas[id(target)] = tname
            _find_schema_named(target, named_schemas, diags, schemas_by_name, auto_count, visited)

    if kind == "ref":
        target = s.meta.get("ref_target")
        if target is not None:
            tid = id(target)
            nm = named_schemas.get(tid) or target.meta.get("name")
            if not nm:
                auto_count[0] += 1
                nm = f"__RefTarget{auto_count[0]}"
            named_schemas.setdefault(tid, nm)
            if nm not in schemas_by_name:
                schemas_by_name[nm] = target
            _find_schema_named(target, named_schemas, diags, schemas_by_name, auto_count, visited)

    for child_key in ("inner_schema", "nullable_inner", "elem_schema", "key_schema", "val_schema"):
        child = s.meta.get(child_key)
        if isinstance(child, SchemaType):
            _find_schema_named(child, named_schemas, diags, schemas_by_name, auto_count, visited)

    for arm in s.meta.get("arms") or ():
        _find_schema_named(arm, named_schemas, diags, schemas_by_name, auto_count, visited)
    for ps in (s.meta.get("prop_schemas") or {}).values():
        _find_schema_named(ps, named_schemas, diags, schemas_by_name, auto_count, visited)
    for dt in (s.meta.get("derived_types") or {}).values():
        _find_schema_named(dt, named_schemas, diags, schemas_by_name, auto_count, visited)
    for er in s.meta.get("extra_refs") or ():
        _find_schema_named(er, named_schemas, diags, schemas_by_name, auto_count, visited)
    dflt = s.meta.get("default_raw")
    if isinstance(dflt, Expr):
        for r in dflt.refs:
            _find_schema_named(r, named_schemas, diags, schemas_by_name, auto_count, visited)


def _resolve_ir_refs(
    sc: SchemaType[Any],
    named_schemas: Mapping[int, str],
    is_root_decl: bool,
    synth_decls: list[dict[str, Any]],
) -> dict[str, Any]:
    if not is_root_decl:
        nm = named_schemas.get(id(sc))
        if nm is not None:
            return {"k": "named", "name": nm, "args": []}

    kind = sc.meta.get("kind")
    if kind in ("optional", "default"):
        return _resolve_ir_refs(sc.meta["inner_schema"], named_schemas, False, synth_decls)
    if kind == "nullable":
        return {
            "k": "union",
            "arms": [
                _resolve_ir_refs(sc.meta["nullable_inner"], named_schemas, False, synth_decls),
                {"k": "prim", "name": "null"},
            ],
        }
    if kind == "array":
        out = dict(sc.ir)
        out["elem"] = _resolve_ir_refs(sc.meta["elem_schema"], named_schemas, False, synth_decls)
        return out
    if kind == "map":
        return {
            "k": "map",
            "key": _resolve_ir_refs(sc.meta["key_schema"], named_schemas, False, synth_decls),
            "val": _resolve_ir_refs(sc.meta["val_schema"], named_schemas, False, synth_decls),
        }
    if kind in ("union", "isect") and sc.meta.get("arms"):
        return {
            "k": kind,
            "arms": [
                _resolve_ir_refs(a, named_schemas, False, synth_decls) for a in sc.meta["arms"]
            ],
        }
    if kind == "ref" and sc.meta.get("ref_target") is not None:
        return {
            "k": "named",
            "name": "ref",
            "args": [_resolve_ir_refs(sc.meta["ref_target"], named_schemas, False, synth_decls)],
        }
    if kind == "refine":
        ir = dict(sc.ir)
        inner_sc = sc.meta.get("inner_schema")
        if ir.get("name") == "__RefineBase" and isinstance(inner_sc, SchemaType):
            synth_name = named_schemas.get(id(inner_sc))
            if synth_name is None:
                synth_name = f"__RefineBase{len(synth_decls) + 1}"
                synth_ty = _resolve_ir_refs(inner_sc, named_schemas, False, synth_decls)
                synth_decls.append(
                    {"d": "type", "name": synth_name, "type": synth_ty, "exported": True}
                )
            ir = {
                "k": "named",
                "name": synth_name,
                "args": [],
                "preds": list(ir.get("preds") or ()),
            }
        return ir
    if kind == "object":
        prop_schemas: dict[str, SchemaType[Any]] = sc.meta["prop_schemas"]
        derived_types: dict[str, SchemaType[Any]] = sc.meta.get("derived_types") or {}
        prop_members = _props_to_ir_members(prop_schemas)
        resolved_prop_members: list[dict[str, Any]] = []
        for mem in prop_members:
            mname = mem["name"]
            ps = prop_schemas[mname]
            inner_s = (
                ps.meta["inner_schema"]
                if (ps.meta.get("optional") or ps.meta.get("has_default"))
                else ps
            )
            rmem = dict(mem)
            rmem["type"] = _resolve_ir_refs(inner_s, named_schemas, False, synth_decls)
            resolved_prop_members.append(rmem)

        prop_count = len(prop_schemas)
        rule_members = list(sc.ir.get("members", ()))[prop_count:]
        resolved_rules: list[dict[str, Any]] = []
        for rmem in rule_members:
            if rmem.get("m") == "derived" and rmem.get("name") in derived_types:
                copy_m = dict(rmem)
                copy_m["type"] = _resolve_ir_refs(
                    derived_types[rmem["name"]], named_schemas, False, synth_decls
                )
                resolved_rules.append(copy_m)
            else:
                resolved_rules.append(dict(rmem))

        return {
            "k": "record",
            "members": [*resolved_prop_members, *resolved_rules],
            "open": bool(sc.meta.get("additional_properties")),
        }
    return dict(sc.ir)


def _check_type_pure_structural(ty: Mapping[str, Any]) -> bool:
    tk = ty.get("k")
    if tk in ("prim", "lit", "range", "pattern"):
        return True
    if tk == "array":
        lo = ty.get("lo")
        hi = ty.get("hi")
        if lo is not None and lo.get("k") != "int":
            return False
        if hi is not None and hi.get("k") != "int":
            return False
        return _check_type_pure_structural(ty["elem"])
    if tk == "map":
        return _check_type_pure_structural(ty["key"]) and _check_type_pure_structural(ty["val"])
    if tk in ("union", "isect"):
        return all(_check_type_pure_structural(a) for a in ty.get("arms", ()))
    if tk == "named":
        if ty.get("name") in ("ref", "quantity"):
            return False
        if ty.get("preds") or ty.get("ext") is not None:
            return False
        return all(_check_type_pure_structural(a) for a in ty.get("args", ()))
    if tk == "record":
        return all(
            m.get("m") in ("required", "optional") and _check_type_pure_structural(m["type"])
            for m in ty.get("members", ())
        )
    return False


def is_pure_structural_envelope(envelope: Mapping[str, Any]) -> bool:
    """Return ``True`` when an ``IrEnvelope`` contains purely structural constraints."""
    mods = envelope.get("modules") or []
    if len(mods) != 1:
        return False
    for decl in mods[0].get("declarations") or []:
        dk = decl.get("d")
        if dk == "type":
            if decl.get("tail") is not None or decl.get("params"):
                return False
            if not _check_type_pure_structural(decl["type"]):
                return False
        elif dk == "input":
            if decl.get("fallback") is not None or not _check_type_pure_structural(decl["type"]):
                return False
        else:
            return False
    return True


def _build_schema_ir_bundle(
    root_or_spec: SchemaType[Any] | Mapping[str, Any],
    *,
    types: Mapping[str, SchemaType[Any]] | None = None,
    diagnostics: Sequence[DiagnosticDef] = (),
    dimensions: Sequence[Mapping[str, Any]] = (),
    units: Sequence[Mapping[str, Any]] = (),
    consts: Mapping[str, Any] | None = None,
    module_id: str = "<schema>",
) -> tuple[dict[str, Any], SchemaType[Any], dict[str, SchemaType[Any]], str | None]:
    if isinstance(root_or_spec, SchemaType):
        root: SchemaType[Any] = root_or_spec
        eff_types = types
        eff_diags = diagnostics
        eff_dims = dimensions
        eff_units = units
        eff_consts = consts
        eff_mod_id = module_id
    else:
        root = root_or_spec["root"]
        eff_types = root_or_spec.get("types") or types
        eff_diags = root_or_spec.get("diagnostics", diagnostics)
        eff_dims = root_or_spec.get("dimensions", dimensions)
        eff_units = root_or_spec.get("units", units)
        eff_consts = root_or_spec.get("consts", consts)
        raw_mod_id = root_or_spec.get("module_id") or root_or_spec.get("moduleId")
        eff_mod_id = str(raw_mod_id) if raw_mod_id else module_id

    named_schemas: dict[int, str] = {}
    schemas_by_name: dict[str, SchemaType[Any]] = {}
    diags_map: dict[str, DiagnosticDef] = {d.diag_name: d for d in eff_diags}
    auto_count = [0]
    visited: set[int] = set()

    for tname, tschema in (eff_types or {}).items():
        schemas_by_name[tname] = tschema
        named_schemas[id(tschema)] = tname

    for tschema in list(schemas_by_name.values()):
        _find_schema_named(tschema, named_schemas, diags_map, schemas_by_name, auto_count, visited)
    _find_schema_named(root, named_schemas, diags_map, schemas_by_name, auto_count, visited)

    synth_decls: list[dict[str, Any]] = []
    decls: list[dict[str, Any]] = []

    for dim in eff_dims:
        dim_decl: dict[str, Any] = {"d": "dimension", "name": str(dim["name"])}
        if dim.get("terms"):
            dim_decl["terms"] = list(dim["terms"])
        if dim.get("exported", True):
            dim_decl["exported"] = True
        decls.append(dim_decl)

    for unit in eff_units:
        u_decl: dict[str, Any] = {"d": "unit", "name": str(unit["name"])}
        if unit.get("dim") is not None:
            u_decl["dim"] = str(unit["dim"])
        if unit.get("factor") is not None:
            fac = unit["factor"]
            u_decl["factor"] = fac.ir if isinstance(fac, Expr) else to_ir_expr(fac)
        if unit.get("base") is not None:
            u_decl["base"] = str(unit["base"])
        if unit.get("exported", True):
            u_decl["exported"] = True
        decls.append(u_decl)

    for cname, cspec in (eff_consts or {}).items():
        if isinstance(cspec, Mapping):
            c_ty = cspec.get("type")
            c_expr = cspec["expr"]
            c_exp = cspec.get("exported", True)
        else:
            c_ty = None
            c_expr = cspec
            c_exp = True
        c_decl: dict[str, Any] = {"d": "const", "name": cname}
        if isinstance(c_ty, SchemaType):
            c_decl["type"] = _resolve_ir_refs(c_ty, named_schemas, False, synth_decls)
        c_decl["expr"] = c_expr.ir if isinstance(c_expr, Expr) else to_ir_expr(c_expr)
        if c_exp:
            c_decl["exported"] = True
        decls.append(c_decl)

    for d in diags_map.values():
        decls.append(
            {
                "d": "diagnostic",
                "name": d.diag_name,
                "params": [
                    {"name": pn, "type": _resolve_ir_refs(pt, named_schemas, False, synth_decls)}
                    for pn, pt in d.params
                ],
                "severity": d.severity,
                "template": list(d.template),
                "exported": True,
            }
        )

    type_decls: list[dict[str, Any]] = []
    for tname, tschema in schemas_by_name.items():
        td: dict[str, Any] = {
            "d": "type",
            "name": tname,
            "type": _resolve_ir_refs(tschema, named_schemas, True, synth_decls),
            "exported": True,
        }
        if tschema.annotations:
            td["annotations"] = list(tschema.annotations)
        type_decls.append(td)

    root_type_name = named_schemas.get(id(root))
    anon_root_name: str | None = None
    if root_type_name is None:
        root_type_name = "__Root"
        anon_root_name = "__Root"
        root_td: dict[str, Any] = {
            "d": "type",
            "name": "__Root",
            "type": _resolve_ir_refs(root, named_schemas, True, synth_decls),
            "exported": True,
        }
        if root.annotations:
            root_td["annotations"] = list(root.annotations)
        type_decls.append(root_td)

    decls.extend(synth_decls)
    decls.extend(type_decls)
    decls.append(
        {
            "d": "input",
            "name": "__value",
            "type": {"k": "named", "name": root_type_name, "args": []},
            "exported": True,
        }
    )

    envelope = {
        "ir_version": IR_VERSION,
        "entry": eff_mod_id,
        "modules": [{"id": eff_mod_id, "declarations": decls}],
        "extensions": [],
    }
    return envelope, root, schemas_by_name, anon_root_name


def build_schema_ir_envelope(
    root: SchemaType[Any] | Mapping[str, Any],
    *,
    types: Mapping[str, SchemaType[Any]] | None = None,
    diagnostics: Sequence[DiagnosticDef] = (),
    dimensions: Sequence[Mapping[str, Any]] = (),
    units: Sequence[Mapping[str, Any]] = (),
    consts: Mapping[str, Any] | None = None,
    module_id: str = "<schema>",
) -> dict[str, Any]:
    """Assemble a canonical single-module ``decl-ir/v1`` ``IrEnvelope`` with input ``__value``."""
    envelope, _root_schema, _schemas_by_name, _anon = _build_schema_ir_bundle(
        root,
        types=types,
        diagnostics=diagnostics,
        dimensions=dimensions,
        units=units,
        consts=consts,
        module_id=module_id,
    )
    return envelope


# ---------------- Host <-> Core marshaling & fast validator ----------------


def _num_str(v: int | float) -> str:
    if isinstance(v, float):
        s = repr(v)
        return s
    return str(v)


def _value_eq(a: Any, b: Any) -> bool:
    if a is None or b is None:
        return a is None and b is None
    if is_bool(a) or is_bool(b):
        return type(a) is type(b) and a == b
    if is_int(a) and is_int(b):
        return a == b
    if is_float(a) and is_float(b):
        return a == b
    if is_float(a) and is_int(b):
        return _exact_float(b) and a == float(b)
    if is_int(a) and is_float(b):
        return _exact_float(a) and float(a) == b
    if is_str(a) and is_str(b):
        return a == b
    return False


def _resolve_schema_target(
    schema: SchemaType[Any] | None,
    schemas_by_name: Mapping[str, SchemaType[Any]] | None = None,
) -> SchemaType[Any] | None:
    if schema is None:
        return None
    cur: SchemaType[Any] | None = schema
    seen: set[int] = set()
    while cur is not None and id(cur) not in seen:
        seen.add(id(cur))
        kind = cur.meta.get("kind")
        if kind in ("optional", "default", "refine"):
            nxt = cur.meta.get("inner_schema")
            if nxt is not None:
                cur = nxt
                continue
        if kind == "reftype":
            hit = cur.meta.get("ref_target")
            if hit is None and schemas_by_name is not None:
                rname = cur.meta.get("ref_target_name")
                if rname:
                    hit = schemas_by_name.get(str(rname))
            if hit is not None:
                cur = hit
                continue
        if kind == "nullable":
            nxt = cur.meta.get("nullable_inner")
            if nxt is not None:
                cur = nxt
                continue
        break
    return cur


def _scalar_cv_to_py(cv: Mapping[str, Any]) -> Any:
    k = cv["k"]
    if k == "null":
        return None
    if k == "bool":
        return bool(cv["v"])
    if k == "int":
        return int(cv["v"])
    if k == "float":
        return float(cv["v"])
    if k == "string":
        return str(cv["v"])
    return _CORE_ABSENT


def _pick_union_object_arm(
    arms: Sequence[SchemaType[Any]],
    raw_entries: Mapping[str, Any],
    schemas_by_name: Mapping[str, SchemaType[Any]] | None,
    *,
    is_core_val: bool,
) -> SchemaType[Any] | None:
    rec_arms = [
        resolved
        for arm in arms
        if (resolved := _resolve_schema_target(arm, schemas_by_name)) is not None
        and resolved.meta.get("kind") == "object"
    ]
    if not rec_arms:
        return None
    matched: list[SchemaType[Any]] = []
    for rec in rec_arms:
        pm = rec.meta.get("prop_schemas") or {}
        ok = True
        has_disc = False
        for pname, ps in pm.items():
            target_s = _resolve_schema_target(ps, schemas_by_name)
            if target_s is None or target_s.meta.get("kind") != "literal":
                continue
            has_disc = True
            if pname not in raw_entries:
                ok = False
                break
            got = _scalar_cv_to_py(raw_entries[pname]) if is_core_val else raw_entries[pname]
            if not _value_eq(got, target_s.meta.get("lit_val")):
                ok = False
                break
        if ok and has_disc:
            matched.append(rec)
    if len(matched) == 1:
        return matched[0]
    if matched:
        return matched[0]
    return rec_arms[0] if len(rec_arms) == 1 else None


def _core_value_to_host(
    cv: Mapping[str, Any],
    *,
    schema: SchemaType[Any] | None = None,
    schemas_by_name: Mapping[str, SchemaType[Any]] | None = None,
    use_ref_path: bool = True,
) -> Any:
    s = _resolve_schema_target(schema, schemas_by_name)
    k = cv["k"]
    if k == "null":
        return None
    if k == "bool":
        return bool(cv["v"])
    if k == "int":
        return int(cv["v"])
    if k == "float":
        return float(cv["v"])
    if k == "string":
        if s is not None and s.meta.get("kind") == "ref" and use_ref_path:
            return RefPath(str(cv["v"]))
        return str(cv["v"])
    if k == "array":
        elem_schema = s.meta.get("elem_schema") if s is not None else None
        return [
            _core_value_to_host(
                it,
                schema=elem_schema,
                schemas_by_name=schemas_by_name,
                use_ref_path=use_ref_path,
            )
            for it in cv["items"]
        ]
    if k == "object":
        entries = cv["entries"]
        if s is not None and s.meta.get("kind") == "union":
            raw_map = {str(ek): ev for ek, ev in entries}
            arm = _pick_union_object_arm(
                s.meta.get("arms") or (), raw_map, schemas_by_name, is_core_val=True
            )
            if arm is not None:
                s = arm
        if s is not None and s.meta.get("kind") == "quantity":
            raw_obj = {str(ek): ev for ek, ev in entries}
            raw_mag = raw_obj["value"]["v"]
            mag: Any = int(raw_mag) if is_int(raw_mag) else float(raw_mag)
            return QuantityValue(value=mag, unit=str(raw_obj["unit"]["v"]))
        prop_map: dict[str, SchemaType[Any]] = (
            dict(s.meta.get("prop_schemas") or {}) if s is not None else {}
        )
        derived_map: dict[str, SchemaType[Any]] = (
            dict(s.meta.get("derived_types") or {}) if s is not None else {}
        )
        val_schema = s.meta.get("val_schema") if s is not None else None
        out: dict[str, Any] = {}
        for ek, ev in entries:
            eks = str(ek)
            child_schema = prop_map.get(eks) or derived_map.get(eks) or val_schema
            out[eks] = _core_value_to_host(
                ev,
                schema=child_schema,
                schemas_by_name=schemas_by_name,
                use_ref_path=use_ref_path,
            )
        return out
    raise ValueError(f"unsupported CoreValue kind: {k!r}")


def _host_expects_float_only(
    s: SchemaType[Any] | None,
    schemas_by_name: Mapping[str, SchemaType[Any]] | None,
) -> bool:
    if s is None:
        return False
    sk = s.meta.get("kind")
    if sk == "float" or bool(s.meta.get("float_flag")):
        return True
    if sk == "union":
        resolved_arms = [
            _resolve_schema_target(a, schemas_by_name) for a in (s.meta.get("arms") or ())
        ]
        has_int = any(
            a is not None
            and (
                a.meta.get("kind") in ("int", "uint", "bigint")
                or bool(a.meta.get("int_bounded"))
                or bool(a.meta.get("bigint"))
                or (a.meta.get("kind") == "literal" and is_int(a.meta.get("lit_val")))
            )
            for a in resolved_arms
        )
        has_flt = any(
            a is not None
            and (
                a.meta.get("kind") == "float"
                or bool(a.meta.get("float_flag"))
                or (a.meta.get("kind") == "literal" and is_float(a.meta.get("lit_val")))
            )
            for a in resolved_arms
        )
        return has_flt and not has_int
    return False


def _make_host_issue(
    message: str,
    segs: Sequence[Any],
    *,
    code: str = "E4001",
) -> dict[str, Any]:
    return {
        "code": code,
        "severity": "error",
        "message": message,
        "path": [seg_text(sg) for sg in segs],
        "decl_path": path_str(["$", *segs]) if segs else "$",
    }


def _host_to_core_value(
    value: Any,
    schema: SchemaType[Any] | None = None,
    *,
    schemas_by_name: Mapping[str, SchemaType[Any]] | None = None,
    strict_float: bool = True,
    segs: Sequence[Any] = (),
    host_issues: list[dict[str, Any]] | None = None,
) -> dict[str, Any]:
    s = _resolve_schema_target(schema, schemas_by_name)

    if value is None:
        return {"k": "null"}
    if isinstance(value, bool):
        return {"k": "bool", "v": value}
    if isinstance(value, int):
        # Preserve Python distinction between int and float for Type.Number() in-memory inputs.
        if strict_float and _host_expects_float_only(s, schemas_by_name):
            return {
                "k": "object",
                "entries": [("__python_int_rejected_as_float__", {"k": "int", "v": value})],
            }
        return {"k": "int", "v": value}
    if isinstance(value, float):
        if not math.isfinite(value):
            if host_issues is not None:
                host_issues.append(_make_host_issue("expected float", segs))
            return {"k": "null"}
        return {"k": "float", "v": 0.0 if value == 0.0 else value}
    if isinstance(value, str):
        return {"k": "string", "v": value}
    if isinstance(value, QuantityValue):
        raw_val = value["value"]
        if isinstance(raw_val, bool) or not isinstance(raw_val, (int, float)):
            if host_issues is not None:
                host_issues.append(_make_host_issue("expected numeric quantity magnitude", segs))
            num_cv: dict[str, Any] = {"k": "null"}
        elif isinstance(raw_val, float) and not math.isfinite(raw_val):
            if host_issues is not None:
                host_issues.append(_make_host_issue("expected float", segs))
            num_cv = {"k": "null"}
        elif is_int(raw_val):
            num_cv = {"k": "int", "v": int(raw_val)}
        else:
            fval = float(raw_val)
            num_cv = {"k": "float", "v": 0.0 if fval == 0.0 else fval}
        return {
            "k": "object",
            "entries": [("value", num_cv), ("unit", {"k": "string", "v": str(value["unit"])})],
        }
    if isinstance(value, (list, tuple)):
        elem_schema = s.meta.get("elem_schema") if s is not None else None
        return {
            "k": "array",
            "items": [
                _host_to_core_value(
                    it,
                    elem_schema,
                    schemas_by_name=schemas_by_name,
                    strict_float=strict_float,
                    segs=[*segs, idx],
                    host_issues=host_issues,
                )
                for idx, it in enumerate(value)
            ],
        }
    if dataclasses.is_dataclass(value) and not isinstance(value, type):
        prop_map = dict(s.meta.get("prop_schemas") or {}) if s is not None else {}
        entries: list[tuple[str, dict[str, Any]]] = []
        for f in dataclasses.fields(value):
            fv = getattr(value, f.name)
            if fv is UNSET:
                continue
            entries.append(
                (
                    f.name,
                    _host_to_core_value(
                        fv,
                        prop_map.get(f.name),
                        schemas_by_name=schemas_by_name,
                        strict_float=strict_float,
                        segs=[*segs, f.name],
                        host_issues=host_issues,
                    ),
                )
            )
        return {"k": "object", "entries": entries}
    if isinstance(value, Mapping):
        if s is not None and s.meta.get("kind") == "union":
            str_map = {k: v for k, v in value.items() if isinstance(k, str) and v is not UNSET}
            arm = _pick_union_object_arm(
                s.meta.get("arms") or (), str_map, schemas_by_name, is_core_val=False
            )
            if arm is not None:
                s = arm
        prop_map = dict(s.meta.get("prop_schemas") or {}) if s is not None else {}
        val_schema = s.meta.get("val_schema") if s is not None else None
        is_map = s is not None and s.meta.get("kind") == "map"
        entries = []
        for k, v in value.items():
            if v is UNSET:
                continue
            if not isinstance(k, str):
                if host_issues is not None:
                    host_issues.append(_make_host_issue("expected string map key", segs))
                continue
            cs = prop_map.get(k) or val_schema
            seg: Any = Key(k) if is_map else k
            entries.append(
                (
                    k,
                    _host_to_core_value(
                        v,
                        cs,
                        schemas_by_name=schemas_by_name,
                        strict_float=strict_float,
                        segs=[*segs, seg],
                        host_issues=host_issues,
                    ),
                )
            )
        return {"k": "object", "entries": entries}
    if host_issues is not None:
        host_issues.append(
            _make_host_issue(f"unsupported value of type {type(value).__name__}", segs)
        )
    return {
        "k": "object",
        "entries": [("__invalid_host_value__", {"k": "string", "v": type(value).__name__})],
    }


def _raw_host_from_parsed_json(parsed: Any) -> Any:
    """Convert lossless JSON AST (``JObj``, ``list``, scalars) into plain Python host values."""
    if hasattr(parsed, "entries"):
        return {k: _raw_host_from_parsed_json(v) for k, v in parsed.entries}
    if isinstance(parsed, list):
        return [_raw_host_from_parsed_json(x) for x in parsed]
    return parsed


def _check_precision_limits(
    val: Any,
    schema: SchemaType[Any] | None,
    schemas_by_name: Mapping[str, SchemaType[Any]] | None,
    max_int_bits: int | None,
    segs: list[Any],
    issues: list[dict[str, Any]],
) -> None:
    if max_int_bits is None or schema is None or val is None:
        return
    inner = _resolve_schema_target(schema, schemas_by_name)
    if inner is None:
        return
    kind = inner.meta.get("kind")
    if kind in ("int", "uint", "range") and not inner.meta.get("bigint") and is_int(val):
        limit = (1 << max_int_bits) - 1
        if abs(val) > limit:
            issues.append(
                {
                    "code": "E5008",
                    "severity": "error",
                    "message": f"integer {val} exceeds {max_int_bits}-bit safe integer precision",
                    "path": [seg_text(sg) for sg in segs],
                    "decl_path": path_str(["$", *segs]) if segs else "$",
                }
            )
        return
    if kind == "array" and isinstance(val, list):
        es = inner.meta.get("elem_schema")
        for idx, item in enumerate(val):
            _check_precision_limits(item, es, schemas_by_name, max_int_bits, [*segs, idx], issues)
    elif kind == "map" and isinstance(val, Mapping):
        vs = inner.meta.get("val_schema")
        for mk, mv in val.items():
            _check_precision_limits(
                mv, vs, schemas_by_name, max_int_bits, [*segs, Key(str(mk))], issues
            )
    elif kind == "object" and isinstance(val, Mapping):
        pm = inner.meta.get("prop_schemas") or {}
        for pk, pv in val.items():
            if pk in pm:
                _check_precision_limits(
                    pv, pm[pk], schemas_by_name, max_int_bits, [*segs, str(pk)], issues
                )
    elif kind == "union" and isinstance(val, Mapping):
        arm = _pick_union_object_arm(
            inner.meta.get("arms") or (), val, schemas_by_name, is_core_val=False
        )
        if arm is not None:
            _check_precision_limits(val, arm, schemas_by_name, max_int_bits, segs, issues)


# ---------------- Pure structural fast validator ----------------


class _FastTaint(Exception):
    pass


def _fast_leaf_recs(rt: Mapping[str, Any]) -> list[dict[str, Any]]:
    t = rt.get("t")
    if t == "rec":
        return [dict(rt)]
    if t == "union":
        out: list[dict[str, Any]] = []
        for arm in rt.get("arms", ()):
            out.extend(_fast_leaf_recs(arm))
        return out
    return []


def _fast_kind_matches(raw: Any, rt: Mapping[str, Any], *, from_json: bool) -> bool:
    t = rt["t"]
    if t == "prim":
        n = rt["name"]
        if n == "int":
            return is_int(raw)
        if n == "uint":
            return is_int(raw) and raw >= 0
        if n == "float":
            return (is_float(raw) and math.isfinite(raw)) or (
                from_json and is_int(raw) and _exact_float(raw)
            )
        if n == "bool":
            return is_bool(raw)
        if n == "string":
            return is_str(raw)
        if n == "null":
            return raw is None
        return False
    if t == "lit":
        return _value_eq(raw, rt["v"])
    if t == "range":
        if rt["base"] == "int":
            return is_int(raw)
        return (is_float(raw) and math.isfinite(raw)) or (
            from_json and is_int(raw) and _exact_float(raw)
        )
    if t == "pattern":
        return is_str(raw)
    if t == "arr":
        return isinstance(raw, list)
    if t in ("rec", "map"):
        return isinstance(raw, Mapping)
    if t == "any":
        return (
            raw is None
            or is_bool(raw)
            or is_int(raw)
            or (is_float(raw) and math.isfinite(raw))
            or is_str(raw)
            or isinstance(raw, (list, Mapping))
        )
    return True


def _fast_lit_str(v: Any) -> str:
    if v is None:
        return "null"
    if is_bool(v):
        return "true" if v else "false"
    if is_str(v):
        escaped = (
            str(v)
            .replace("\\", "\\\\")
            .replace('"', '\\"')
            .replace("\n", "\\n")
            .replace("\r", "\\r")
            .replace("\t", "\\t")
        )
        return f'"{escaped}"'
    return str(v)


def _fast_bind(
    raw: Any,
    rt: Mapping[str, Any],
    path: list[Any],
    diags: list[dict[str, Any]],
    *,
    from_json: bool,
) -> Any:
    def fail(msg: str, code: str = "E4001") -> NoReturn:
        tail = rt.get("tail")
        p = path_str(path)
        if isinstance(tail, Mapping) and tail.get("t") == "inline":
            txt = "".join(part for part in tail.get("template", ()) if isinstance(part, str))
            diags.append(
                {
                    "severity": "error",
                    "id": rt.get("name"),
                    "message": txt,
                    "path": p,
                    "code": "E4001",
                }
            )
        else:
            diags.append({"severity": "error", "message": msg, "path": p, "code": code})
        raise _FastTaint()

    t = rt["t"]
    if t == "prim":
        n = rt["name"]
        if n == "int" and is_int(raw):
            return raw
        if n == "uint" and is_int(raw) and raw >= 0:
            return raw
        if n == "float":
            if is_float(raw) and math.isfinite(raw):
                return raw
            if from_json and is_int(raw) and _exact_float(raw):
                return float(raw)
        if n == "bool" and is_bool(raw):
            return raw
        if n == "string" and is_str(raw):
            return raw
        if n == "null" and raw is None:
            return raw
        fail(f"expected {n}")

    if t == "lit":
        if _value_eq(raw, rt["v"]):
            return raw
        fail(f"expected {_fast_lit_str(rt['v'])}")

    if t == "range":
        cand = raw
        if rt["base"] == "float" and from_json and is_int(raw) and _exact_float(raw):
            cand = float(raw)
        ok = is_int(cand) if rt["base"] == "int" else (is_float(cand) and math.isfinite(cand))
        if not ok:
            fail(f"expected {rt['base']} in range")
        hi_ok = cand < rt["hi"] if rt["excl"] else cand <= rt["hi"]
        if cand >= rt["lo"] and hi_ok:
            return cand
        fail(f"out of range {_num_str(rt['lo'])}..{'<' if rt['excl'] else ''}{_num_str(rt['hi'])}")

    if t == "pattern":
        if is_str(raw) and rt["re"].fullmatch(raw) is not None:
            return raw
        fail(f"does not match /{rt['src']}/")

    if t == "arr":
        if not isinstance(raw, list):
            fail("expected array")
        lo, hi = rt.get("lo"), rt.get("hi")
        if (lo is not None and len(raw) < lo) or (hi is not None and len(raw) > hi):
            fail(f"array size {len(raw)} outside {lo}..{hi}")
        out_arr: list[Any] = []
        for idx, item in enumerate(raw):
            try:
                out_arr.append(
                    _fast_bind(item, rt["elem"], [*path, idx], diags, from_json=from_json)
                )
            except _FastTaint:
                out_arr.append(_CORE_ABSENT)
        return out_arr

    if t == "map":
        if not isinstance(raw, Mapping):
            fail("expected map")
        out_map: dict[str, Any] = {}
        for mk, mv in raw.items():
            if not is_str(mk):
                diags.append(
                    {
                        "severity": "error",
                        "message": "expected string map key",
                        "path": path_str(path),
                        "code": "E4001",
                    }
                )
                continue
            try:
                _fast_bind(mk, rt["key"], path, diags, from_json=from_json)
            except _FastTaint:
                continue
            with contextlib.suppress(_FastTaint):
                out_map[mk] = _fast_bind(
                    mv, rt["val"], [*path, Key(mk)], diags, from_json=from_json
                )
        return out_map

    if t == "union":
        leaves = _fast_leaf_recs(rt)
        if isinstance(raw, Mapping) and leaves:

            def set_of(leaf: Mapping[str, Any], dn: str) -> list[Any] | None:
                m = next((x for x in leaf["members"] if x["name"] == dn), None)
                ty = m.get("type") if m else None
                if ty is None:
                    return None
                if ty["t"] == "lit":
                    return [ty["v"]]
                if ty["t"] == "union" and all(a["t"] == "lit" for a in ty["arms"]):
                    return [a["v"] for a in ty["arms"]]
                return None

            cands = list(leaves)
            while len(cands) > 1:
                names = [
                    m["name"]
                    for m in cands[0]["members"]
                    if all(set_of(leaf, m["name"]) is not None for leaf in cands)
                ]
                narrowed = False
                for dn in names:
                    if dn not in raw or raw[dn] is UNSET:
                        continue
                    lv = raw[dn]
                    kept = [
                        leaf
                        for leaf in cands
                        if any(_value_eq(lv, target_v) for target_v in (set_of(leaf, dn) or ()))
                    ]
                    if kept and len(kept) < len(cands):
                        cands = kept
                        narrowed = True
                        break
                if not narrowed:
                    break
            if len(cands) == 1:
                return _fast_bind(raw, cands[0], path, diags, from_json=from_json)
            fail("no union arm matches discriminant")
        for arm in rt["arms"]:
            if _fast_kind_matches(raw, arm, from_json=from_json):
                return _fast_bind(raw, arm, path, diags, from_json=from_json)
        fail("no union arm matches")

    if t == "isectN":
        cur = raw
        for arm in rt["arms"]:
            cur = _fast_bind(cur, arm, path, diags, from_json=from_json)
        return cur

    if t == "rec":
        if not isinstance(raw, Mapping):
            fail("expected record")
        out_rec: dict[str, Any] = {}
        declared_names = set()
        for mem in rt["members"]:
            mname = mem["name"]
            declared_names.add(mname)
            has = mname in raw and raw[mname] is not UNSET
            if has:
                mtypes = mem.get("conj") or ([mem["type"]] if mem.get("type") else ())
                val = raw[mname]
                try:
                    for mty in mtypes:
                        val = _fast_bind(val, mty, [*path, mname], diags, from_json=from_json)
                    out_rec[mname] = val
                except _FastTaint:
                    pass
            elif mem["kind"] == "req":
                diags.append(
                    {
                        "severity": "error",
                        "message": f"required member {mname} missing",
                        "path": path_str([*path, mname]),
                        "code": "E4002",
                    }
                )
        for ek, ev in raw.items():
            if ev is UNSET or (is_str(ek) and ek in declared_names):
                continue
            if not is_str(ek):
                diags.append(
                    {
                        "severity": "error",
                        "message": "expected string member key",
                        "path": path_str(path),
                        "code": "E4001",
                    }
                )
                continue
            if rt.get("open"):
                out_rec[ek] = ev
            else:
                nm = f" {rt['name']}" if rt.get("name") else ""
                diags.append(
                    {
                        "severity": "error",
                        "message": f"undeclared member {ek} on closed record{nm}",
                        "path": path_str([*path, ek]),
                        "code": "E4003",
                    }
                )
        return out_rec

    if t == "any":
        if (
            raw is None
            or is_bool(raw)
            or is_int(raw)
            or (is_float(raw) and math.isfinite(raw))
            or is_str(raw)
            or isinstance(raw, (list, Mapping))
        ):
            return raw
        fail("expected valid value")
    raise RuntimeError(f"fast validator: unhandled RT kind {t!r}")


# ---------------- Target-type instantiation (parse_as) ----------------


def _instantiate_target(value: Any, target_cls: type[Any]) -> Any:
    origin = get_origin(target_cls)
    args = get_args(target_cls)
    if origin is Annotated and args:
        return _instantiate_target(value, args[0])
    if value is None or value is UNSET:
        return value
    if origin in (list, Sequence) and isinstance(value, list) and args:
        return [_instantiate_target(x, args[0]) for x in value]
    if origin in (dict, Mapping) and isinstance(value, Mapping) and len(args) >= 2:
        return {k: _instantiate_target(v, args[1]) for k, v in value.items()}
    if str(origin).endswith(("Union", "UnionType")) and args:
        for opt in args:
            if opt is _UnsetType or opt is type(None):
                continue
            if (
                isinstance(opt, type)
                and dataclasses.is_dataclass(opt)
                and isinstance(value, Mapping)
            ):
                return _instantiate_target(value, opt)
        return value
    if target_cls is RefPath and isinstance(value, str):
        return RefPath(value)
    if (
        isinstance(target_cls, type)
        and dataclasses.is_dataclass(target_cls)
        and isinstance(value, Mapping)
    ):
        hints = get_type_hints(target_cls, include_extras=True)
        kwargs: dict[str, Any] = {}
        for f in dataclasses.fields(target_cls):
            if f.name in value:
                sub_hint = hints.get(f.name, Any)
                kwargs[f.name] = _instantiate_target(value[f.name], sub_hint)
            elif f.default is UNSET:
                kwargs[f.name] = UNSET
        return target_cls(**kwargs)
    return value


# ---------------- resolve_ref ----------------


def resolve_ref(root_doc: Any, ref_path: str | RefPath) -> Any:
    """Resolve a canonical Decl reference path against a host dict, list, or dataclass."""
    segs = normalize_path_segments(str(ref_path))
    cur = root_doc
    for seg in segs:
        key: Any = seg.k if isinstance(seg, Key) else seg
        if isinstance(cur, Mapping):
            if key not in cur:
                return None
            cur = cur[key]
        elif isinstance(cur, (list, tuple)):
            if not isinstance(key, int) or key < 0 or key >= len(cur):
                return None
            cur = cur[key]
        elif dataclasses.is_dataclass(cur) and isinstance(key, str) and hasattr(cur, key):
            cur = getattr(cur, key)
        else:
            return None
    return cur


# ---------------- CompiledSchema & TypeCompiler ----------------


class _StandardSchemaProxy(Generic[T]):
    """Standard Schema v1 ``['~standard']`` interface with optional warning promotion."""

    def __init__(
        self,
        compiled: CompiledSchema[T],
        *,
        fail_on_warn: bool = False,
        on_warnings: Callable[[list[dict[str, Any]]], None] | None = None,
    ) -> None:
        self._compiled = compiled
        self._fail_on_warn = fail_on_warn
        self._on_warnings = on_warnings

    @property
    def version(self) -> int:
        """Standard Schema protocol version (``1``)."""
        return 1

    @property
    def vendor(self) -> str:
        """Vendor identifier (``"decl-lang"``)."""
        return "decl-lang"

    def validate(self, value: Any) -> dict[str, Any]:
        """Validate ``value`` returning ``{'value': ...}`` or ``{'issues': [...]}``."""
        outcome = self._compiled.safe_parse(value)
        if outcome["warnings"] and self._on_warnings is not None:
            self._on_warnings(outcome["warnings"])
        fail_issues = (
            outcome["issues"]
            if self._fail_on_warn
            else [it for it in outcome["issues"] if it["severity"] == "error"]
        )
        if not outcome["ok"] or fail_issues:
            std_issues = [
                {"message": it["message"], **({"path": it["path"]} if it["path"] else {})}
                for it in fail_issues
            ]
            return {"issues": std_issues}
        return {"value": outcome["value"]}


class CompiledSchema(Generic[T]):
    """Compiled validator handle pairing ``CompiledModel`` cache with optional fast path."""

    def __init__(
        self,
        schema: SchemaType[T],
        envelope: dict[str, Any],
        model: CompiledModel,
        *,
        schemas_by_name: Mapping[str, SchemaType[Any]] | None = None,
        anon_root_name: str | None = None,
        default_mode: Literal["auto", "core"] = "auto",
        is_pure_structural: bool = False,
        fast_root_rt: dict[str, Any] | None = None,
        max_int_bits: int | None = None,
        fail_on_warn: bool = False,
        on_warnings: Callable[[list[dict[str, Any]]], None] | None = None,
    ) -> None:
        self._schema = schema
        self._envelope = envelope
        self._model = model
        self._schemas_by_name: dict[str, SchemaType[Any]] = dict(schemas_by_name or {})
        self._anon_root_name = anon_root_name
        self._default_mode: Literal["auto", "core"] = default_mode
        self._is_pure_structural = is_pure_structural
        self._fast_root_rt = fast_root_rt
        self._max_int_bits = max_int_bits
        self._fail_on_warn = fail_on_warn
        self._on_warnings = on_warnings
        self._standard = _StandardSchemaProxy(
            self, fail_on_warn=fail_on_warn, on_warnings=on_warnings
        )

    @property
    def schema(self) -> SchemaType[T]:
        """Root ``SchemaType`` descriptor."""
        return self._schema

    @property
    def envelope(self) -> dict[str, Any]:
        """Normalized single-module ``decl-ir/v1`` envelope."""
        return self._envelope

    def to_ir(self) -> dict[str, Any]:
        """Return the underlying single-module ``decl-ir/v1`` envelope."""
        return self._envelope

    toIr = to_ir

    @property
    def model(self) -> CompiledModel:
        """Cached Stage 1 ``CompiledModel`` backing this compiled schema."""
        return self._model

    @property
    def is_pure_structural(self) -> bool:
        """Whether the schema contains only pure structural constraints."""
        return self._is_pure_structural

    @property
    def uses_fast_path(self) -> bool:
        """Whether ``mode='auto'`` executes through the structural fast validator."""
        return self._is_pure_structural and self._default_mode == "auto"

    def __getitem__(self, key: str) -> Any:
        """Return Standard Schema v1 descriptor for ``schema['~standard']``."""
        if key == "~standard":
            return {
                "version": self._standard.version,
                "vendor": self._standard.vendor,
                "validate": self._standard.validate,
            }
        raise KeyError(key)

    def with_standard_options(
        self,
        options: Mapping[str, Any] | None = None,
        *,
        fail_on_warn: bool | None = None,
        on_warnings: Callable[[list[dict[str, Any]]], None] | None = None,
    ) -> CompiledSchema[T]:
        """Return a shallow wrapper with updated Standard Schema options."""
        opts = options or {}
        eff_fail = (
            fail_on_warn
            if fail_on_warn is not None
            else bool(
                opts.get(
                    "fail_on_warn",
                    opts.get("failOnWarn", self._fail_on_warn),
                )
            )
        )
        eff_on_warn = (
            on_warnings
            if on_warnings is not None
            else opts.get("on_warnings", opts.get("onWarnings", self._on_warnings))
        )
        return CompiledSchema(
            self._schema,
            self._envelope,
            self._model,
            schemas_by_name=self._schemas_by_name,
            anon_root_name=self._anon_root_name,
            default_mode=self._default_mode,
            is_pure_structural=self._is_pure_structural,
            fast_root_rt=self._fast_root_rt,
            max_int_bits=self._max_int_bits,
            fail_on_warn=eff_fail,
            on_warnings=eff_on_warn,
        )

    withStandardOptions = with_standard_options

    def standard_validate(self, value: Any, *, fail_on_warn: bool = False) -> dict[str, Any]:
        """Validate ``value`` using Standard Schema v1 result shape."""
        return _StandardSchemaProxy(
            self, fail_on_warn=fail_on_warn, on_warnings=self._on_warnings
        ).validate(value)

    def _run_fast(
        self,
        raw: Any,
        *,
        from_json: bool,
        max_int_bits: int | None,
    ) -> dict[str, Any]:
        assert self._fast_root_rt is not None
        diags: list[dict[str, Any]] = []
        bound_val: Any = None
        failed = False
        try:
            bound_val = _fast_bind(raw, self._fast_root_rt, ["__value"], diags, from_json=from_json)
        except _FastTaint:
            failed = True
        sorted_diags = sort_diags(diags)
        issues = [
            core_diag_to_schema_issue(
                {
                    "file": "<schema>",
                    "code": d.get("code"),
                    "id": d.get("id"),
                    "severity": d["severity"],
                    "message": d["message"],
                    "path": d["path"],
                },
                strip_root="__value",
            )
            for d in sorted_diags
        ]
        if not failed and not any(it["severity"] == "error" for it in issues):
            _check_precision_limits(
                bound_val, self._schema, self._schemas_by_name, max_int_bits, [], issues
            )
        ok = not failed and not any(it["severity"] == "error" for it in issues)
        warnings = [it for it in issues if it["severity"] != "error"]
        return {
            "ok": ok,
            "value": bound_val if ok else None,
            "issues": issues,
            "warnings": warnings,
        }

    def _run_core(
        self,
        bound_input: dict[str, Any],
        *,
        use_ref_path: bool = True,
        max_int_bits: int | None = None,
        host_issues: Sequence[dict[str, Any]] = (),
    ) -> dict[str, Any]:
        if host_issues:
            issues = list(host_issues)
            return {"ok": False, "value": None, "issues": issues, "warnings": []}
        ev_res = self._model.evaluate(inputs={"__value": bound_input}, outputs=["__value"])
        issues = [core_diag_to_schema_issue(d, strip_root="__value") for d in ev_res["diagnostics"]]
        warnings = [it for it in issues if it["severity"] != "error"]
        if not ev_res["ok"]:
            return {"ok": False, "value": None, "issues": issues, "warnings": warnings}
        cv = ev_res["outputs_value"]["__value"]
        host_val = _core_value_to_host(
            cv,
            schema=self._schema,
            schemas_by_name=self._schemas_by_name,
            use_ref_path=use_ref_path,
        )
        _check_precision_limits(
            host_val, self._schema, self._schemas_by_name, max_int_bits, [], issues
        )
        ok = not any(it["severity"] == "error" for it in issues)
        warnings = [it for it in issues if it["severity"] != "error"]
        return {"ok": ok, "value": host_val if ok else None, "issues": issues, "warnings": warnings}

    def _effective_mode(
        self,
        mode: Literal["auto", "core"] | None,
        engine_mode: Literal["auto", "core"] | None,
    ) -> Literal["auto", "core"]:
        if engine_mode is not None:
            return engine_mode
        if mode is not None:
            return mode
        return self._default_mode

    def safe_parse(
        self,
        value: Any,
        *,
        mode: Literal["auto", "core"] | None = None,
        engine_mode: Literal["auto", "core"] | None = None,
        max_int_bits: int | None = None,
    ) -> dict[str, Any]:
        """Validate and decode an in-memory Python value without raising."""
        eff_bits = max_int_bits if max_int_bits is not None else self._max_int_bits
        eff_mode = self._effective_mode(mode, engine_mode)
        use_fast = (
            eff_mode == "auto" and self._is_pure_structural and self._fast_root_rt is not None
        )
        if use_fast:
            # Convert dataclasses/UNSET/QuantityValue to plain mappings for structural fast bind
            if dataclasses.is_dataclass(value) and not isinstance(value, type):
                host_issues: list[dict[str, Any]] = []
                cv = _host_to_core_value(
                    value,
                    self._schema,
                    schemas_by_name=self._schemas_by_name,
                    strict_float=True,
                    host_issues=host_issues,
                )
                if host_issues:
                    return {"ok": False, "value": None, "issues": host_issues, "warnings": []}
                raw = _core_value_to_host(
                    cv,
                    schema=self._schema,
                    schemas_by_name=self._schemas_by_name,
                    use_ref_path=False,
                )
                return self._run_fast(raw, from_json=False, max_int_bits=eff_bits)
            if isinstance(value, QuantityValue):
                return self._run_fast(dict(value), from_json=False, max_int_bits=eff_bits)
            return self._run_fast(value, from_json=False, max_int_bits=eff_bits)
        host_issues = []
        cv = _host_to_core_value(
            value,
            self._schema,
            schemas_by_name=self._schemas_by_name,
            strict_float=True,
            host_issues=host_issues,
        )
        return self._run_core(core_input_value(cv), max_int_bits=eff_bits, host_issues=host_issues)

    safeParse = safe_parse

    def safe_parse_json(
        self,
        json_text: str,
        *,
        mode: Literal["auto", "core"] | None = None,
        engine_mode: Literal["auto", "core"] | None = None,
        max_int_bits: int | None = None,
    ) -> dict[str, Any]:
        """Parse RFC 8259 JSON text and validate/materialize it without raising."""
        eff_bits = max_int_bits if max_int_bits is not None else self._max_int_bits
        eff_mode = self._effective_mode(mode, engine_mode)
        use_fast = (
            eff_mode == "auto" and self._is_pure_structural and self._fast_root_rt is not None
        )
        if use_fast:
            try:
                parsed = parse_json_lossless(json_text)
            except Exception:
                issue = {
                    "code": "E6004",
                    "severity": "error",
                    "message": "bound document is not well-formed JSON",
                    "path": [],
                    "decl_path": "$",
                }
                return {"ok": False, "value": None, "issues": [issue], "warnings": []}
            return self._run_fast(
                _raw_host_from_parsed_json(parsed), from_json=True, max_int_bits=eff_bits
            )
        return self._run_core(core_input_json(json_text), max_int_bits=eff_bits)

    safeParseJson = safe_parse_json

    def parse(
        self,
        value: Any,
        *,
        mode: Literal["auto", "core"] | None = None,
        engine_mode: Literal["auto", "core"] | None = None,
        max_int_bits: int | None = None,
    ) -> T:
        """Validate and decode ``value``, raising ``SchemaError`` on errors."""
        res = self.safe_parse(value, mode=mode, engine_mode=engine_mode, max_int_bits=max_int_bits)
        if not res["ok"]:
            raise SchemaError(res["issues"])
        return res["value"]

    def parse_json(
        self,
        json_text: str,
        *,
        mode: Literal["auto", "core"] | None = None,
        engine_mode: Literal["auto", "core"] | None = None,
        max_int_bits: int | None = None,
    ) -> T:
        """Parse and validate JSON text, raising ``SchemaError`` on errors."""
        res = self.safe_parse_json(
            json_text, mode=mode, engine_mode=engine_mode, max_int_bits=max_int_bits
        )
        if not res["ok"]:
            raise SchemaError(res["issues"])
        return res["value"]

    parseJson = parse_json

    def parse_as(
        self,
        target_cls: type[_ModelT],
        value: Any,
        *,
        mode: Literal["auto", "core"] | None = None,
        engine_mode: Literal["auto", "core"] | None = None,
        max_int_bits: int | None = None,
    ) -> _ModelT:
        """Validate ``value`` and instantiate it recursively into ``target_cls``."""
        decoded = self.parse(value, mode=mode, engine_mode=engine_mode, max_int_bits=max_int_bits)
        return _instantiate_target(decoded, target_cls)

    def parse_json_as(
        self,
        target_cls: type[_ModelT],
        json_text: str,
        *,
        mode: Literal["auto", "core"] | None = None,
        engine_mode: Literal["auto", "core"] | None = None,
        max_int_bits: int | None = None,
    ) -> _ModelT:
        """Parse, validate, and instantiate JSON text recursively into ``target_cls``."""
        decoded = self.parse_json(
            json_text, mode=mode, engine_mode=engine_mode, max_int_bits=max_int_bits
        )
        return _instantiate_target(decoded, target_cls)

    def validate(
        self,
        value: Any,
        *,
        mode: Literal["auto", "core"] | None = None,
        engine_mode: Literal["auto", "core"] | None = None,
        max_int_bits: int | None = None,
    ) -> list[dict[str, Any]]:
        """Validate ``value`` and return normalized ``SchemaIssue`` entries."""
        return list(
            self.safe_parse(value, mode=mode, engine_mode=engine_mode, max_int_bits=max_int_bits)[
                "issues"
            ]
        )

    def check(self, value: Any, *, mode: Literal["auto", "core"] | None = None) -> bool:
        """Return ``True`` when ``value`` passes schema validation with zero error diagnostics."""
        return bool(self.safe_parse(value, mode=mode)["ok"])

    def check_json(self, json_text: str, *, mode: Literal["auto", "core"] | None = None) -> bool:
        """Return ``True`` when ``json_text`` parses and validates with zero error diagnostics."""
        return bool(self.safe_parse_json(json_text, mode=mode)["ok"])

    def errors(
        self, value: Any, *, mode: Literal["auto", "core"] | None = None
    ) -> list[dict[str, Any]]:
        """Return all normalized ``SchemaIssue`` entries emitted while validating ``value``."""
        return list(self.safe_parse(value, mode=mode)["issues"])

    def errors_json(
        self, json_text: str, *, mode: Literal["auto", "core"] | None = None
    ) -> list[dict[str, Any]]:
        """Return all normalized ``SchemaIssue`` entries emitted while validating ``json_text``."""
        return list(self.safe_parse_json(json_text, mode=mode)["issues"])

    def _strip_spec(self) -> dict[str, str]:
        spec: dict[str, str] = {"input_name": "__value"}
        if self._anon_root_name:
            spec["type_name"] = self._anon_root_name
        return spec

    def dependencies(self) -> dict[str, Any]:
        """Return the cached static compile-time forward/reverse dependency graph."""
        return self._model.dependencies(strip_root=self._strip_spec())

    def deps_of(self, node_id: str, *, transitive: bool = False) -> list[str]:
        """Return direct or transitive static upstream dependencies of ``node_id``."""
        return self._model.deps_of(
            node_id,
            transitive=transitive,
            strip_root=self._strip_spec(),
        )

    depsOf = deps_of

    def dependents_of(self, node_id: str, *, transitive: bool = False) -> list[str]:
        """Return direct or transitive static downstream dependents of ``node_id``."""
        return self._model.dependents_of(
            node_id,
            transitive=transitive,
            strip_root=self._strip_spec(),
        )

    dependentsOf = dependents_of

    def trace_dependencies(self, doc: Any) -> dict[str, Any]:
        """Run an opt-in tracked evaluation returning instance/constraint/reference dependencies."""
        host_issues: list[dict[str, Any]] = []
        cv = _host_to_core_value(
            doc,
            self._schema,
            schemas_by_name=self._schemas_by_name,
            strict_float=True,
            host_issues=host_issues,
        )
        if host_issues:
            return {
                "ok": False,
                "issues": host_issues,
                "instances": [],
                "instancesByType": {},
                "refs": [],
                "outboundRefs": {},
                "inboundRefs": {},
                "constraints": [],
                "forward": {},
                "reverse": {},
                "forwardTransitive": {},
                "reverseTransitive": {},
            }
        return self._trace_core_input(core_input_value(cv))

    traceDependencies = trace_dependencies

    def trace_dependencies_json(self, json_text: str) -> dict[str, Any]:
        """Run an opt-in tracked evaluation over JSON text returning runtime dependencies."""
        return self._trace_core_input(core_input_json(json_text))

    traceDependenciesJson = trace_dependencies_json

    def _trace_core_input(self, bound_input: dict[str, Any]) -> dict[str, Any]:
        trace = self._model.trace_dependencies(
            inputs={"__value": bound_input},
            strip_root="__value",
            outputs=["__value"],
        )
        result: dict[str, Any] = {
            "ok": trace["ok"],
            "issues": list(trace["issues"]),
            "instances": trace["instances"],
            "instancesByType": trace["instancesByType"],
            "refs": trace["refs"],
            "outboundRefs": trace["outboundRefs"],
            "inboundRefs": trace["inboundRefs"],
            "constraints": trace["constraints"],
            "forward": trace["forward"],
            "reverse": trace["reverse"],
            "forwardTransitive": trace["forwardTransitive"],
            "reverseTransitive": trace["reverseTransitive"],
        }
        ov = trace.get("outputs_value") or {}
        if trace["ok"] and "__value" in ov:
            host_val = _core_value_to_host(
                ov["__value"],
                schema=self._schema,
                schemas_by_name=self._schemas_by_name,
                use_ref_path=True,
            )
            _check_precision_limits(
                host_val,
                self._schema,
                self._schemas_by_name,
                self._max_int_bits,
                [],
                result["issues"],
            )
            if any(it["severity"] == "error" for it in result["issues"]):
                result["ok"] = False
            else:
                result["value"] = host_val
        return result


class _TypeCompilerClass:
    """Factory compiling ``SchemaType`` descriptors or bundles into ``CompiledSchema``."""

    @staticmethod
    def compile(
        schema_or_spec: SchemaType[T] | Mapping[str, Any],
        options: Mapping[str, Any] | None = None,
        *,
        types: Mapping[str, SchemaType[Any]] | None = None,
        diagnostics: Sequence[DiagnosticDef] = (),
        dimensions: Sequence[Mapping[str, Any]] = (),
        units: Sequence[Mapping[str, Any]] = (),
        consts: Mapping[str, Any] | None = None,
        mode: Literal["auto", "core"] | None = None,
        engine_mode: Literal["auto", "core"] | None = None,
        module_id: str | None = None,
        max_int_bits: int | None = None,
    ) -> CompiledSchema[T]:
        """Compile a schema descriptor (or ``types``/``root`` bundle) into ``CompiledSchema``."""
        opts = options or {}
        eff_mod_id = module_id or str(opts.get("module_id") or opts.get("moduleId") or "<schema>")
        eff_max_bits = (
            max_int_bits
            if max_int_bits is not None
            else opts.get("max_int_bits", opts.get("maxIntBits"))
        )
        spec_mode = (
            schema_or_spec.get("mode") or schema_or_spec.get("engineMode")
            if isinstance(schema_or_spec, Mapping)
            else None
        )
        opt_mode = opts.get("mode") or opts.get("engineMode")
        eff_mode: Literal["auto", "core"] = engine_mode or mode or opt_mode or spec_mode or "auto"
        envelope, root_schema, schemas_by_name, anon_root_name = _build_schema_ir_bundle(
            schema_or_spec,
            types=types,
            diagnostics=diagnostics,
            dimensions=dimensions,
            units=units,
            consts=consts,
            module_id=eff_mod_id,
        )
        struct_diags = validate_ir_envelope(envelope, eff_mod_id)
        if struct_diags:
            issues = [core_diag_to_schema_issue(d, strip_root="__value") for d in struct_diags]
            raise SchemaError(issues, struct_diags[0]["message"])

        res = compile_model(envelope)
        if not res["ok"] or res["model"] is None:
            issues = [
                core_diag_to_schema_issue(d, strip_root="__value") for d in res["diagnostics"]
            ]
            msg = issues[0]["message"] if issues else "compilation failed"
            raise SchemaError(issues, f"schema compilation failed: {msg}")

        pure = is_pure_structural_envelope(envelope)
        compiled_model: CompiledModel = res["model"]
        fast_root_rt = compiled_model._resolve_input_rt("__value") if pure else None
        return CompiledSchema(
            root_schema,
            envelope,
            compiled_model,
            schemas_by_name=schemas_by_name,
            anon_root_name=anon_root_name,
            default_mode=eff_mode,
            is_pure_structural=pure,
            fast_root_rt=fast_root_rt,
            max_int_bits=eff_max_bits,
        )

    @staticmethod
    def validate_ir(envelope: dict[str, Any]) -> list[dict[str, Any]]:
        """Validate structural invariants of a ``decl-ir/v1`` envelope."""
        return validate_ir_envelope(envelope)

    validateIr = validate_ir


TypeCompiler = _TypeCompilerClass()


__all__ = [
    "ABSENT",
    "UNSET",
    "Assert",
    "AssertRule",
    "CompiledSchema",
    "Diagnostic",
    "DiagnosticCallTail",
    "DiagnosticDef",
    "Expr",
    "F",
    "FieldProxy",
    "QuantityValue",
    "RefPath",
    "SchemaError",
    "SchemaExpr",
    "SchemaType",
    "Type",
    "TypeCompiler",
    "When",
    "WhenRule",
    "build_schema_ir_envelope",
    "ctx",
    "is_pure_structural_envelope",
    "lift_literal_to_ir",
    "resolve_ref",
    "schema_from_type",
    "std",
    "to_ir_expr",
    "tpl",
]
