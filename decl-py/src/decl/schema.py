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
import dataclasses
import functools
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
    cmp_path,
    dot_spellable,
    is_bool,
    is_float,
    is_int,
    is_str,
    js_num_str,
    path_str,
    seg_text,
)
from .subsume import subsumes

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
        return {"k": "string", "v": value if type(value) is str else str(value)}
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
    if is_str(a) and is_str(b):
        return a == b
    return False


def _step_schema_target(
    cur: SchemaType[Any],
    schemas_by_name: Mapping[str, SchemaType[Any]] | None = None,
) -> SchemaType[Any] | None:
    kind = cur.meta.get("kind")
    if kind in ("optional", "default", "refine"):
        return cur.meta.get("inner_schema")
    if kind == "reftype":
        hit = cur.meta.get("ref_target")
        if hit is None and schemas_by_name is not None:
            rname = cur.meta.get("ref_target_name")
            if rname:
                hit = schemas_by_name.get(str(rname))
        return hit
    if kind == "nullable":
        return cur.meta.get("nullable_inner")
    return None


def _resolve_schema_target(
    schema: SchemaType[Any] | None,
    schemas_by_name: Mapping[str, SchemaType[Any]] | None = None,
) -> SchemaType[Any] | None:
    if schema is None:
        return None
    cur: SchemaType[Any] = schema
    for _ in range(8):
        nxt = _step_schema_target(cur, schemas_by_name)
        if nxt is None:
            return cur
        cur = nxt
    seen: set[int] = {id(cur)}
    while True:
        nxt = _step_schema_target(cur, schemas_by_name)
        if nxt is None or id(nxt) in seen:
            break
        seen.add(id(nxt))
        cur = nxt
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
        return {"k": "string", "v": value if type(value) is str else str(value)}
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
            ks = k if type(k) is str else str(k)
            cs = prop_map.get(ks) or val_schema
            seg: Any = Key(ks) if is_map else ks
            entries.append(
                (
                    ks,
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


# ---------------- Pure structural fast plan ----------------

_FAST_TAINT = object()
_FAST_MISSING = object()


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


def _collect_union_obj_schemas(
    schema: SchemaType[Any] | None,
    schemas_by_name: Mapping[str, SchemaType[Any]],
    out: dict[str, SchemaType[Any]],
    seen: set[int] | None = None,
) -> None:
    if schema is None:
        return
    if seen is None:
        seen = set()
    if id(schema) in seen:
        return
    seen.add(id(schema))
    resolved = _resolve_schema_target(schema, schemas_by_name)
    if resolved is None:
        return
    kind = resolved.meta.get("kind")
    if kind == "union":
        for arm in resolved.meta.get("arms") or ():
            _collect_union_obj_schemas(arm, schemas_by_name, out, seen)
    elif kind == "object" and resolved.meta.get("name"):
        out[str(resolved.meta["name"])] = resolved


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


def _extract_fast_tail(rt: Mapping[str, Any]) -> tuple[str | None, str] | None:
    tail = rt.get("tail")
    if isinstance(tail, Mapping) and tail.get("t") == "inline":
        txt = "".join(part for part in tail.get("template", ()) if isinstance(part, str))
        name = rt.get("name")
        return (str(name) if name is not None else None, txt)
    return None


def _fast_lit_set(leaf: Mapping[str, Any], dn: str) -> list[Any] | None:
    m = next((x for x in leaf["members"] if x["name"] == dn), None)
    ty = m.get("type") if m else None
    if ty is None:
        return None
    if ty["t"] == "lit":
        return [ty["v"]]
    if ty["t"] == "union" and all(a["t"] == "lit" for a in ty["arms"]):
        return [a["v"] for a in ty["arms"]]
    return None


def _build_py_single_disc(
    field: str, leaves: list[tuple[dict[str, Any], dict[str, list[Any]]]]
) -> tuple[str, str, dict[Any, dict[str, Any]]] | None:
    kind: str | None = None
    for _, disc_sets in leaves:
        vals = disc_sets.get(field)
        if not vals:
            return None
        for v in vals:
            if is_str(v):
                vtype = "str"
            elif is_bool(v):
                vtype = "bool"
            elif is_int(v):
                vtype = "int"
            else:
                return None
            if kind is None:
                kind = vtype
            elif kind != vtype:
                return None
    if kind is None:
        return None
    mapping: dict[Any, dict[str, Any]] = {}
    for leaf_plan, disc_sets in leaves:
        for v in disc_sets[field]:
            if v in mapping:
                return None
            mapping[v] = leaf_plan
    return (field, kind, mapping)


def _compile_fast_plan(
    rt: Mapping[str, Any],
    schema: SchemaType[Any] | None,
    schemas_by_name: Mapping[str, SchemaType[Any]],
    cache: dict[tuple[int, int], dict[str, Any]],
) -> dict[str, Any]:
    resolved = _resolve_schema_target(schema, schemas_by_name)
    key = (id(rt), id(resolved) if resolved is not None else 0)
    cached = cache.get(key)
    if cached is not None:
        return cached
    tail = _extract_fast_tail(rt)
    t = rt["t"]
    if t == "prim":
        wants_bigint = bool(resolved is not None and resolved.meta.get("bigint"))
        plan: dict[str, Any] = {
            "t": "prim",
            "name": rt["name"],
            "wants_bigint": wants_bigint,
            "fail_msg": f"expected {rt['name']}",
            "tail": tail,
        }
        cache[key] = plan
        return plan
    if t == "lit":
        v = rt["v"]
        lit_kind = (
            "null"
            if v is None
            else (
                "bool"
                if is_bool(v)
                else ("int" if is_int(v) else ("float" if is_float(v) else "str"))
            )
        )
        plan = {
            "t": "lit",
            "v": v,
            "lit_kind": lit_kind,
            "fail_msg": f"expected {_fast_lit_str(v)}",
            "tail": tail,
        }
        cache[key] = plan
        return plan
    if t == "range":
        wants_bigint = bool(resolved is not None and resolved.meta.get("bigint"))
        excl = bool(rt["excl"])
        lo = rt["lo"]
        hi = rt["hi"]
        plan = {
            "t": "range",
            "base": rt["base"],
            "lo": lo,
            "hi": hi,
            "excl": excl,
            "wants_bigint": wants_bigint,
            "type_msg": f"expected {rt['base']} in range",
            "range_msg": f"out of range {_num_str(lo)}..{'<' if excl else ''}{_num_str(hi)}",
            "tail": tail,
        }
        cache[key] = plan
        return plan
    if t == "pattern":
        plan = {
            "t": "pattern",
            "re": rt["re"],
            "fail_msg": f"does not match /{rt['src']}/",
            "tail": tail,
        }
        cache[key] = plan
        return plan
    if t == "arr":
        elem_schema = resolved.meta.get("elem_schema") if resolved is not None else None
        lo = rt.get("lo")
        hi = rt.get("hi")
        plan = {
            "t": "arr",
            "lo": lo,
            "hi": hi,
            "tail": tail,
        }
        cache[key] = plan
        plan["elem"] = _compile_fast_plan(rt["elem"], elem_schema, schemas_by_name, cache)
        return plan
    if t == "map":
        key_schema = resolved.meta.get("key_schema") if resolved is not None else None
        val_schema = resolved.meta.get("val_schema") if resolved is not None else None
        plan = {"t": "map", "tail": tail}
        cache[key] = plan
        plan["key"] = _compile_fast_plan(rt["key"], key_schema, schemas_by_name, cache)
        plan["val"] = _compile_fast_plan(rt["val"], val_schema, schemas_by_name, cache)
        return plan
    if t == "rec":
        rec_name = rt.get("name")
        plan = {
            "t": "rec",
            "open": bool(rt.get("open")),
            "closed_suffix": f" {rec_name}" if rec_name else "",
            "tail": tail,
        }
        cache[key] = plan
        prop_schemas = (resolved.meta.get("prop_schemas") or {}) if resolved is not None else {}
        declared_names: set[str] = set()
        members: list[tuple[str, bool, tuple[dict[str, Any], ...]]] = []
        for mem in rt["members"]:
            mname = str(mem["name"])
            declared_names.add(mname)
            ms = prop_schemas.get(mname)
            mtypes = mem.get("conj") or ([mem["type"]] if mem.get("type") else ())
            compiled_sub = tuple(
                _compile_fast_plan(mty, ms, schemas_by_name, cache) for mty in mtypes
            )
            members.append((mname, mem["kind"] != "opt", compiled_sub))
        plan["declared"] = frozenset(declared_names)
        plan["members"] = tuple(members)
        return plan
    if t == "union":
        plan = {"t": "union", "tail": tail}
        cache[key] = plan
        arm_schemas = (resolved.meta.get("arms") or ()) if resolved is not None else ()
        rt_arms = rt["arms"]
        compiled_arms: list[dict[str, Any]] = []
        for idx, arm in enumerate(rt_arms):
            arm_s = arm_schemas[idx] if idx < len(arm_schemas) else resolved
            compiled_arms.append(_compile_fast_plan(arm, arm_s, schemas_by_name, cache))
        plan["arms"] = tuple(compiled_arms)

        leaf_rts = _fast_leaf_recs(rt)
        leaves: list[tuple[dict[str, Any], dict[str, list[Any]]]] = []
        top_disc_names: tuple[str, ...] = ()
        single_disc: tuple[str, str, dict[Any, dict[str, Any]]] | None = None
        if leaf_rts:
            arm_obj_schemas: dict[str, SchemaType[Any]] = {}
            _collect_union_obj_schemas(resolved, schemas_by_name, arm_obj_schemas)
            top_disc_names = tuple(
                str(m["name"])
                for m in leaf_rts[0]["members"]
                if all(_fast_lit_set(leaf, str(m["name"])) is not None for leaf in leaf_rts)
            )
            for leaf in leaf_rts:
                lname = leaf.get("name")
                ls = arm_obj_schemas.get(str(lname)) if lname else None
                leaf_plan = _compile_fast_plan(leaf, ls, schemas_by_name, cache)
                disc_sets: dict[str, list[Any]] = {}
                for m in leaf["members"]:
                    dn = str(m["name"])
                    vals = _fast_lit_set(leaf, dn)
                    if vals is not None:
                        disc_sets[dn] = vals
                leaves.append((leaf_plan, disc_sets))
            if len(top_disc_names) == 1:
                single_disc = _build_py_single_disc(top_disc_names[0], leaves)
        plan["leaves"] = tuple(leaves)
        plan["top_disc_names"] = top_disc_names
        plan["single_disc"] = single_disc
        return plan
    if t == "isectN":
        plan = {"t": "isectN", "tail": tail}
        cache[key] = plan
        plan["arms"] = tuple(
            _compile_fast_plan(arm, resolved, schemas_by_name, cache) for arm in rt["arms"]
        )
        return plan
    if t == "any":
        plan = {"t": "any", "tail": tail}
        cache[key] = plan
        return plan
    raise RuntimeError(f"fast validator: unhandled RT kind {t!r}")


def _fast_kind_matches_plan(raw: Any, plan: Mapping[str, Any], *, from_json: bool) -> bool:
    t = plan["t"]
    if t == "prim":
        n = plan["name"]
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
        return _value_eq(raw, plan["v"])
    if t == "range":
        if plan["base"] == "int":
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


def _route_py_union(
    raw: Mapping[str, Any],
    plan: Mapping[str, Any],
) -> dict[str, Any] | None:
    single_disc = plan["single_disc"]
    if single_disc is not None:
        field, kind, disc_map = single_disc
        lv = raw.get(field, _FAST_MISSING)
        if lv is _FAST_MISSING or lv is UNSET:
            return None
        if kind == "str" and is_str(lv):
            return disc_map.get(lv)
        if kind == "bool" and is_bool(lv):
            return disc_map.get(lv)
        if kind == "int" and is_int(lv):
            return disc_map.get(lv)
        return None
    cands = list(plan["leaves"])
    names: tuple[str, ...] = plan["top_disc_names"]
    while len(cands) > 1:
        if not names:
            first_disc = cands[0][1]
            names = tuple(dn for dn in first_disc if all(dn in leaf_disc for _, leaf_disc in cands))
        narrowed = False
        for dn in names:
            lv = raw.get(dn, _FAST_MISSING)
            if lv is _FAST_MISSING or lv is UNSET:
                continue
            kept = [
                pair
                for pair in cands
                if any(_value_eq(lv, target_v) for target_v in pair[1].get(dn, ()))
            ]
            if kept and len(kept) < len(cands):
                cands = kept
                narrowed = True
                names = ()
                break
        if not narrowed:
            break
    if len(cands) == 1:
        return cands[0][0]
    return None


def _fast_check(
    raw: Any,
    plan: Mapping[str, Any],
    *,
    from_json: bool,
    int_limit: int | None,
) -> bool:
    t = plan["t"]
    if t == "rec":
        if not isinstance(raw, Mapping):
            return False
        present_declared = 0
        for mname, req, mplans in plan["members"]:
            val = raw.get(mname, _FAST_MISSING)
            if val is _FAST_MISSING or val is UNSET:
                if req:
                    return False
                continue
            present_declared += 1
            for mp in mplans:
                if not _fast_check(val, mp, from_json=from_json, int_limit=int_limit):
                    return False
        if plan["open"] or len(raw) == present_declared:
            return True
        declared: frozenset[str] = plan["declared"]
        for ek, ev in raw.items():
            if ev is UNSET or (is_str(ek) and ek in declared):
                continue
            return False
        return True

    if t == "prim":
        n = plan["name"]
        if n == "string":
            return is_str(raw)
        if n == "int":
            return is_int(raw) and (
                int_limit is None or plan["wants_bigint"] or abs(raw) <= int_limit
            )
        if n == "uint":
            return (
                is_int(raw)
                and raw >= 0
                and (int_limit is None or plan["wants_bigint"] or raw <= int_limit)
            )
        if n == "float":
            return (is_float(raw) and math.isfinite(raw)) or (
                from_json and is_int(raw) and _exact_float(raw)
            )
        if n == "bool":
            return is_bool(raw)
        if n == "null":
            return raw is None
        return False

    if t == "lit":
        return _value_eq(raw, plan["v"])

    if t == "range":
        if plan["base"] == "int":
            if not is_int(raw):
                return False
            hi_ok = raw < plan["hi"] if plan["excl"] else raw <= plan["hi"]
            return (
                raw >= plan["lo"]
                and hi_ok
                and (int_limit is None or plan["wants_bigint"] or abs(raw) <= int_limit)
            )
        if is_float(raw) and math.isfinite(raw):
            cand = raw
        elif from_json and is_int(raw) and _exact_float(raw):
            cand = float(raw)
        else:
            return False
        hi_ok = cand < plan["hi"] if plan["excl"] else cand <= plan["hi"]
        return bool(cand >= plan["lo"] and hi_ok)

    if t == "pattern":
        return is_str(raw) and plan["re"].fullmatch(raw) is not None

    if t == "arr":
        if not isinstance(raw, list):
            return False
        lo, hi = plan["lo"], plan["hi"]
        if (lo is not None and len(raw) < lo) or (hi is not None and len(raw) > hi):
            return False
        elem_plan = plan["elem"]
        for item in raw:
            if not _fast_check(item, elem_plan, from_json=from_json, int_limit=int_limit):
                return False
        return True

    if t == "map":
        if not isinstance(raw, Mapping):
            return False
        key_plan = plan["key"]
        val_plan = plan["val"]
        for mk, mv in raw.items():
            if not is_str(mk):
                return False
            if not _fast_check(mk, key_plan, from_json=from_json, int_limit=int_limit):
                return False
            if not _fast_check(mv, val_plan, from_json=from_json, int_limit=int_limit):
                return False
        return True

    if t == "union":
        if isinstance(raw, Mapping) and plan["leaves"]:
            hit = _route_py_union(raw, plan)
            if hit is None:
                return False
            return _fast_check(raw, hit, from_json=from_json, int_limit=int_limit)
        for arm in plan["arms"]:
            if _fast_kind_matches_plan(raw, arm, from_json=from_json):
                return _fast_check(raw, arm, from_json=from_json, int_limit=int_limit)
        return False

    if t == "isectN":
        return all(
            _fast_check(raw, arm, from_json=from_json, int_limit=int_limit) for arm in plan["arms"]
        )

    if t == "any":
        return (
            raw is None
            or is_bool(raw)
            or is_int(raw)
            or (is_float(raw) and math.isfinite(raw))
            or is_str(raw)
            or isinstance(raw, (list, Mapping))
        )
    return False


def _fast_fail(
    plan: Mapping[str, Any],
    path: list[Any],
    diags: list[dict[str, Any]],
    msg: str,
    code: str = "E4001",
) -> Any:
    tail = plan["tail"]
    segs = list(path)
    if tail is not None:
        name, txt = tail
        diags.append(
            {
                "severity": "error",
                "id": name,
                "message": txt,
                "segs": segs,
                "code": "E4001",
            }
        )
    else:
        diags.append({"severity": "error", "message": msg, "segs": segs, "code": code})
    return _FAST_TAINT


def _fast_bind(
    raw: Any,
    plan: Mapping[str, Any],
    path: list[Any],
    diags: list[dict[str, Any]],
    *,
    from_json: bool,
) -> Any:
    t = plan["t"]
    if t == "prim":
        n = plan["name"]
        if n == "int" and is_int(raw):
            return raw
        if n == "uint" and is_int(raw) and raw >= 0:
            return raw
        if n == "float":
            if is_float(raw) and math.isfinite(raw):
                return 0.0 if raw == 0.0 else raw
            if from_json and is_int(raw) and _exact_float(raw):
                res_f = float(raw)
                return 0.0 if res_f == 0.0 else res_f
        if n == "bool" and is_bool(raw):
            return raw
        if n == "string" and is_str(raw):
            return raw
        if n == "null" and raw is None:
            return raw
        return _fast_fail(plan, path, diags, plan["fail_msg"])

    if t == "lit":
        if _value_eq(raw, plan["v"]):
            if is_float(raw) and raw == 0.0:
                return 0.0
            return raw
        return _fast_fail(plan, path, diags, plan["fail_msg"])

    if t == "range":
        cand = raw
        if plan["base"] == "float" and from_json and is_int(raw) and _exact_float(raw):
            cand = float(raw)
        ok = is_int(cand) if plan["base"] == "int" else (is_float(cand) and math.isfinite(cand))
        if not ok:
            return _fast_fail(plan, path, diags, plan["type_msg"])
        hi_ok = cand < plan["hi"] if plan["excl"] else cand <= plan["hi"]
        if cand >= plan["lo"] and hi_ok:
            if plan["base"] == "float" and cand == 0.0:
                return 0.0
            return cand
        return _fast_fail(plan, path, diags, plan["range_msg"])

    if t == "pattern":
        if is_str(raw) and plan["re"].fullmatch(raw) is not None:
            return raw
        return _fast_fail(plan, path, diags, plan["fail_msg"])

    if t == "arr":
        if not isinstance(raw, list):
            return _fast_fail(plan, path, diags, "expected array")
        lo, hi = plan["lo"], plan["hi"]
        if (lo is not None and len(raw) < lo) or (hi is not None and len(raw) > hi):
            return _fast_fail(plan, path, diags, f"array size {len(raw)} outside {lo}..{hi}")
        out_arr: list[Any] = []
        elem_plan = plan["elem"]
        depth = len(path)
        path.append(0)
        for idx, item in enumerate(raw):
            path[depth] = idx
            bound_item = _fast_bind(item, elem_plan, path, diags, from_json=from_json)
            out_arr.append(_CORE_ABSENT if bound_item is _FAST_TAINT else bound_item)
        path.pop()
        return out_arr

    if t == "map":
        if not isinstance(raw, Mapping):
            return _fast_fail(plan, path, diags, "expected map")
        out_map: dict[str, Any] = {}
        key_plan = plan["key"]
        val_plan = plan["val"]
        for mk, mv in raw.items():
            if not is_str(mk):
                diags.append(
                    {
                        "severity": "error",
                        "message": "expected string map key",
                        "segs": list(path),
                        "code": "E4001",
                    }
                )
                continue
            if _fast_bind(mk, key_plan, path, diags, from_json=from_json) is _FAST_TAINT:
                continue
            path.append(Key(mk))
            bound_mv = _fast_bind(mv, val_plan, path, diags, from_json=from_json)
            path.pop()
            if bound_mv is not _FAST_TAINT:
                out_map[mk] = bound_mv
        return out_map

    if t == "union":
        if isinstance(raw, Mapping) and plan["leaves"]:
            hit = _route_py_union(raw, plan)
            if hit is not None:
                return _fast_bind(raw, hit, path, diags, from_json=from_json)
            return _fast_fail(plan, path, diags, "no union arm matches discriminant")
        for arm in plan["arms"]:
            if _fast_kind_matches_plan(raw, arm, from_json=from_json):
                return _fast_bind(raw, arm, path, diags, from_json=from_json)
        return _fast_fail(plan, path, diags, "no union arm matches")

    if t == "isectN":
        cur = raw
        for arm in plan["arms"]:
            cur = _fast_bind(cur, arm, path, diags, from_json=from_json)
            if cur is _FAST_TAINT:
                return _FAST_TAINT
        return cur

    if t == "rec":
        if not isinstance(raw, Mapping):
            return _fast_fail(plan, path, diags, "expected record")
        out_rec: dict[str, Any] = {}
        present_count = 0
        depth = len(path)
        path.append("")
        for mname, req, mplans in plan["members"]:
            val = raw.get(mname, _FAST_MISSING)
            if val is not _FAST_MISSING and val is not UNSET:
                present_count += 1
                path[depth] = mname
                ok = True
                cur_val = val
                for mp in mplans:
                    cur_val = _fast_bind(cur_val, mp, path, diags, from_json=from_json)
                    if cur_val is _FAST_TAINT:
                        ok = False
                        break
                if ok:
                    out_rec[mname] = cur_val
            elif req:
                path[depth] = mname
                diags.append(
                    {
                        "severity": "error",
                        "message": f"required member {mname} missing",
                        "segs": list(path),
                        "code": "E4002",
                    }
                )
        if plan["open"] or len(raw) != present_count:
            declared: frozenset[str] = plan["declared"]
            open_rec = plan["open"]
            for ek, ev in raw.items():
                if ev is UNSET or (is_str(ek) and ek in declared):
                    continue
                if not is_str(ek):
                    diags.append(
                        {
                            "severity": "error",
                            "message": "expected string member key",
                            "segs": path[:depth],
                            "code": "E4001",
                        }
                    )
                    continue
                if open_rec:
                    out_rec[ek] = ev
                else:
                    path[depth] = ek
                    suffix = plan["closed_suffix"]
                    diags.append(
                        {
                            "severity": "error",
                            "message": f"undeclared member {ek} on closed record{suffix}",
                            "segs": list(path),
                            "code": "E4003",
                        }
                    )
        path.pop()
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
        return _fast_fail(plan, path, diags, "expected valid value")
    raise RuntimeError(f"fast validator: unhandled RT kind {t!r}")


def _diag_sort_cmp(a: dict[str, Any], b: dict[str, Any]) -> int:
    c = cmp_path(a["segs"], b["segs"])
    if c != 0:
        return c
    ai = a.get("id") or ""
    bi = b.get("id") or ""
    if ai < bi:
        return -1
    if ai > bi:
        return 1
    return 0


def _fast_diags_to_issues(diags: list[dict[str, Any]]) -> list[dict[str, Any]]:
    if not diags:
        return []
    ordered = diags if len(diags) == 1 else sorted(diags, key=functools.cmp_to_key(_diag_sort_cmp))
    out: list[dict[str, Any]] = []
    for d in ordered:
        segs = d["segs"]
        issue: dict[str, Any] = {}
        code = d.get("code")
        if code is not None:
            issue["code"] = code
        did = d.get("id")
        if did is not None:
            issue["id"] = did
        issue["severity"] = d["severity"]
        issue["message"] = d["message"]
        issue["path"] = [s.k if isinstance(s, Key) else s for s in segs]
        issue["decl_path"] = "$" if not segs else path_str(["$", *segs])
        out.append(issue)
    return out


def _compile_fast_jit(
    plan: dict[str, Any],
) -> tuple[Callable[[Any], bool], Callable[[Any], Any]] | None:
    """Compile specialized ``(jit_check, jit_parse)`` callables.

    Applies when ``from_json=False`` and ``max_int_bits=None``.
    """
    try:
        ns: dict[str, Any] = {
            "_type": type,
            "_int": int,
            "_bool": bool,
            "_float": float,
            "_str": str,
            "_list": list,
            "_dict": dict,
            "_len": len,
            "_id": id,
            "_isinstance": isinstance,
            "_Mapping": Mapping,
            "_isfinite": math.isfinite,
            "_MISSING": _FAST_MISSING,
            "_UNSET": UNSET,
            "_TAINT": _FAST_TAINT,
            "_value_eq": _value_eq,
            "_route_py_union": _route_py_union,
        }
        in_degree: dict[int, int] = {}
        in_cycle: set[int] = set()
        plan_by_id: dict[int, dict[str, Any]] = {}
        visiting: set[int] = set()

        def walk(p: dict[str, Any]) -> None:
            pid = id(p)
            in_degree[pid] = in_degree.get(pid, 0) + 1
            if pid in visiting:
                in_cycle.add(pid)
                return
            if pid in plan_by_id:
                return
            plan_by_id[pid] = p
            visiting.add(pid)
            pt = p["t"]
            if pt == "arr":
                walk(p["elem"])
            elif pt == "map":
                walk(p["key"])
                walk(p["val"])
            elif pt == "rec":
                for _, _, mplans in p["members"]:
                    for mp in mplans:
                        walk(mp)
            elif pt == "union":
                for arm in p["arms"]:
                    walk(arm)
                for lp, _ in p["leaves"]:
                    walk(lp)
            elif pt == "isectN":
                for arm in p["arms"]:
                    walk(arm)
            visiting.remove(pid)

        walk(plan)

        fn_ids: dict[int, int] = {}
        order: list[dict[str, Any]] = []

        def ensure_fn(p: dict[str, Any]) -> int:
            pid = id(p)
            idx = fn_ids.get(pid)
            if idx is None:
                idx = len(order)
                fn_ids[pid] = idx
                order.append(p)
            return idx

        ensure_fn(plan)
        for pid in in_cycle:
            ensure_fn(plan_by_id[pid])
        for pid, p in plan_by_id.items():
            if p["t"] in ("rec", "union", "isectN") or in_degree.get(pid, 0) > 1:
                ensure_fn(p)

        # Propagate whether a plan may alter float -0.0 or copy/normalize structure
        needs_copy_cache: dict[int, bool] = {}
        copy_visiting: set[int] = set()

        def arr_elem_transforms(p: dict[str, Any]) -> bool:
            pid = id(p)
            cached = needs_copy_cache.get(pid)
            if cached is not None:
                return cached
            if pid in copy_visiting:
                return True
            pt = p["t"]
            if pt == "prim":
                res = p["name"] == "float"
            elif pt == "lit":
                res = type(p["v"]) is float or type(p["v"]) not in (
                    type(None),
                    bool,
                    int,
                    str,
                )
            elif pt == "range":
                res = p["base"] == "float"
            elif pt == "pattern" or pt == "any":
                res = False
            else:
                copy_visiting.add(pid)
                res = any(arr_elem_transforms(arm) for arm in p["arms"]) if pt == "isectN" else True
                copy_visiting.remove(pid)
            needs_copy_cache[pid] = res
            return res

        const_idx = 0

        def next_const(prefix: str, val: Any) -> str:
            nonlocal const_idx
            cname = f"{prefix}{const_idx}"
            const_idx += 1
            ns[cname] = val
            return cname

        lit_cache: dict[int, tuple[str, Any]] = {}

        def lit_check_expr(v_expr: str, pv: Any) -> str:
            if pv is None:
                return f"({v_expr} is None)"
            ptv = type(pv)
            if ptv is bool:
                return f"({v_expr} is True)" if pv else f"({v_expr} is False)"
            if ptv is int:
                return f"(_type({v_expr}) is _int and {v_expr} == {pv!r})"
            if ptv is float and math.isfinite(pv):
                return f"(_type({v_expr}) is _float and {v_expr} == {pv!r})"
            if ptv is str:
                return f"(_type({v_expr}) is _str and {v_expr} == {pv!r})"
            cached = lit_cache.get(id(pv))
            if cached is None:
                cname = next_const("_lit_", pv)
                lit_cache[id(pv)] = (cname, pv)
            else:
                cname = cached[0]
            return f"_value_eq({v_expr}, {cname})"

        def kind_match_expr(v_expr: str, p: dict[str, Any]) -> str:
            pt = p["t"]
            if pt == "prim":
                n = p["name"]
                if n == "string":
                    return f"(_type({v_expr}) is _str)"
                if n == "int":
                    return f"(_type({v_expr}) is _int)"
                if n == "uint":
                    return f"(_type({v_expr}) is _int and {v_expr} >= 0)"
                if n == "float":
                    return f"(_type({v_expr}) is _float and _isfinite({v_expr}))"
                if n == "bool":
                    return f"(_type({v_expr}) is _bool)"
                if n == "null":
                    return f"({v_expr} is None)"
                return "False"
            if pt == "lit":
                return lit_check_expr(v_expr, p["v"])
            if pt == "range":
                if p["base"] == "int":
                    return f"(_type({v_expr}) is _int)"
                return f"(_type({v_expr}) is _float and _isfinite({v_expr}))"
            if pt == "pattern":
                return f"(_type({v_expr}) is _str)"
            if pt == "arr":
                return f"(_type({v_expr}) is _list or _isinstance({v_expr}, _list))"
            if pt in ("rec", "map"):
                return f"(_type({v_expr}) is _dict or _isinstance({v_expr}, _Mapping))"
            if pt == "any":
                return (
                    f"({v_expr} is None or _type({v_expr}) is _str or _type({v_expr}) is _int "
                    f"or _type({v_expr}) is _bool "
                    f"or (_type({v_expr}) is _float and _isfinite({v_expr})) "
                    f"or _type({v_expr}) is _dict or _type({v_expr}) is _list "
                    f"or _isinstance({v_expr}, (_list, _Mapping)))"
                )
            return "True"

        pat_cache: dict[int, str] = {}

        def pat_name(p: dict[str, Any]) -> str:
            pid = id(p)
            name = pat_cache.get(pid)
            if name is None:
                name = next_const("_fm_", p["re"].fullmatch)
                pat_cache[pid] = name
            return name

        decl_cache: dict[int, str] = {}

        def decl_name(p: dict[str, Any]) -> str:
            pid = id(p)
            name = decl_cache.get(pid)
            if name is None:
                name = next_const("_decl_", p["declared"])
                decl_cache[pid] = name
            return name

        var_counter = 0

        def next_var(prefix: str) -> str:
            nonlocal var_counter
            var_counter += 1
            return f"{prefix}_{var_counter}"

        def emit_check_fail_stmt(
            v_expr: str,
            p: dict[str, Any],
            lines: list[str],
            indent: str,
            ret_expr: str,
        ) -> None:
            pid = id(p)
            pt = p["t"]
            if pid in fn_ids and pt in ("rec", "union", "isectN"):
                lines.append(f"{indent}if not _c{fn_ids[pid]}({v_expr}): return {ret_expr}")
                return
            if pt == "prim":
                lines.append(f"{indent}if not {kind_match_expr(v_expr, p)}: return {ret_expr}")
                return
            if pt == "lit":
                lines.append(f"{indent}if not {lit_check_expr(v_expr, p['v'])}: return {ret_expr}")
                return
            if pt == "range":
                lo, hi, excl = p["lo"], p["hi"], p["excl"]
                op_hi = "<" if excl else "<="
                lo_s = (
                    repr(lo) if (type(lo) is int or math.isfinite(lo)) else next_const("_rng_", lo)
                )
                hi_s = (
                    repr(hi) if (type(hi) is int or math.isfinite(hi)) else next_const("_rng_", hi)
                )
                if p["base"] == "int":
                    cond = (
                        f"(_type({v_expr}) is _int and {v_expr} >= {lo_s} "
                        f"and {v_expr} {op_hi} {hi_s})"
                    )
                else:
                    cond = (
                        f"(_type({v_expr}) is _float and _isfinite({v_expr}) "
                        f"and {v_expr} >= {lo_s} and {v_expr} {op_hi} {hi_s})"
                    )
                lines.append(f"{indent}if not {cond}: return {ret_expr}")
                return
            if pt == "pattern":
                fnm = pat_name(p)
                lines.append(
                    f"{indent}if not (_type({v_expr}) is _str and {fnm}({v_expr}) is not None): "
                    f"return {ret_expr}"
                )
                return
            if pt == "any":
                lines.append(f"{indent}if not {kind_match_expr(v_expr, p)}: return {ret_expr}")
                return
            if pt == "arr" and pid not in fn_ids:
                lines.append(
                    f"{indent}if not (_type({v_expr}) is _list or _isinstance({v_expr}, _list)): "
                    f"return {ret_expr}"
                )
                lo, hi = p["lo"], p["hi"]
                if lo is not None and hi is not None:
                    lines.append(
                        f"{indent}if _len({v_expr}) < {lo} or _len({v_expr}) > {hi}: "
                        f"return {ret_expr}"
                    )
                elif lo is not None:
                    lines.append(f"{indent}if _len({v_expr}) < {lo}: return {ret_expr}")
                elif hi is not None:
                    lines.append(f"{indent}if _len({v_expr}) > {hi}: return {ret_expr}")
                item_v = next_var("_it")
                lines.append(f"{indent}for {item_v} in {v_expr}:")
                emit_check_fail_stmt(item_v, p["elem"], lines, indent + "    ", ret_expr)
                return
            lines.append(f"{indent}if not _c{ensure_fn(p)}({v_expr}): return {ret_expr}")

        def emit_parse_expr_or_stmts(
            v_expr: str,
            target_var: str,
            p: dict[str, Any],
            lines: list[str],
            indent: str,
        ) -> None:
            pid = id(p)
            pt = p["t"]
            if pid in fn_ids and pt in ("rec", "union", "isectN"):
                lines.append(f"{indent}{target_var} = _p{fn_ids[pid]}({v_expr})")
                lines.append(f"{indent}if {target_var} is _TAINT: return _TAINT")
                return
            if pt == "prim":
                n = p["name"]
                if n == "float":
                    lines.append(
                        f"{indent}if not (_type({v_expr}) is _float and _isfinite({v_expr})): "
                        "return _TAINT"
                    )
                    lines.append(f"{indent}{target_var} = 0.0 if {v_expr} == 0.0 else {v_expr}")
                else:
                    lines.append(f"{indent}if not {kind_match_expr(v_expr, p)}: return _TAINT")
                    lines.append(f"{indent}{target_var} = {v_expr}")
                return
            if pt == "lit":
                lines.append(f"{indent}if not {lit_check_expr(v_expr, p['v'])}: return _TAINT")
                if type(p["v"]) is float:
                    lines.append(f"{indent}{target_var} = 0.0 if {v_expr} == 0.0 else {v_expr}")
                else:
                    lines.append(f"{indent}{target_var} = {v_expr}")
                return
            if pt == "range":
                lo, hi, excl = p["lo"], p["hi"], p["excl"]
                op_hi = "<" if excl else "<="
                lo_s = (
                    repr(lo) if (type(lo) is int or math.isfinite(lo)) else next_const("_rng_", lo)
                )
                hi_s = (
                    repr(hi) if (type(hi) is int or math.isfinite(hi)) else next_const("_rng_", hi)
                )
                if p["base"] == "int":
                    lines.append(
                        f"{indent}if not (_type({v_expr}) is _int and {v_expr} >= {lo_s} "
                        f"and {v_expr} {op_hi} {hi_s}): return _TAINT"
                    )
                    lines.append(f"{indent}{target_var} = {v_expr}")
                else:
                    lines.append(
                        f"{indent}if not (_type({v_expr}) is _float and _isfinite({v_expr}) "
                        f"and {v_expr} >= {lo_s} and {v_expr} {op_hi} {hi_s}): return _TAINT"
                    )
                    lines.append(f"{indent}{target_var} = 0.0 if {v_expr} == 0.0 else {v_expr}")
                return
            if pt == "pattern":
                fnm = pat_name(p)
                lines.append(
                    f"{indent}if not (_type({v_expr}) is _str and {fnm}({v_expr}) is not None): "
                    "return _TAINT"
                )
                lines.append(f"{indent}{target_var} = {v_expr}")
                return
            if pt == "any":
                lines.append(f"{indent}if not {kind_match_expr(v_expr, p)}: return _TAINT")
                lines.append(f"{indent}{target_var} = {v_expr}")
                return
            if pt == "arr" and pid not in fn_ids:
                lines.append(
                    f"{indent}if not (_type({v_expr}) is _list or _isinstance({v_expr}, _list)): "
                    "return _TAINT"
                )
                lo, hi = p["lo"], p["hi"]
                if lo is not None and hi is not None:
                    lines.append(
                        f"{indent}if _len({v_expr}) < {lo} or _len({v_expr}) > {hi}: return _TAINT"
                    )
                elif lo is not None:
                    lines.append(f"{indent}if _len({v_expr}) < {lo}: return _TAINT")
                elif hi is not None:
                    lines.append(f"{indent}if _len({v_expr}) > {hi}: return _TAINT")
                elem_p = p["elem"]
                item_v = next_var("_it")
                if not arr_elem_transforms(elem_p):
                    lines.append(f"{indent}for {item_v} in {v_expr}:")
                    emit_check_fail_stmt(item_v, elem_p, lines, indent + "    ", "_TAINT")
                    lines.append(f"{indent}{target_var} = _list({v_expr})")
                else:
                    out_v = next_var("_arr")
                    ap_v = next_var("_ap")
                    bv_v = next_var("_bi")
                    lines.append(f"{indent}{out_v} = []")
                    lines.append(f"{indent}{ap_v} = {out_v}.append")
                    lines.append(f"{indent}for {item_v} in {v_expr}:")
                    emit_parse_expr_or_stmts(item_v, bv_v, elem_p, lines, indent + "    ")
                    lines.append(f"{indent}    {ap_v}({bv_v})")
                    lines.append(f"{indent}{target_var} = {out_v}")
                return
            lines.append(f"{indent}{target_var} = _p{ensure_fn(p)}({v_expr})")
            lines.append(f"{indent}if {target_var} is _TAINT: return _TAINT")

        src_chunks: list[str] = []
        i = 0
        while i < len(order):
            p = order[i]
            idx = i
            i += 1
            pt = p["t"]

            # Generate def _c{idx}(v)
            clines: list[str] = [f"def _c{idx}(v):"]
            if pt == "rec":
                clines.append(
                    "    if not (_type(v) is _dict or _isinstance(v, _Mapping)): return False"
                )
                members = p["members"]
                is_open = p["open"]
                all_req = all(req for _, req, _ in members)
                if not all_req:
                    clines.append("    _present = 0")
                for mname, req, mplans in members:
                    mv = next_var("_mv")
                    clines.append(f"    {mv} = v.get({mname!r}, _MISSING)")
                    if req:
                        clines.append(f"    if {mv} is _MISSING or {mv} is _UNSET: return False")
                        for mp in mplans:
                            emit_check_fail_stmt(mv, mp, clines, "    ", "False")
                    else:
                        clines.append(f"    if {mv} is not _MISSING and {mv} is not _UNSET:")
                        clines.append("        _present += 1")
                        for mp in mplans:
                            emit_check_fail_stmt(mv, mp, clines, "        ", "False")
                if not is_open:
                    dc = decl_name(p)
                    pres_expr = repr(len(members)) if all_req else "_present"
                    clines.append(f"    if _len(v) != {pres_expr}:")
                    clines.append("        for _ek, _ev in v.items():")
                    clines.append(
                        f"            if _ev is _UNSET or (_type(_ek) is _str and _ek in {dc}): "
                        "continue"
                    )
                    clines.append("            return False")
                clines.append("    return True")
            elif pt == "arr":
                clines.append(
                    "    if not (_type(v) is _list or _isinstance(v, _list)): return False"
                )
                lo, hi = p["lo"], p["hi"]
                if lo is not None and hi is not None:
                    clines.append(f"    if _len(v) < {lo} or _len(v) > {hi}: return False")
                elif lo is not None:
                    clines.append(f"    if _len(v) < {lo}: return False")
                elif hi is not None:
                    clines.append(f"    if _len(v) > {hi}: return False")
                clines.append("    for _it in v:")
                emit_check_fail_stmt("_it", p["elem"], clines, "        ", "False")
                clines.append("    return True")
            elif pt == "map":
                clines.append(
                    "    if not (_type(v) is _dict or _isinstance(v, _Mapping)): return False"
                )
                clines.append("    for _mk, _mv in v.items():")
                clines.append("        if _type(_mk) is not _str: return False")
                emit_check_fail_stmt("_mk", p["key"], clines, "        ", "False")
                emit_check_fail_stmt("_mv", p["val"], clines, "        ", "False")
                clines.append("    return True")
            elif pt == "union":
                has_leaves = bool(p["leaves"])
                if has_leaves:
                    clines.append("    if _type(v) is _dict or _isinstance(v, _Mapping):")
                    sd = p["single_disc"]
                    if sd is not None:
                        field, kind, disc_map = sd
                        tguard = {"str": "_str", "bool": "_bool", "int": "_int"}[kind]
                        cdisc_expr_map: dict[Any, int] = {}
                        for dv, lp in disc_map.items():
                            cdisc_expr_map[dv] = ensure_fn(lp)
                        # Defer binding fn refs via ns populated after exec
                        dname = next_const("_cdisc_raw_", cdisc_expr_map)
                        clines.append(f"        _dv = v.get({field!r})")
                        clines.append(f"        if _type(_dv) is not {tguard}: return False")
                        clines.append(f"        _fn = _CDISC[{dname!r}].get(_dv)")
                        clines.append("        if _fn is None: return False")
                        clines.append("        return _fn(v)")
                    else:
                        uname = next_const("_uplan_", p)
                        lmap = {id(lp): ensure_fn(lp) for lp, _ in p["leaves"]}
                        lname = next_const("_clmap_raw_", lmap)
                        clines.append(f"        _hit = _route_py_union(v, {uname})")
                        clines.append("        if _hit is None: return False")
                        clines.append(f"        return _CLMAP[{lname!r}][_id(_hit)](v)")
                for arm in p["arms"]:
                    clines.append(f"    if {kind_match_expr('v', arm)}:")
                    if arm["t"] in ("prim", "lit"):
                        clines.append("        return True")
                    else:
                        clines.append(f"        return _c{ensure_fn(arm)}(v)")
                clines.append("    return False")
            elif pt == "isectN":
                for arm in p["arms"]:
                    emit_check_fail_stmt("v", arm, clines, "    ", "False")
                clines.append("    return True")
            else:
                emit_check_fail_stmt("v", p, clines, "    ", "False")
                clines.append("    return True")
            src_chunks.append("\n".join(clines))

            # Generate def _p{idx}(v)
            plines: list[str] = [f"def _p{idx}(v):"]
            if pt == "rec":
                plines.append(
                    "    if not (_type(v) is _dict or _isinstance(v, _Mapping)): return _TAINT"
                )
                members = p["members"]
                is_open = p["open"]
                all_req = all(req for _, req, _ in members)
                if all_req:
                    lit_pairs: list[str] = []
                    for m_idx, (mname, _, mplans) in enumerate(members):
                        mv = f"_mv_{m_idx}"
                        plines.append(f"    {mv} = v.get({mname!r}, _MISSING)")
                        plines.append(f"    if {mv} is _MISSING or {mv} is _UNSET: return _TAINT")
                        cur = mv
                        for sub_idx, mp in enumerate(mplans):
                            bv = f"_b_{m_idx}_{sub_idx}"
                            emit_parse_expr_or_stmts(cur, bv, mp, plines, "    ")
                            cur = bv
                        lit_pairs.append(f"{mname!r}: {cur}")
                    dc = decl_name(p)
                    lit_dict = "{" + ", ".join(lit_pairs) + "}"
                    if is_open:
                        plines.append(f"    _out = {lit_dict}")
                        plines.append(f"    if _len(v) != {len(members)}:")
                        plines.append("        for _ek, _ev in v.items():")
                        plines.append("            if _ev is _UNSET: continue")
                        plines.append("            if _type(_ek) is not _str: return _TAINT")
                        plines.append(f"            if _ek not in {dc}: _out[_ek] = _ev")
                        plines.append("    return _out")
                    else:
                        plines.append(f"    if _len(v) != {len(members)}:")
                        plines.append("        for _ek, _ev in v.items():")
                        plines.append(
                            "            if _ev is _UNSET or "
                            f"(_type(_ek) is _str and _ek in {dc}): continue"
                        )
                        plines.append("            return _TAINT")
                        plines.append(f"    return {lit_dict}")
                else:
                    plines.append("    _out = {}")
                    plines.append("    _present = 0")
                    for m_idx, (mname, req, mplans) in enumerate(members):
                        mv = f"_mv_{m_idx}"
                        plines.append(f"    {mv} = v.get({mname!r}, _MISSING)")
                        if req:
                            plines.append(
                                f"    if {mv} is _MISSING or {mv} is _UNSET: return _TAINT"
                            )
                            plines.append("    _present += 1")
                            cur = mv
                            for sub_idx, mp in enumerate(mplans):
                                bv = f"_b_{m_idx}_{sub_idx}"
                                emit_parse_expr_or_stmts(cur, bv, mp, plines, "    ")
                                cur = bv
                            plines.append(f"    _out[{mname!r}] = {cur}")
                        else:
                            plines.append(f"    if {mv} is not _MISSING and {mv} is not _UNSET:")
                            plines.append("        _present += 1")
                            cur = mv
                            for sub_idx, mp in enumerate(mplans):
                                bv = f"_b_{m_idx}_{sub_idx}"
                                emit_parse_expr_or_stmts(cur, bv, mp, plines, "        ")
                                cur = bv
                            plines.append(f"        _out[{mname!r}] = {cur}")
                    dc = decl_name(p)
                    if is_open:
                        plines.append("    for _ek, _ev in v.items():")
                        plines.append(
                            "        if _ev is _UNSET or "
                            f"(_type(_ek) is _str and _ek in {dc}): continue"
                        )
                        plines.append("        if _type(_ek) is not _str: return _TAINT")
                        plines.append("        _out[_ek] = _ev")
                    else:
                        plines.append("    if _len(v) != _present:")
                        plines.append("        for _ek, _ev in v.items():")
                        plines.append(
                            "            if _ev is _UNSET or "
                            f"(_type(_ek) is _str and _ek in {dc}): continue"
                        )
                        plines.append("            return _TAINT")
                    plines.append("    return _out")
            elif pt == "arr":
                plines.append(
                    "    if not (_type(v) is _list or _isinstance(v, _list)): return _TAINT"
                )
                lo, hi = p["lo"], p["hi"]
                if lo is not None and hi is not None:
                    plines.append(f"    if _len(v) < {lo} or _len(v) > {hi}: return _TAINT")
                elif lo is not None:
                    plines.append(f"    if _len(v) < {lo}: return _TAINT")
                elif hi is not None:
                    plines.append(f"    if _len(v) > {hi}: return _TAINT")
                elem_p = p["elem"]
                if not arr_elem_transforms(elem_p):
                    plines.append("    for _it in v:")
                    emit_check_fail_stmt("_it", elem_p, plines, "        ", "_TAINT")
                    plines.append("    return _list(v)")
                else:
                    plines.append("    _out = []")
                    plines.append("    _ap = _out.append")
                    plines.append("    for _it in v:")
                    emit_parse_expr_or_stmts("_it", "_bi", elem_p, plines, "        ")
                    plines.append("        _ap(_bi)")
                    plines.append("    return _out")
            elif pt == "map":
                plines.append(
                    "    if not (_type(v) is _dict or _isinstance(v, _Mapping)): return _TAINT"
                )
                plines.append("    _out = {}")
                plines.append("    for _mk, _mv in v.items():")
                plines.append("        if _type(_mk) is not _str: return _TAINT")
                emit_check_fail_stmt("_mk", p["key"], plines, "        ", "_TAINT")
                emit_parse_expr_or_stmts("_mv", "_bm", p["val"], plines, "        ")
                plines.append("        _out[_mk] = _bm")
                plines.append("    return _out")
            elif pt == "union":
                if p["leaves"]:
                    plines.append("    if _type(v) is _dict or _isinstance(v, _Mapping):")
                    sd = p["single_disc"]
                    if sd is not None:
                        field, kind, disc_map = sd
                        tguard = {"str": "_str", "bool": "_bool", "int": "_int"}[kind]
                        pdisc_idx = {dv: ensure_fn(lp) for dv, lp in disc_map.items()}
                        dname = next_const("_pdisc_raw_", pdisc_idx)
                        plines.append(f"        _dv = v.get({field!r})")
                        plines.append(f"        if _type(_dv) is not {tguard}: return _TAINT")
                        plines.append(f"        _fn = _PDISC[{dname!r}].get(_dv)")
                        plines.append("        if _fn is None: return _TAINT")
                        plines.append("        return _fn(v)")
                    else:
                        uname = next_const("_uplan_", p)
                        lmap = {id(lp): ensure_fn(lp) for lp, _ in p["leaves"]}
                        lname = next_const("_plmap_raw_", lmap)
                        plines.append(f"        _hit = _route_py_union(v, {uname})")
                        plines.append("        if _hit is None: return _TAINT")
                        plines.append(f"        return _PLMAP[{lname!r}][_id(_hit)](v)")
                for arm in p["arms"]:
                    plines.append(f"    if {kind_match_expr('v', arm)}:")
                    if arm["t"] == "prim" and arm["name"] != "float":
                        plines.append("        return v")
                    else:
                        emit_parse_expr_or_stmts("v", "_res", arm, plines, "        ")
                        plines.append("        return _res")
                plines.append("    return _TAINT")
            elif pt == "isectN":
                plines.append("    _cur = v")
                for sub_idx, arm in enumerate(p["arms"]):
                    emit_parse_expr_or_stmts("_cur", f"_cur_{sub_idx}", arm, plines, "    ")
                    plines.append(f"    _cur = _cur_{sub_idx}")
                plines.append("    return _cur")
            else:
                emit_parse_expr_or_stmts("v", "_res", p, plines, "    ")
                plines.append("    return _res")
            src_chunks.append("\n".join(plines))

        cdisc_resolved: dict[str, dict[Any, Any]] = {}
        pdisc_resolved: dict[str, dict[Any, Any]] = {}
        clmap_resolved: dict[str, dict[int, Any]] = {}
        plmap_resolved: dict[str, dict[int, Any]] = {}
        ns["_CDISC"] = cdisc_resolved
        ns["_PDISC"] = pdisc_resolved
        ns["_CLMAP"] = clmap_resolved
        ns["_PLMAP"] = plmap_resolved

        code = compile("\n\n".join(src_chunks), "<decl_fast_jit>", "exec")
        exec(code, ns)

        for k, val in list(ns.items()):
            if k.startswith("_cdisc_raw_"):
                cdisc_resolved[k] = {dv: ns[f"_c{fn_idx}"] for dv, fn_idx in val.items()}
            elif k.startswith("_pdisc_raw_"):
                pdisc_resolved[k] = {dv: ns[f"_p{fn_idx}"] for dv, fn_idx in val.items()}
            elif k.startswith("_clmap_raw_"):
                clmap_resolved[k] = {pid: ns[f"_c{fn_idx}"] for pid, fn_idx in val.items()}
            elif k.startswith("_plmap_raw_"):
                plmap_resolved[k] = {pid: ns[f"_p{fn_idx}"] for pid, fn_idx in val.items()}

        return ns["_c0"], ns["_p0"]
    except Exception:
        return None


# ---------------- RelationalFastPlan (refs, referrers, derived, assert/when) ----------------

_REL_FALLBACK = object()
_REL_ABSENT = object()
_REL_TAINT = object()
_REL_FORCING = object()
_REL_UNFORCED_DFLT = object()
_REL_UNFORCED_DER = object()
_REL_DUP_KEY = object()
_REL_SCALAR_INST: dict[str, Any] = {"k": "scalar"}
_REL_EMPTY_SEGS: list[Any] = []


class _RelRefVal:
    __slots__ = ("raw_str", "target_inst_id")

    def __init__(self, target_inst_id: int, raw_str: str) -> None:
        self.target_inst_id = target_inst_id
        self.raw_str = raw_str


def _raw_host_from_parsed_json_checked(parsed: Any) -> Any:
    """Convert lossless JSON AST into plain Python host values.

    Returns ``_REL_DUP_KEY`` on duplicate object keys.
    """
    if hasattr(parsed, "entries"):
        out: dict[str, Any] = {}
        for k, v in parsed.entries:
            if k in out:
                return _REL_DUP_KEY
            cv = _raw_host_from_parsed_json_checked(v)
            if cv is _REL_DUP_KEY:
                return _REL_DUP_KEY
            out[k] = cv
        return out
    if isinstance(parsed, list):
        out_arr: list[Any] = []
        for x in parsed:
            cx = _raw_host_from_parsed_json_checked(x)
            if cx is _REL_DUP_KEY:
                return _REL_DUP_KEY
            out_arr.append(cx)
        return out_arr
    return parsed


def _rel_build_segs(node: dict[str, Any] | None) -> list[Any]:
    if node is None or node["k"] == "scalar":
        return []
    if node["k"] == "rec":
        cached = node.get("segs_cache")
        if cached is not None:
            return cached
    rev: list[Any] = []
    cur: dict[str, Any] | None = node
    while cur is not None and cur["k"] != "scalar":
        seg = cur.get("own_seg")
        if seg is not None:
            rev.append(seg)
        cur = cur.get("parent")
    rev.reverse()
    if node["k"] == "rec":
        node["segs_cache"] = rev
    return rev


def _rel_copy_segs(node: dict[str, Any] | None, extra: Any = None) -> list[Any]:
    base = list(_rel_build_segs(node))
    if extra is not None:
        base.append(extra)
    return base


def _rel_compile_template(
    parts: Sequence[Any],
    compile_sub: Callable[[Mapping[str, Any]], dict[str, Any] | None],
) -> tuple[list[str], list[dict[str, Any]]] | None:
    strs: list[str] = []
    exprs: list[dict[str, Any]] = []
    acc = ""
    for p in parts:
        if is_str(p):
            acc += p
        elif isinstance(p, Mapping) and "e" in p:
            ce = compile_sub(p)
            if ce is None:
                return None
            strs.append(acc)
            acc = ""
            exprs.append(ce)
        else:
            return None
    strs.append(acc)
    return strs, exprs


def _rel_compile_expr(
    e: Mapping[str, Any],
    rec: Mapping[str, Any],
    allow_referrers: bool,
    edge_index_map: dict[tuple[str, str], dict[str, Any]],
    locals_map: Mapping[str, dict[str, Any]],
) -> dict[str, Any] | None:
    def go(x: Mapping[str, Any]) -> dict[str, Any] | None:
        return _rel_compile_expr(x, rec, allow_referrers, edge_index_map, locals_map)

    kind = e.get("e")
    if kind == "lit":
        v = e.get("v")
        if v is None or is_bool(v) or is_int(v) or is_str(v):
            return {"k": "lit", "v": v}
        if is_float(v) and math.isfinite(v):
            return {"k": "lit", "v": 0.0 if v == 0.0 else v}
        return None
    if kind == "name":
        nm = str(e["name"])
        loc = locals_map.get(nm)
        if loc is not None:
            return loc
        sidx = rec["slot_by_name"].get(nm)
        if sidx is not None:
            return {"k": "slot", "idx": sidx}
        return None
    if kind == "ctx":
        ctx_nm = e.get("name")
        if ctx_nm == "$this":
            return {"k": "this"}
        if ctx_nm == "$parent":
            return {"k": "parent"}
        if ctx_nm == "$root":
            return {"k": "root"}
        if ctx_nm == "$key":
            return {"k": "key"}
        if ctx_nm == "$path":
            return {"k": "path"}
        return None
    if kind == "paren":
        return go(e["x"])
    if kind == "template":
        tpl = _rel_compile_template(e["parts"], go)
        if tpl is None:
            return None
        return {"k": "tpl", "strs": tpl[0], "exprs": tpl[1]}
    if kind == "if":
        c = go(e["c"])
        t = go(e["t"])
        f = go(e["f"])
        if c is None or t is None or f is None:
            return None
        return {"k": "if", "c": c, "t": t, "f": f}
    if kind == "un":
        op = e.get("op")
        if op not in ("!", "-"):
            return None
        x = go(e["x"])
        if x is None:
            return None
        return {"k": "un", "op": op, "x": x}
    if kind == "bin":
        op = e.get("op")
        if op == "|>":
            rhs = e["r"]
            if rhs.get("e") == "call":
                call_expr: dict[str, Any] = {
                    "e": "call",
                    "fn": rhs["fn"],
                    "args": [e["l"], *rhs["args"]],
                }
            else:
                call_expr = {"e": "call", "fn": rhs, "args": [e["l"]]}
            return go(call_expr)
        if op not in ("==", "!=", "<", "<=", ">", ">=", "+", "-", "*", "&&", "||"):
            return None
        l_ex = go(e["l"])
        r_ex = go(e["r"])
        if l_ex is None or r_ex is None:
            return None
        return {"k": "bin", "op": op, "l": l_ex, "r": r_ex}
    if kind == "member":
        x = go(e["x"])
        if x is None:
            return None
        return {"k": "member", "x": x, "name": str(e["name"]), "safe": bool(e.get("safe"))}
    if kind == "call":
        fn = e.get("fn")
        args: Sequence[Any] = e.get("args") or ()
        if (
            isinstance(fn, Mapping)
            and fn.get("e") == "member"
            and fn.get("name") == "count"
            and isinstance(fn.get("x"), Mapping)
            and fn["x"].get("e") == "member"
            and fn["x"].get("name") == "array"
            and isinstance(fn["x"].get("x"), Mapping)
            and fn["x"]["x"].get("e") == "name"
            and fn["x"]["x"].get("name") == "std"
            and len(args) == 1
        ):
            arg0 = args[0]
            if isinstance(arg0, Mapping) and arg0.get("e") == "referrers":
                if not allow_referrers:
                    return None
                ek = (str(arg0["type"]), str(arg0["member"]))
                entry = edge_index_map.get(ek)
                if entry is None:
                    entry = {
                        "type_name": ek[0],
                        "member": ek[1],
                        "idx": len(edge_index_map),
                    }
                    edge_index_map[ek] = entry
                return {"k": "ref_count", "edge_idx": entry["idx"]}
            arr = go(arg0)
            if arr is None:
                return None
            return {"k": "arr_count", "arr": arr}
        return None
    return None


def _rel_contains_ref(node: Mapping[str, Any]) -> bool:
    nk = node["k"]
    if nk == "ref":
        return True
    if nk == "arr":
        return _rel_contains_ref(node["elem"])
    if nk == "map":
        return _rel_contains_ref(node["val"])
    return False


def _compile_rel_plan(
    model: CompiledModel,
    root_schema: SchemaType[Any] | None,
    schemas_by_name: Mapping[str, SchemaType[Any]] | None,
) -> dict[str, Any] | None:
    if len(model.linked_modules) != 1:
        return None
    env = model.linked_entry.env
    if env.roots or env.consts or env.funcs or env.outputs or len(env.inputs) != 1:
        return None
    input_decl = env.inputs.get("__value")
    if input_decl is None or input_decl.get("fallback") is not None:
        return None
    root_rt = env.resolve(input_decl["type"])

    schemas_map: Mapping[str, SchemaType[Any]] = schemas_by_name or {}
    leaf_memo: dict[tuple[int, int], dict[str, Any]] = {}
    rec_memo: dict[tuple[int, int], dict[str, Any]] = {}
    recs: list[dict[str, Any]] = []
    ref_nodes: list[dict[str, Any]] = []
    edge_index_map: dict[tuple[str, str], dict[str, Any]] = {}
    empty_locals: dict[str, dict[str, Any]] = {}

    def compile_node(
        rt: Mapping[str, Any], schema: SchemaType[Any] | None
    ) -> dict[str, Any] | None:
        s = _resolve_schema_target(schema, schemas_map)
        tail = _extract_fast_tail(rt)
        t = rt.get("t")
        if t in ("prim", "lit", "range", "pattern"):
            fp = _compile_fast_plan(rt, s, schemas_map, leaf_memo)
            return {"k": "leaf", "plan": fp, "jit": _compile_fast_jit(fp)}
        if t == "ref":
            target = rt.get("target")
            if not isinstance(target, Mapping) or target.get("t") != "rec":
                return None
            rn: dict[str, Any] = {
                "k": "ref",
                "target_rt": target,
                "allowed_rec_ids": set(),
                "tail": tail,
            }
            ref_nodes.append(rn)
            return rn
        if t == "arr":
            elem_schema = s.meta.get("elem_schema") if s is not None else None
            elem = compile_node(rt["elem"], elem_schema)
            if elem is None:
                return None
            return {
                "k": "arr",
                "elem": elem,
                "lo": rt.get("lo"),
                "hi": rt.get("hi"),
                "tail": tail,
            }
        if t == "map":
            kt = rt["key"].get("t")
            if kt not in ("prim", "lit", "pattern"):
                return None
            key_plan = _compile_fast_plan(rt["key"], None, schemas_map, leaf_memo)
            val_schema = s.meta.get("val_schema") if s is not None else None
            val = compile_node(rt["val"], val_schema)
            if val is None:
                return None
            return {"k": "map", "key": key_plan, "val": val, "tail": tail}
        if t == "rec":
            if rt.get("ctx_decls") or rt.get("ctxDecls") or rt.get("ctx"):
                return None
            mkey = (id(rt), id(s) if s is not None else 0)
            hit = rec_memo.get(mkey)
            if hit is not None:
                return {"k": "rec", "rec": hit}

            rec_name = rt.get("name")
            rec_name_str = str(rec_name) if rec_name is not None else None
            slots: list[dict[str, Any]] = []
            slot_by_name: dict[str, int] = {}
            declared_set: set[str] = set()
            dflt_indices: list[int] = []
            der_indices: list[int] = []
            rec: dict[str, Any] = {
                "rec_id": len(recs),
                "rt": rt,
                "name": rec_name_str,
                "open": bool(rt.get("open")),
                "closed_suffix": f" {rec_name_str}" if rec_name_str else "",
                "declared": None,
                "slot_by_name": slot_by_name,
                "slots": slots,
                "dflt_indices": dflt_indices,
                "der_indices": der_indices,
                "rules": [],
                "outbound_edges": [],
                "has_container_slots": False,
            }
            recs.append(rec)
            rec_memo[mkey] = rec

            prop_schemas = (s.meta.get("prop_schemas") or {}) if s is not None else {}
            members = rt.get("members") or ()
            for m in members:
                if m.get("hidden"):
                    return None
                conj = m.get("conj")
                if conj and len(conj) > 1:
                    return None
                mk = m.get("kind")
                if mk not in ("req", "opt", "dflt", "der"):
                    return None
                mtype = m.get("type")
                if mk == "dflt" and isinstance(mtype, Mapping) and mtype.get("t") == "ref":
                    return None
                if mk == "der" and (
                    not isinstance(mtype, Mapping) or mtype.get("t") in ("ref", "rec", "arr", "map")
                ):
                    return None
                if mtype is None:
                    return None
                mname = str(m["name"])
                mem_schema = prop_schemas.get(mname)
                mem_node = compile_node(mtype, mem_schema)
                if mem_node is None:
                    return None
                if mem_node["k"] in ("rec", "arr", "map"):
                    rec["has_container_slots"] = True
                idx = len(slots)
                declared_set.add(mname)
                slot_by_name[mname] = idx
                slots.append({"idx": idx, "name": mname, "kind": mk, "node": mem_node})
                if mk == "dflt":
                    dflt_indices.append(idx)
                elif mk == "der":
                    der_indices.append(idx)

            rec["declared"] = frozenset(declared_set)

            for i, m in enumerate(members):
                mk = m.get("kind")
                if mk == "dflt":
                    ce = _rel_compile_expr(m["dflt"], rec, False, edge_index_map, empty_locals)
                    if ce is None:
                        return None
                    slots[i]["dflt_expr"] = ce
                elif mk == "der":
                    ce = _rel_compile_expr(m["expr"], rec, False, edge_index_map, empty_locals)
                    if ce is None:
                        return None
                    slots[i]["der_expr"] = ce

            def compile_assert(
                a_name: str,
                a_cond: Mapping[str, Any],
                a_tail: Mapping[str, Any] | None,
                origin: str | None,
                menv: Any,
            ) -> dict[str, Any] | None:
                prefix = origin or rec_name_str
                if not prefix:
                    return None
                cond = _rel_compile_expr(a_cond, rec, True, edge_index_map, empty_locals)
                if cond is None:
                    return None
                if a_tail is None:
                    diag: dict[str, Any] = {"k": "none", "name": a_name}
                elif a_tail.get("t") == "inline":
                    sev = str(a_tail["severity"])
                    tpl = _rel_compile_template(
                        a_tail["template"],
                        lambda ex: _rel_compile_expr(ex, rec, True, edge_index_map, empty_locals),
                    )
                    if tpl is None:
                        return None
                    diag = {"k": "tpl", "severity": sev, "strs": tpl[0], "exprs": tpl[1]}
                elif a_tail.get("t") == "ref":
                    diag_map = menv.diags if menv is not None else env.diags
                    ddef = diag_map.get(a_tail["name"])
                    if ddef is None or len(ddef["params"]) != len(a_tail.get("args") or ()):
                        return None
                    param_locals: dict[str, dict[str, Any]] = {}
                    for pdecl, arg_ast in zip(ddef["params"], a_tail["args"], strict=True):
                        arg_ex = _rel_compile_expr(arg_ast, rec, True, edge_index_map, empty_locals)
                        if arg_ex is None:
                            return None
                        param_locals[str(pdecl["name"])] = arg_ex

                    def _compile_diag_arg_expr(
                        ex: Mapping[str, Any],
                        pl: Mapping[str, dict[str, Any]] = param_locals,
                    ) -> dict[str, Any] | None:
                        return _rel_compile_expr(ex, rec, True, edge_index_map, pl)

                    tpl = _rel_compile_template(ddef["template"], _compile_diag_arg_expr)
                    if tpl is None:
                        return None
                    diag = {
                        "k": "tpl",
                        "severity": str(ddef["severity"]),
                        "strs": tpl[0],
                        "exprs": tpl[1],
                    }
                else:
                    return None
                return {
                    "k": "assert",
                    "name": a_name,
                    "id": f"{prefix}.{a_name}",
                    "cond": cond,
                    "diag": diag,
                }

            for a in rt.get("asserts") or ():
                ak = a.get("kind")
                if ak == "assert":
                    r = compile_assert(
                        str(a["name"]), a["cond"], a.get("tail"), a.get("origin"), a.get("menv")
                    )
                    if r is None:
                        return None
                    rec["rules"].append(r)
                elif ak == "when":
                    wcond = _rel_compile_expr(a["cond"], rec, True, edge_index_map, empty_locals)
                    if wcond is None:
                        return None
                    w_asserts: list[dict[str, Any]] = []
                    for b in a.get("body") or ():
                        if b.get("m") != "assert":
                            return None
                        r = compile_assert(
                            str(b["name"]),
                            b["cond"],
                            b.get("tail"),
                            a.get("origin"),
                            a.get("menv"),
                        )
                        if r is None:
                            return None
                        w_asserts.append(r)
                    rec["rules"].append({"k": "when", "cond": wcond, "asserts": w_asserts})
                else:
                    return None

            return {"k": "rec", "rec": rec}
        return None

    root_node = compile_node(root_rt, root_schema)
    if root_node is None or root_node["k"] == "ref":
        return None

    for rn in ref_nodes:
        allowed: set[int] = rn["allowed_rec_ids"]
        target_rt = rn["target_rt"]
        for rec in recs:
            if subsumes(env, rec["rt"], target_rt):
                allowed.add(rec["rec_id"])

    for edge in edge_index_map.values():
        tname = edge["type_name"]
        mname = edge["member"]
        eidx = edge["idx"]
        for rec in recs:
            if rec["name"] != tname:
                continue
            sidx = rec["slot_by_name"].get(mname)
            if sidx is None:
                continue
            snode = rec["slots"][sidx]["node"]
            if snode["k"] == "ref":
                rec["outbound_edges"].append((sidx, eidx))
            elif _rel_contains_ref(snode):
                return None

    return {"root": root_node, "recs": recs, "num_edges": len(edge_index_map)}


def _rel_eq(a: Any, b: Any) -> bool | object:
    if isinstance(a, _RelRefVal) or isinstance(b, _RelRefVal):
        id_a = (
            a.target_inst_id
            if isinstance(a, _RelRefVal)
            else (a["inst_id"] if isinstance(a, dict) and a.get("k") == "rec" else -1)
        )
        id_b = (
            b.target_inst_id
            if isinstance(b, _RelRefVal)
            else (b["inst_id"] if isinstance(b, dict) and b.get("k") == "rec" else -1)
        )
        if id_a < 0 or id_b < 0:
            return _REL_FALLBACK
        return id_a == id_b
    if a is _REL_ABSENT or b is _REL_ABSENT:
        return _REL_FALLBACK
    if a is None or b is None:
        return a is b
    ta = type(a)
    tb = type(b)
    if ta is bool or tb is bool:
        return ta is tb and a is b
    if ta is int and tb is int:
        return a == b
    if ta is float and tb is float:
        return a == b
    if ta is str and tb is str:
        return a == b
    return _REL_FALLBACK


def _rel_cmp(a: Any, b: Any) -> int | object:
    ta = type(a)
    tb = type(b)
    if ta is int and tb is int:
        return -1 if a < b else (1 if a > b else 0)
    if ta is float and tb is float:
        return -1 if a < b else (1 if a > b else 0)
    if ta is str and tb is str:
        return -1 if a < b else (1 if a > b else 0)
    return _REL_FALLBACK


def _rel_to_str(v: Any) -> str | object:
    tv = type(v)
    if tv is str:
        return v
    if tv is bool:
        return "true" if v else "false"
    if tv is int:
        return str(v)
    if tv is float:
        return js_num_str(0.0 if v == 0.0 else v)
    return _REL_FALLBACK


def _is_ascii_ident_start(ch: int) -> bool:
    return (65 <= ch <= 90) or (97 <= ch <= 122) or ch == 95


def _is_ascii_ident_cont(ch: int) -> bool:
    return (65 <= ch <= 90) or (97 <= ch <= 122) or (48 <= ch <= 57) or ch == 95


def _resolve_rel_canonical_path(
    raw_s: str, root_inst: dict[str, Any]
) -> tuple[str, dict[str, Any] | None]:
    n = len(raw_s)
    if n == 0:
        return ("fallback", None)
    if raw_s[0] != "$":
        if raw_s.startswith("__value"):
            return ("fallback", None)
        if not _is_ascii_ident_start(ord(raw_s[0])):
            return ("fallback", None)
        pos = 1
        while pos < n and _is_ascii_ident_cont(ord(raw_s[pos])):
            pos += 1
        while pos < n:
            ch = raw_s[pos]
            if ch == ".":
                pos += 1
                if pos >= n or not _is_ascii_ident_start(ord(raw_s[pos])):
                    return ("fallback", None)
                pos += 1
                while pos < n and _is_ascii_ident_cont(ord(raw_s[pos])):
                    pos += 1
            elif ch == "[":
                close = raw_s.find("]", pos + 1)
                if close < 0:
                    return ("fallback", None)
                if raw_s[pos + 1] == '"':
                    if close <= pos + 2 or raw_s[close - 1] != '"':
                        return ("fallback", None)
                    for q in range(pos + 2, close - 1):
                        qc = ord(raw_s[q])
                        if qc == 34 or qc == 92 or qc < 32:
                            return ("fallback", None)
                else:
                    if close == pos + 1:
                        return ("fallback", None)
                    if close - (pos + 1) > 1 and raw_s[pos + 1] == "0":
                        return ("fallback", None)
                    for q in range(pos + 1, close):
                        qc = ord(raw_s[q])
                        if qc < 48 or qc > 57:
                            return ("fallback", None)
                pos = close + 1
            else:
                return ("fallback", None)
        return ("dangling", None)

    pos = 1
    cur: dict[str, Any] = root_inst
    dangling = False
    while pos < n:
        ch = raw_s[pos]
        if ch == ".":
            pos += 1
            if pos >= n or not _is_ascii_ident_start(ord(raw_s[pos])):
                return ("fallback", None)
            start = pos
            pos += 1
            while pos < n and _is_ascii_ident_cont(ord(raw_s[pos])):
                pos += 1
            if dangling:
                continue
            name = raw_s[start:pos]
            if cur["k"] != "rec" or name in ("true", "false", "null"):
                dangling = True
                continue
            rec_plan = cur["rec_plan"]
            sidx = rec_plan["slot_by_name"].get(name)
            if sidx is None:
                dangling = True
                continue
            snode = rec_plan["slots"][sidx]["node"]
            if snode["k"] == "ref":
                return ("fallback", None)
            sv = cur["slots"][sidx]
            if sv is _REL_UNFORCED_DER or sv is _REL_UNFORCED_DFLT:
                return ("fallback", None)
            if sv is _REL_ABSENT or sv is _REL_TAINT:
                dangling = True
                continue
            if snode["k"] == "leaf":
                cur = _REL_SCALAR_INST
            else:
                scont = cur["slot_containers"]
                sub = scont[sidx] if scont is not None else None
                if sub is None:
                    dangling = True
                    continue
                cur = sub
        elif ch == "[":
            close = raw_s.find("]", pos + 1)
            if close < 0:
                return ("fallback", None)
            if raw_s[pos + 1] == '"':
                if close <= pos + 2 or raw_s[close - 1] != '"':
                    return ("fallback", None)
                for q in range(pos + 2, close - 1):
                    qc = ord(raw_s[q])
                    if qc == 34 or qc == 92 or qc < 32:
                        return ("fallback", None)
                key = raw_s[pos + 2 : close - 1]
                pos = close + 1
                if dangling:
                    continue
                ck = cur["k"]
                if ck == "map":
                    hit = cur["entries_map"].get(key)
                    if hit is None:
                        dangling = True
                        continue
                    cur = hit
                elif ck == "rec":
                    if dot_spellable(key):
                        dangling = True
                        continue
                    rec_plan = cur["rec_plan"]
                    sidx = rec_plan["slot_by_name"].get(key)
                    if sidx is None:
                        dangling = True
                        continue
                    snode = rec_plan["slots"][sidx]["node"]
                    if snode["k"] == "ref":
                        return ("fallback", None)
                    sv = cur["slots"][sidx]
                    if sv is _REL_UNFORCED_DER or sv is _REL_UNFORCED_DFLT:
                        return ("fallback", None)
                    if sv is _REL_ABSENT or sv is _REL_TAINT:
                        dangling = True
                        continue
                    if snode["k"] == "leaf":
                        cur = _REL_SCALAR_INST
                    else:
                        scont = cur["slot_containers"]
                        sub = scont[sidx] if scont is not None else None
                        if sub is None:
                            dangling = True
                            continue
                        cur = sub
                else:
                    dangling = True
            else:
                if close == pos + 1:
                    return ("fallback", None)
                if close - (pos + 1) > 1 and raw_s[pos + 1] == "0":
                    return ("fallback", None)
                idx = 0
                for q in range(pos + 1, close):
                    qc = ord(raw_s[q])
                    if qc < 48 or qc > 57:
                        return ("fallback", None)
                    idx = idx * 10 + (qc - 48)
                pos = close + 1
                if dangling:
                    continue
                if cur["k"] != "arr":
                    dangling = True
                    continue
                items = cur["items"]
                item = items[idx] if idx < len(items) else None
                if item is None:
                    dangling = True
                    continue
                cur = item
        else:
            return ("fallback", None)
    return ("dangling", None) if dangling else ("found", cur)


def _run_rel_fast(
    plan: dict[str, Any],
    raw_root: Any,
    *,
    from_json: bool,
    need_output: bool,
    use_ref_path: bool,
) -> Any:
    if isinstance(raw_root, QuantityValue) or (
        dataclasses.is_dataclass(raw_root) and not isinstance(raw_root, type)
    ):
        return _REL_FALLBACK

    diags: list[dict[str, Any]] = []
    instances: list[dict[str, Any]] = []
    pending_refs: list[dict[str, Any]] = []
    fallback_needed = False

    def bind_node(
        raw: Any,
        node: dict[str, Any],
        parent: dict[str, Any] | None,
        own_seg: Any,
    ) -> tuple[Any, dict[str, Any] | None]:
        nonlocal fallback_needed
        if fallback_needed:
            return _REL_TAINT, None
        nk = node["k"]
        if nk == "leaf":
            if not from_json:
                jit = node["jit"]
                if jit is not None:
                    out = jit[1](raw)
                    if out is not _FAST_TAINT:
                        return out, _REL_SCALAR_INST
            tmp_diags: list[dict[str, Any]] = []
            out = _fast_bind(raw, node["plan"], _REL_EMPTY_SEGS, tmp_diags, from_json=from_json)
            if out is _FAST_TAINT or tmp_diags:
                _fast_bind(
                    raw,
                    node["plan"],
                    _rel_copy_segs(parent, own_seg),
                    diags,
                    from_json=from_json,
                )
                return _REL_TAINT, None
            return out, _REL_SCALAR_INST
        if nk == "ref":
            if not is_str(raw) and not isinstance(raw, str):
                _fast_bind_tail_fail(
                    node["tail"], _rel_copy_segs(parent, own_seg), diags, "expected reference path"
                )
                return _REL_TAINT, None
            raw_s = raw if type(raw) is str else str(raw)
            return raw_s, None
        if nk == "arr":
            if type(raw) is not list and not isinstance(raw, list):
                _fast_bind_tail_fail(
                    node["tail"], _rel_copy_segs(parent, own_seg), diags, "expected array"
                )
                return _REL_TAINT, None
            lo = node["lo"]
            hi = node["hi"]
            rlen = len(raw)
            if (lo is not None and rlen < lo) or (hi is not None and rlen > hi):
                _fast_bind_tail_fail(
                    node["tail"],
                    _rel_copy_segs(parent, own_seg),
                    diags,
                    f"array size {rlen} outside {lo}..{hi}",
                )
                return _REL_TAINT, None
            items_cont: list[dict[str, Any] | None] = [None] * rlen
            arr_inst: dict[str, Any] = {
                "k": "arr",
                "parent": parent,
                "own_seg": own_seg,
                "items": items_cont,
            }
            out_arr: list[Any] | None = [] if need_output else None
            elem_node = node["elem"]
            elem_is_ref = elem_node["k"] == "ref"
            for idx, item in enumerate(raw):
                r_val, r_cont = bind_node(item, elem_node, arr_inst, idx)
                if fallback_needed:
                    return _REL_TAINT, None
                items_cont[idx] = r_cont
                if r_val is not _REL_TAINT:
                    if elem_is_ref:
                        pending_refs.append(
                            {
                                "inst": None,
                                "slot_idx": -1,
                                "raw_str": r_val,
                                "tail": elem_node["tail"],
                                "allowed_rec_ids": elem_node["allowed_rec_ids"],
                                "own_seg": idx,
                                "container": arr_inst,
                                "out_arr": out_arr,
                                "arr_idx": len(out_arr) if out_arr is not None else idx,
                            }
                        )
                    if out_arr is not None:
                        out_arr.append(r_val)
            return (out_arr if out_arr is not None else True), arr_inst
        if nk == "map":
            if type(raw) is not dict and (
                not isinstance(raw, Mapping) or isinstance(raw, QuantityValue)
            ):
                _fast_bind_tail_fail(
                    node["tail"], _rel_copy_segs(parent, own_seg), diags, "expected map"
                )
                return _REL_TAINT, None
            entries_map: dict[str, dict[str, Any]] = {}
            map_inst: dict[str, Any] = {
                "k": "map",
                "parent": parent,
                "own_seg": own_seg,
                "entries_map": entries_map,
            }
            out_map: dict[str, Any] | None = {} if need_output else None
            key_plan = node["key"]
            val_node = node["val"]
            val_is_ref = val_node["k"] == "ref"
            simple_str_key = key_plan["t"] == "prim" and key_plan["name"] == "string"
            for mk, mv in raw.items():
                if not is_str(mk):
                    diags.append(
                        {
                            "severity": "error",
                            "message": "expected string map key",
                            "segs": _rel_copy_segs(map_inst),
                            "code": "E4001",
                        }
                    )
                    continue
                if not simple_str_key:
                    k_diags: list[dict[str, Any]] = []
                    if (
                        _fast_bind(mk, key_plan, _REL_EMPTY_SEGS, k_diags, from_json=False)
                        is _FAST_TAINT
                        or k_diags
                    ):
                        _fast_bind(mk, key_plan, _rel_copy_segs(map_inst), diags, from_json=False)
                        continue
                seg = Key(mk)
                r_val, r_cont = bind_node(mv, val_node, map_inst, seg)
                if fallback_needed:
                    return _REL_TAINT, None
                if r_val is not _REL_TAINT:
                    if r_cont is not None:
                        entries_map[mk] = r_cont
                    if out_map is not None:
                        out_map[mk] = r_val
                    if val_is_ref:
                        pending_refs.append(
                            {
                                "inst": None,
                                "slot_idx": -1,
                                "raw_str": r_val,
                                "tail": val_node["tail"],
                                "allowed_rec_ids": val_node["allowed_rec_ids"],
                                "own_seg": seg,
                                "container": map_inst,
                                "out_map": out_map,
                                "map_key": mk,
                            }
                        )
            return (out_map if out_map is not None else True), map_inst
        if nk == "rec":
            if isinstance(raw, QuantityValue) or (
                dataclasses.is_dataclass(raw) and not isinstance(raw, type)
            ):
                fallback_needed = True
                return _REL_TAINT, None
            if type(raw) is not dict and not isinstance(raw, Mapping):
                diags.append(
                    {
                        "severity": "error",
                        "message": "expected record",
                        "segs": _rel_copy_segs(parent, own_seg),
                        "code": "E4001",
                    }
                )
                return _REL_TAINT, None
            rec = node["rec"]
            rec_slots_desc = rec["slots"]
            slot_count = len(rec_slots_desc)
            slots: list[Any] = [
                _REL_UNFORCED_DFLT
                if sd["kind"] == "dflt"
                else (_REL_UNFORCED_DER if sd["kind"] == "der" else _REL_ABSENT)
                for sd in rec_slots_desc
            ]
            slot_containers: list[dict[str, Any] | None] | None = (
                [None] * slot_count if rec["has_container_slots"] else None
            )
            out_obj: dict[str, Any] | None = {} if need_output else None
            inst: dict[str, Any] = {
                "k": "rec",
                "inst_id": len(instances),
                "rec_plan": rec,
                "parent": parent,
                "own_seg": own_seg,
                "segs_cache": None,
                "slots": slots,
                "slot_containers": slot_containers,
                "out_obj": out_obj,
                "open_extras": None,
            }
            instances.append(inst)

            slot_by_name = rec["slot_by_name"]
            is_open = rec["open"]
            closed_suffix = rec["closed_suffix"]
            for k, raw_v in raw.items():
                if raw_v is UNSET:
                    continue
                if not is_str(k):
                    diags.append(
                        {
                            "severity": "error",
                            "message": "expected string member key",
                            "segs": _rel_copy_segs(inst),
                            "code": "E4001",
                        }
                    )
                    continue
                sidx = slot_by_name.get(k)
                if sidx is None:
                    if is_open:
                        if out_obj is not None:
                            out_obj[k] = raw_v
                        else:
                            extras = inst["open_extras"]
                            if extras is None:
                                extras = set()
                                inst["open_extras"] = extras
                            extras.add(k)
                    else:
                        diags.append(
                            {
                                "severity": "error",
                                "message": f"undeclared member {k} on closed record{closed_suffix}",
                                "segs": _rel_copy_segs(inst, k),
                                "code": "E4003",
                            }
                        )
                    continue
                sd = rec_slots_desc[sidx]
                if sd["kind"] == "der":
                    fallback_needed = True
                    return _REL_TAINT, None
                snode = sd["node"]
                snk = snode["k"]
                if snk == "leaf":
                    if not from_json:
                        jit = snode["jit"]
                        if jit is not None:
                            out_l = jit[1](raw_v)
                            if out_l is not _FAST_TAINT:
                                slots[sidx] = out_l
                                if out_obj is not None:
                                    out_obj[k] = out_l
                                continue
                    tmp_diags = []
                    out_l = _fast_bind(
                        raw_v, snode["plan"], _REL_EMPTY_SEGS, tmp_diags, from_json=from_json
                    )
                    if out_l is _FAST_TAINT or tmp_diags:
                        _fast_bind(
                            raw_v,
                            snode["plan"],
                            _rel_copy_segs(inst, k),
                            diags,
                            from_json=from_json,
                        )
                        slots[sidx] = _REL_TAINT
                        continue
                    slots[sidx] = out_l
                    if out_obj is not None:
                        out_obj[k] = out_l
                    continue
                if snk == "ref":
                    if not is_str(raw_v) and not isinstance(raw_v, str):
                        _fast_bind_tail_fail(
                            snode["tail"],
                            _rel_copy_segs(inst, k),
                            diags,
                            "expected reference path",
                        )
                        slots[sidx] = _REL_TAINT
                        continue
                    raw_s = raw_v if type(raw_v) is str else str(raw_v)
                    slots[sidx] = _REL_UNFORCED_DER
                    pending_refs.append(
                        {
                            "inst": inst,
                            "slot_idx": sidx,
                            "raw_str": raw_s,
                            "tail": snode["tail"],
                            "allowed_rec_ids": snode["allowed_rec_ids"],
                            "own_seg": k,
                            "container": inst,
                        }
                    )
                    if out_obj is not None:
                        out_obj[k] = RefPath(raw_s) if use_ref_path else raw_s
                    continue
                r_val, r_cont = bind_node(raw_v, snode, inst, k)
                if fallback_needed:
                    return _REL_TAINT, None
                slots[sidx] = r_val
                if slot_containers is not None:
                    slot_containers[sidx] = r_cont
                if r_val is not _REL_TAINT and out_obj is not None:
                    out_obj[k] = r_val

            for i in range(slot_count):
                sd = rec_slots_desc[i]
                if sd["kind"] == "req" and slots[i] is _REL_ABSENT:
                    slots[i] = _REL_TAINT
                    diags.append(
                        {
                            "severity": "error",
                            "message": f"required member {sd['name']} missing",
                            "segs": _rel_copy_segs(inst, sd["name"]),
                            "code": "E4002",
                        }
                    )
            return (out_obj if out_obj is not None else True), inst
        fallback_needed = True
        return _REL_TAINT, None

    root_val, root_container = bind_node(raw_root, plan["root"], None, None)
    if fallback_needed:
        return _REL_FALLBACK

    if root_container is not None:
        any_behavior: bool | None = None

        def has_rec_behavior() -> bool:
            nonlocal any_behavior
            if any_behavior is None:
                any_behavior = any(
                    r["rules"] or r["der_indices"] or r["dflt_indices"] for r in plan["recs"]
                )
            return any_behavior

        for pr in pending_refs:
            raw_s = pr["raw_str"]
            status, target_node = _resolve_rel_canonical_path(raw_s, root_container)
            if status == "fallback":
                return _REL_FALLBACK
            pslot = pr["slot_idx"]
            if status == "dangling":
                if pslot < 0 and has_rec_behavior():
                    return _REL_FALLBACK
                diags.append(
                    {
                        "severity": "error",
                        "message": f"dangling reference {raw_s}",
                        "segs": _rel_copy_segs(pr["container"], pr["own_seg"]),
                        "code": "E6002",
                    }
                )
                if pslot >= 0:
                    pr["inst"]["slots"][pslot] = _REL_TAINT
                continue
            if (
                target_node is None
                or target_node["k"] != "rec"
                or target_node["rec_plan"]["rec_id"] not in pr["allowed_rec_ids"]
            ):
                if pslot < 0 and has_rec_behavior():
                    return _REL_FALLBACK
                _fast_bind_tail_fail(
                    pr["tail"],
                    _rel_copy_segs(pr["container"], pr["own_seg"]),
                    diags,
                    f"reference target {raw_s} does not satisfy expected type",
                )
                if pslot >= 0:
                    pr["inst"]["slots"][pslot] = _REL_TAINT
                continue
            ref_val = _RelRefVal(target_node["inst_id"], raw_s)
            if pslot >= 0:
                pinst = pr["inst"]
                pinst["slots"][pslot] = ref_val
                p_out = pinst["out_obj"]
                if p_out is not None:
                    p_out[pinst["rec_plan"]["slots"][pslot]["name"]] = (
                        RefPath(raw_s) if use_ref_path else raw_s
                    )
            else:
                out_arr = pr.get("out_arr")
                if out_arr is not None:
                    out_arr[pr["arr_idx"]] = RefPath(raw_s) if use_ref_path else raw_s
                else:
                    out_map = pr.get("out_map")
                    if out_map is not None:
                        out_map[pr["map_key"]] = RefPath(raw_s) if use_ref_path else raw_s

    num_inst = len(instances)
    edge_counts: list[int] | None = None

    def force_slot(inst: dict[str, Any], idx: int) -> Any:
        nonlocal fallback_needed
        cur = inst["slots"][idx]
        if cur is _REL_FORCING:
            fallback_needed = True
            return _REL_TAINT
        if cur is not _REL_UNFORCED_DFLT and cur is not _REL_UNFORCED_DER:
            return cur
        sd = inst["rec_plan"]["slots"][idx]
        ex = sd["dflt_expr"] if cur is _REL_UNFORCED_DFLT else sd["der_expr"]
        inst["slots"][idx] = _REL_FORCING
        raw_val = eval_expr(ex, inst)
        if raw_val is _REL_TAINT or fallback_needed:
            inst["slots"][idx] = _REL_TAINT
            return _REL_TAINT
        snode = sd["node"]
        if snode["k"] != "leaf":
            fallback_needed = True
            inst["slots"][idx] = _REL_TAINT
            return _REL_TAINT
        jit = snode["jit"]
        if jit is not None:
            out_v = jit[1](raw_val)
            if out_v is not _FAST_TAINT:
                inst["slots"][idx] = out_v
                if inst["out_obj"] is not None:
                    inst["out_obj"][sd["name"]] = out_v
                return out_v
        tmp_diags: list[dict[str, Any]] = []
        out_v = _fast_bind(raw_val, snode["plan"], _REL_EMPTY_SEGS, tmp_diags, from_json=False)
        if out_v is _FAST_TAINT or tmp_diags:
            _fast_bind(
                raw_val, snode["plan"], _rel_copy_segs(inst, sd["name"]), diags, from_json=False
            )
            inst["slots"][idx] = _REL_TAINT
            return _REL_TAINT
        inst["slots"][idx] = out_v
        if inst["out_obj"] is not None:
            inst["out_obj"][sd["name"]] = out_v
        return out_v

    def eval_expr(ex: dict[str, Any], inst: dict[str, Any]) -> Any:
        nonlocal fallback_needed
        if fallback_needed:
            return _REL_TAINT
        ek = ex["k"]
        if ek == "lit":
            return ex["v"]
        if ek == "this":
            return inst
        if ek == "parent":
            par = inst["parent"]
            if par is not None and par["k"] == "rec":
                return par
            fallback_needed = True
            return _REL_TAINT
        if ek == "root":
            if root_container is not None and root_container["k"] == "rec":
                return root_container
            fallback_needed = True
            return _REL_TAINT
        if ek == "key":
            par = inst["parent"]
            if par is None:
                fallback_needed = True
                return _REL_TAINT
            psegs = _rel_build_segs(inst)
            parsegs = _rel_build_segs(par) if par["k"] != "scalar" else None
            if parsegs is None or len(psegs) < len(parsegs) + 2:
                fallback_needed = True
                return _REL_TAINT
            seg = psegs[-1]
            return seg.k if isinstance(seg, Key) else seg
        if ek == "path":
            psegs = _rel_build_segs(inst)
            return "$" if not psegs else path_str(["$", *psegs])
        if ek == "slot":
            return force_slot(inst, ex["idx"])
        if ek == "member":
            xv = eval_expr(ex["x"], inst)
            if xv is _REL_TAINT or fallback_needed:
                return _REL_TAINT
            if ex["safe"] and (xv is None or xv is _REL_ABSENT):
                return _REL_ABSENT
            if isinstance(xv, _RelRefVal):
                target = instances[xv.target_inst_id]
            elif isinstance(xv, dict) and xv.get("k") == "rec":
                target = xv
            else:
                fallback_needed = True
                return _REL_TAINT
            trec = target["rec_plan"]
            sidx = trec["slot_by_name"].get(ex["name"])
            if sidx is None:
                if trec["open"]:
                    tobj = target["out_obj"]
                    textras = target["open_extras"]
                    if (tobj is not None and ex["name"] in tobj) or (
                        textras is not None and ex["name"] in textras
                    ):
                        fallback_needed = True
                        return _REL_TAINT
                return _REL_ABSENT
            return force_slot(target, sidx)
        if ek == "tpl":
            strs = ex["strs"]
            exprs = ex["exprs"]
            out = strs[0]
            for idx_p, sub_ex in enumerate(exprs):
                vv = eval_expr(sub_ex, inst)
                if vv is _REL_TAINT or fallback_needed:
                    return _REL_TAINT
                sv = _rel_to_str(vv)
                if sv is _REL_FALLBACK:
                    fallback_needed = True
                    return _REL_TAINT
                out += str(sv) + strs[idx_p + 1]
            return out
        if ek == "if":
            cv = eval_expr(ex["c"], inst)
            if cv is _REL_TAINT or fallback_needed:
                return _REL_TAINT
            if type(cv) is not bool:
                fallback_needed = True
                return _REL_TAINT
            return eval_expr(ex["t"] if cv else ex["f"], inst)
        if ek == "un":
            xv = eval_expr(ex["x"], inst)
            if xv is _REL_TAINT or fallback_needed:
                return _REL_TAINT
            op = ex["op"]
            if op == "!":
                if type(xv) is not bool:
                    fallback_needed = True
                    return _REL_TAINT
                return not xv
            if type(xv) is int:
                return -xv
            if type(xv) is float:
                ans = -xv
                if not math.isfinite(ans):
                    fallback_needed = True
                    return _REL_TAINT
                return 0.0 if ans == 0.0 else ans
            fallback_needed = True
            return _REL_TAINT
        if ek == "bin":
            op = ex["op"]
            if op == "&&" or op == "||":
                lv = eval_expr(ex["l"], inst)
                if lv is _REL_TAINT or fallback_needed:
                    return _REL_TAINT
                if type(lv) is not bool:
                    fallback_needed = True
                    return _REL_TAINT
                if op == "&&" and not lv:
                    return False
                if op == "||" and lv:
                    return True
                rv = eval_expr(ex["r"], inst)
                if rv is _REL_TAINT or fallback_needed:
                    return _REL_TAINT
                if type(rv) is not bool:
                    fallback_needed = True
                    return _REL_TAINT
                return rv
            lv = eval_expr(ex["l"], inst)
            if lv is _REL_TAINT or fallback_needed:
                return _REL_TAINT
            rv = eval_expr(ex["r"], inst)
            if rv is _REL_TAINT or fallback_needed:
                return _REL_TAINT
            if op == "==" or op == "!=":
                eq = _rel_eq(lv, rv)
                if eq is _REL_FALLBACK:
                    fallback_needed = True
                    return _REL_TAINT
                return eq if op == "==" else not eq
            if op in ("<", "<=", ">", ">="):
                cmp_res = _rel_cmp(lv, rv)
                if not isinstance(cmp_res, int):
                    fallback_needed = True
                    return _REL_TAINT
                ci = cmp_res
                if op == "<":
                    return ci < 0
                if op == "<=":
                    return ci <= 0
                if op == ">":
                    return ci > 0
                return ci >= 0
            tl = type(lv)
            tr = type(rv)
            if tl is int and tr is int:
                return lv + rv if op == "+" else (lv - rv if op == "-" else lv * rv)
            if tl is float and tr is float:
                ans = lv + rv if op == "+" else (lv - rv if op == "-" else lv * rv)
                if not math.isfinite(ans):
                    fallback_needed = True
                    return _REL_TAINT
                return 0.0 if ans == 0.0 else ans
            fallback_needed = True
            return _REL_TAINT
        if ek == "ref_count":
            if edge_counts is None:
                return 0
            return edge_counts[ex["edge_idx"] * num_inst + inst["inst_id"]]
        if ek == "arr_count":
            av = eval_expr(ex["arr"], inst)
            if av is _REL_TAINT or fallback_needed:
                return _REL_TAINT
            if not isinstance(av, list):
                fallback_needed = True
                return _REL_TAINT
            return len(av)
        fallback_needed = True
        return _REL_TAINT

    for inst in instances:
        for didx in inst["rec_plan"]["dflt_indices"]:
            if inst["slots"][didx] is _REL_UNFORCED_DFLT:
                force_slot(inst, didx)
                if fallback_needed:
                    return _REL_FALLBACK

    for inst in instances:
        for didx in inst["rec_plan"]["der_indices"]:
            if inst["slots"][didx] is _REL_UNFORCED_DER:
                force_slot(inst, didx)
                if fallback_needed:
                    return _REL_FALLBACK

    num_edges = plan["num_edges"]
    if num_edges > 0 and num_inst > 0:
        edge_counts = [0] * (num_edges * num_inst)
        for inst in instances:
            edges = inst["rec_plan"]["outbound_edges"]
            if not edges:
                continue
            slots = inst["slots"]
            for sidx, eidx in edges:
                val = slots[sidx]
                if isinstance(val, _RelRefVal):
                    edge_counts[eidx * num_inst + val.target_inst_id] += 1

    def run_assert(inst: dict[str, Any], rule: dict[str, Any]) -> None:
        nonlocal fallback_needed
        cv = eval_expr(rule["cond"], inst)
        if cv is _REL_TAINT or fallback_needed:
            return
        if type(cv) is not bool:
            fallback_needed = True
            return
        if cv:
            return
        rdiag = rule["diag"]
        if rdiag["k"] == "none":
            diags.append(
                {
                    "severity": "error",
                    "id": rule["id"],
                    "message": f"assert {rdiag['name']} failed",
                    "segs": list(_rel_build_segs(inst)),
                    "code": "E6001",
                }
            )
            return
        strs = rdiag["strs"]
        exprs = rdiag["exprs"]
        msg = strs[0]
        for idx_p, sub_ex in enumerate(exprs):
            vv = eval_expr(sub_ex, inst)
            if vv is _REL_TAINT or fallback_needed:
                fallback_needed = True
                return
            sv = _rel_to_str(vv)
            if sv is _REL_FALLBACK:
                fallback_needed = True
                return
            msg += str(sv) + strs[idx_p + 1]
        sev = rdiag["severity"]
        code = "E6001" if sev == "error" else ("W6001" if sev == "warn" else "I6001")
        diags.append(
            {
                "severity": sev,
                "id": rule["id"],
                "message": msg,
                "segs": list(_rel_build_segs(inst)),
                "code": code,
            }
        )

    for inst in instances:
        for r in inst["rec_plan"]["rules"]:
            if r["k"] == "assert":
                run_assert(inst, r)
                if fallback_needed:
                    return _REL_FALLBACK
            else:
                cv = eval_expr(r["cond"], inst)
                if cv is _REL_TAINT:
                    continue
                if fallback_needed:
                    return _REL_FALLBACK
                if type(cv) is not bool:
                    return _REL_FALLBACK
                if cv:
                    for sub_r in r["asserts"]:
                        run_assert(inst, sub_r)
                        if fallback_needed:
                            return _REL_FALLBACK

    issues = _fast_diags_to_issues(diags)
    has_err = False
    warnings: list[dict[str, Any]] = []
    for iss in issues:
        if iss["severity"] == "error":
            has_err = True
        else:
            warnings.append(iss)
    if has_err or root_val is _REL_TAINT:
        return {"ok": False, "value": None, "issues": issues, "warnings": warnings}
    return {
        "ok": True,
        "value": root_val if need_output else None,
        "issues": issues,
        "warnings": warnings,
    }


def _fast_bind_tail_fail(
    tail: tuple[str | None, str] | None,
    segs: list[Any],
    diags: list[dict[str, Any]],
    msg: str,
) -> None:
    if tail is not None:
        name, txt = tail
        diags.append(
            {
                "severity": "error",
                "id": name,
                "message": txt,
                "segs": segs,
                "code": "E4001",
            }
        )
    else:
        diags.append({"severity": "error", "message": msg, "segs": segs, "code": "E4001"})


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
        fast_plan: dict[str, Any] | None = None,
        fast_jit: tuple[Callable[[Any], bool], Callable[[Any], Any]] | None = None,
        rel_plan: dict[str, Any] | None = None,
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
        self._fast_plan = fast_plan
        self._fast_jit = fast_jit
        self._rel_plan = rel_plan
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
            fast_plan=self._fast_plan,
            fast_jit=self._fast_jit,
            rel_plan=self._rel_plan,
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
        assert self._fast_plan is not None
        diags: list[dict[str, Any]] = []
        bound_val = _fast_bind(raw, self._fast_plan, [], diags, from_json=from_json)
        failed = bound_val is _FAST_TAINT
        if not failed and not diags:
            if max_int_bits is None:
                return {
                    "ok": True,
                    "value": bound_val,
                    "issues": [],
                    "warnings": [],
                }
            issues: list[dict[str, Any]] = []
            _check_precision_limits(
                bound_val, self._schema, self._schemas_by_name, max_int_bits, [], issues
            )
            if not issues:
                return {
                    "ok": True,
                    "value": bound_val,
                    "issues": [],
                    "warnings": [],
                }
            return {
                "ok": False,
                "value": None,
                "issues": issues,
                "warnings": [it for it in issues if it["severity"] != "error"],
            }
        issues = _fast_diags_to_issues(diags)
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
        ev_res = self._model.evaluate_value_only(
            inputs={"__value": bound_input}, outputs=["__value"]
        )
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
        use_fast = eff_mode == "auto" and self._is_pure_structural and self._fast_plan is not None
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
            if eff_bits is None and self._fast_jit is not None:
                jit_out = self._fast_jit[1](value)
                if jit_out is not _FAST_TAINT:
                    return {
                        "ok": True,
                        "value": jit_out,
                        "issues": [],
                        "warnings": [],
                    }
            return self._run_fast(value, from_json=False, max_int_bits=eff_bits)
        if (
            eff_mode == "auto"
            and eff_bits is None
            and self._rel_plan is not None
            and not isinstance(value, QuantityValue)
            and not (dataclasses.is_dataclass(value) and not isinstance(value, type))
        ):
            rel_res = _run_rel_fast(
                self._rel_plan,
                value,
                from_json=False,
                need_output=True,
                use_ref_path=True,
            )
            if rel_res is not _REL_FALLBACK:
                return rel_res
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
        use_pure = eff_mode == "auto" and self._is_pure_structural and self._fast_plan is not None
        use_rel = eff_mode == "auto" and eff_bits is None and self._rel_plan is not None
        if use_pure or use_rel:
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
            host_raw = _raw_host_from_parsed_json_checked(parsed)
            if host_raw is not _REL_DUP_KEY:
                if use_pure:
                    return self._run_fast(host_raw, from_json=True, max_int_bits=eff_bits)
                assert self._rel_plan is not None
                rel_res = _run_rel_fast(
                    self._rel_plan,
                    host_raw,
                    from_json=True,
                    need_output=True,
                    use_ref_path=True,
                )
                if rel_res is not _REL_FALLBACK:
                    return rel_res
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

    def check(
        self,
        value: Any,
        *,
        mode: Literal["auto", "core"] | None = None,
        engine_mode: Literal["auto", "core"] | None = None,
        max_int_bits: int | None = None,
    ) -> bool:
        """Return ``True`` when ``value`` passes validation with zero blocking diagnostics."""
        eff_bits = max_int_bits if max_int_bits is not None else self._max_int_bits
        eff_mode = self._effective_mode(mode, engine_mode)
        if (
            eff_mode == "auto"
            and not isinstance(value, QuantityValue)
            and not (dataclasses.is_dataclass(value) and not isinstance(value, type))
        ):
            if self._is_pure_structural and self._fast_plan is not None:
                if eff_bits is None and self._fast_jit is not None:
                    return self._fast_jit[0](value)
                int_limit = (1 << eff_bits) - 1 if eff_bits is not None else None
                return _fast_check(value, self._fast_plan, from_json=False, int_limit=int_limit)
            if eff_bits is None and self._rel_plan is not None:
                rel_res = _run_rel_fast(
                    self._rel_plan,
                    value,
                    from_json=False,
                    need_output=False,
                    use_ref_path=False,
                )
                if rel_res is not _REL_FALLBACK:
                    return bool(rel_res["ok"] and not (self._fail_on_warn and rel_res["warnings"]))
        res = self.safe_parse(value, mode=mode, engine_mode=engine_mode, max_int_bits=max_int_bits)
        return bool(res["ok"] and not (self._fail_on_warn and res["warnings"]))

    def assert_valid(
        self,
        value: Any,
        *,
        mode: Literal["auto", "core"] | None = None,
        engine_mode: Literal["auto", "core"] | None = None,
        max_int_bits: int | None = None,
    ) -> None:
        """Assert ``value`` is valid, raising ``SchemaError`` with structured diagnostics if not."""
        eff_bits = max_int_bits if max_int_bits is not None else self._max_int_bits
        eff_mode = self._effective_mode(mode, engine_mode)
        if (
            eff_mode == "auto"
            and not isinstance(value, QuantityValue)
            and not (dataclasses.is_dataclass(value) and not isinstance(value, type))
        ):
            if self._is_pure_structural and self._fast_plan is not None:
                if eff_bits is None and self._fast_jit is not None:
                    if self._fast_jit[0](value):
                        return
                else:
                    int_limit = (1 << eff_bits) - 1 if eff_bits is not None else None
                    if _fast_check(value, self._fast_plan, from_json=False, int_limit=int_limit):
                        return
            elif eff_bits is None and self._rel_plan is not None:
                rel_res = _run_rel_fast(
                    self._rel_plan,
                    value,
                    from_json=False,
                    need_output=False,
                    use_ref_path=False,
                )
                if rel_res is not _REL_FALLBACK:
                    if rel_res["ok"] and not (self._fail_on_warn and rel_res["warnings"]):
                        return
                    raise SchemaError(rel_res["issues"])
        res = self.safe_parse(value, mode=mode, engine_mode=engine_mode, max_int_bits=max_int_bits)
        if not res["ok"] or (self._fail_on_warn and res["warnings"]):
            raise SchemaError(res["issues"])

    assertValid = assert_valid

    def check_json(
        self,
        json_text: str,
        *,
        mode: Literal["auto", "core"] | None = None,
        engine_mode: Literal["auto", "core"] | None = None,
        max_int_bits: int | None = None,
    ) -> bool:
        """Return ``True`` when ``json_text`` parses and validates with no blocking issues."""
        res = self.safe_parse_json(
            json_text, mode=mode, engine_mode=engine_mode, max_int_bits=max_int_bits
        )
        return bool(res["ok"] and not (self._fail_on_warn and res["warnings"]))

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
        fast_plan = (
            _compile_fast_plan(fast_root_rt, root_schema, schemas_by_name, {})
            if fast_root_rt is not None
            else None
        )
        fast_jit = _compile_fast_jit(fast_plan) if fast_plan is not None else None
        rel_plan = None if pure else _compile_rel_plan(compiled_model, root_schema, schemas_by_name)
        return CompiledSchema(
            root_schema,
            envelope,
            compiled_model,
            schemas_by_name=schemas_by_name,
            anon_root_name=anon_root_name,
            default_mode=eff_mode,
            is_pure_structural=pure,
            fast_plan=fast_plan,
            fast_jit=fast_jit,
            rel_plan=rel_plan,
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
