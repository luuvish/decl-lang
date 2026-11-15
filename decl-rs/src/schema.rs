//! Syntax- and parser-free typed schema & validator frontend (`Type`, `TypeCompiler`,
//! symbolic `Expr` / `tpl` / `ctx` / `std_fn`, `assert_rule`, `when_rule`, `diagnostic`,
//! and [`CompiledSchema`]) backed cleanly by `decl-ir/v1` and cached [`CompiledModel`].
//!
//! Imports zero parser modules (`parse.rs` and `tree-sitter` are never imported).

use crate::ast::{Expr as AstExpr, MemberAst, TPart, Tail};
use crate::core_model::{
    compile_model, core_diag_to_schema_issue, value_to_core_value, CompileOptions, CompileResult,
    CompiledModel, CoreInput, CoreValue, DependencyQueryOptions, EvaluateOptions, PathSeg,
    RuntimeDependencyTrace, SchemaIssue, StaticDependencyGraph, StripRootSpec, TraceOptions,
};
use crate::ir::{
    canonical_float, fail_msg, validate_ir_envelope, validate_json_rfc8259, CoreDiagnostic,
    IrAnnotation, IrArrItem, IrBound, IrDecl, IrDeclBody, IrDimTerm, IrElseTail, IrEnvelope,
    IrExpr, IrForClause, IrMatchArm, IrMember, IrMemberBody, IrModule, IrObjEntry, IrScalar,
    IrSeverity, IrTemplatePart, IrType, IrTypedParam, IR_VERSION,
};
use crate::semantics::{
    cmp_path, dot_spellable, leaf_recs, parse_path, path_str_iter, read_json, rec_members,
    seg_text, Env, MKind, Num, RTk, Seg, Value, RT,
};
use crate::subsume::subsumes;
use indexmap::IndexMap;
use num_bigint::BigInt;
use regex::Regex;
use rustc_hash::{FxHashMap, FxHashSet};
use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::marker::PhantomData;
use std::rc::Rc;

// ---------------- Host wrapper types & codecs ----------------

/// Strongly-typed canonical path reference (`$.services["api"]`) targeting `Target`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RefPath<Target = ()> {
    path: String,
    _marker: PhantomData<fn() -> Target>,
}

impl<Target> RefPath<Target> {
    /// Wrap a canonical Decl reference path string.
    pub fn new(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            _marker: PhantomData,
        }
    }

    /// Borrow the underlying canonical path string.
    pub fn as_str(&self) -> &str {
        &self.path
    }

    /// Consume the wrapper and return the owned canonical path string.
    pub fn into_inner(self) -> String {
        self.path
    }
}

impl<Target> From<&str> for RefPath<Target> {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl<Target> From<String> for RefPath<Target> {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

impl<Target> fmt::Display for RefPath<Target> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.path)
    }
}

/// Optional record member distinguishing an absent key from a present value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MaybeAbsent<T> {
    /// Key was absent on input and skipped from output.
    Absent,
    /// Key was present with value `T`.
    Present(T),
}

impl<T> MaybeAbsent<T> {
    /// Return `true` when the key was absent.
    pub fn is_absent(&self) -> bool {
        matches!(self, Self::Absent)
    }

    /// Convert to `Option<&T>`.
    pub fn as_ref(&self) -> Option<&T> {
        match self {
            Self::Absent => None,
            Self::Present(v) => Some(v),
        }
    }

    /// Consume into `Option<T>`.
    pub fn into_option(self) -> Option<T> {
        match self {
            Self::Absent => None,
            Self::Present(v) => Some(v),
        }
    }
}

impl<T> From<Option<T>> for MaybeAbsent<T> {
    fn from(value: Option<T>) -> Self {
        match value {
            Some(v) => Self::Present(v),
            None => Self::Absent,
        }
    }
}

/// Serialized dimensional quantity representation `{ value, unit }`.
#[derive(Debug, Clone, PartialEq)]
pub struct QuantityValue {
    /// Scalar magnitude expressed in `unit`.
    pub value: f64,
    /// Unit symbol (for example `"ms"`, `"s"`).
    pub unit: String,
}

impl QuantityValue {
    /// Construct a normalized quantity value.
    pub fn new(value: f64, unit: impl Into<String>) -> Self {
        Self {
            value: if value == 0.0 { 0.0 } else { value },
            unit: unit.into(),
        }
    }
}

pub(crate) fn segs_to_path_segs(segs: &[PathSeg]) -> String {
    let mut out = String::from("$");
    for seg in segs {
        match seg {
            PathSeg::Index(i) => out.push_str(&format!("[{i}]")),
            PathSeg::Key(k) => {
                let mut chars = k.chars();
                let ident = matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
                    && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
                if ident {
                    out.push('.');
                    out.push_str(k);
                } else {
                    let esc = serde_escape_key(k);
                    out.push_str(&format!("[\"{esc}\"]"));
                }
            }
        }
    }
    out
}

fn serde_escape_key(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

fn decode_issue(code: Option<&str>, msg: impl Into<String>, path: &[PathSeg]) -> SchemaIssue {
    SchemaIssue {
        code: code.map(str::to_string),
        id: None,
        severity: IrSeverity::Error,
        message: msg.into(),
        path: path.to_vec(),
        decl_path: segs_to_path_segs(path),
    }
}

/// Convert a typed Rust host value into a lossless [`CoreValue`].
pub trait IntoCoreValue {
    /// Convert `self` into a [`CoreValue`].
    fn into_core_value(self) -> CoreValue;
}

/// Decode a validated [`CoreValue`] into a typed Rust host value.
pub trait FromCoreValue: Sized {
    /// Decode `val` at `path`, returning an [`E5008`](crate::schema::SchemaIssue) error on integer overflow.
    fn from_core_value_at(val: &CoreValue, path: &[PathSeg]) -> Result<Self, SchemaIssue>;

    /// Decode `val` at the root path `$`.
    fn from_core_value(val: &CoreValue) -> Result<Self, SchemaIssue> {
        Self::from_core_value_at(val, &[])
    }
}

impl IntoCoreValue for CoreValue {
    fn into_core_value(self) -> CoreValue {
        self
    }
}

impl FromCoreValue for CoreValue {
    fn from_core_value_at(val: &CoreValue, _path: &[PathSeg]) -> Result<Self, SchemaIssue> {
        Ok(val.clone())
    }
}

impl IntoCoreValue for () {
    fn into_core_value(self) -> CoreValue {
        CoreValue::Null
    }
}

impl FromCoreValue for () {
    fn from_core_value_at(val: &CoreValue, path: &[PathSeg]) -> Result<Self, SchemaIssue> {
        match val {
            CoreValue::Null => Ok(()),
            _ => Err(decode_issue(Some("E4001"), "expected null", path)),
        }
    }
}

impl IntoCoreValue for bool {
    fn into_core_value(self) -> CoreValue {
        CoreValue::Bool(self)
    }
}

impl FromCoreValue for bool {
    fn from_core_value_at(val: &CoreValue, path: &[PathSeg]) -> Result<Self, SchemaIssue> {
        match val {
            CoreValue::Bool(b) => Ok(*b),
            _ => Err(decode_issue(Some("E4001"), "expected bool", path)),
        }
    }
}

impl IntoCoreValue for String {
    fn into_core_value(self) -> CoreValue {
        CoreValue::Str(self)
    }
}

impl IntoCoreValue for &str {
    fn into_core_value(self) -> CoreValue {
        CoreValue::Str(self.to_string())
    }
}

impl FromCoreValue for String {
    fn from_core_value_at(val: &CoreValue, path: &[PathSeg]) -> Result<Self, SchemaIssue> {
        match val {
            CoreValue::Str(s) => Ok(s.clone()),
            _ => Err(decode_issue(Some("E4001"), "expected string", path)),
        }
    }
}

impl IntoCoreValue for BigInt {
    fn into_core_value(self) -> CoreValue {
        CoreValue::Int(self)
    }
}

impl FromCoreValue for BigInt {
    fn from_core_value_at(val: &CoreValue, path: &[PathSeg]) -> Result<Self, SchemaIssue> {
        match val {
            CoreValue::Int(b) => Ok(b.clone()),
            _ => Err(decode_issue(Some("E4001"), "expected integer", path)),
        }
    }
}

macro_rules! impl_signed_int_core {
    ($($t:ty),+ $(,)?) => {
        $(
            impl IntoCoreValue for $t {
                fn into_core_value(self) -> CoreValue {
                    CoreValue::Int(BigInt::from(self))
                }
            }

            impl FromCoreValue for $t {
                fn from_core_value_at(val: &CoreValue, path: &[PathSeg]) -> Result<Self, SchemaIssue> {
                    match val {
                        CoreValue::Int(b) => Self::try_from(b).map_err(|_| {
                            decode_issue(
                                Some("E5008"),
                                format!(
                                    "integer {b} exceeds {} range ({}..={}); use num_bigint::BigInt",
                                    stringify!($t),
                                    Self::MIN,
                                    Self::MAX
                                ),
                                path,
                            )
                        }),
                        _ => Err(decode_issue(Some("E4001"), "expected integer", path)),
                    }
                }
            }
        )+
    };
}

macro_rules! impl_unsigned_int_core {
    ($($t:ty),+ $(,)?) => {
        $(
            impl IntoCoreValue for $t {
                fn into_core_value(self) -> CoreValue {
                    CoreValue::Int(BigInt::from(self))
                }
            }

            impl FromCoreValue for $t {
                fn from_core_value_at(val: &CoreValue, path: &[PathSeg]) -> Result<Self, SchemaIssue> {
                    match val {
                        CoreValue::Int(b) => Self::try_from(b).map_err(|_| {
                            decode_issue(
                                Some("E5008"),
                                format!(
                                    "integer {b} exceeds {} range ({}..={}); use num_bigint::BigInt",
                                    stringify!($t),
                                    Self::MIN,
                                    Self::MAX
                                ),
                                path,
                            )
                        }),
                        _ => Err(decode_issue(Some("E4001"), "expected integer", path)),
                    }
                }
            }
        )+
    };
}

impl_signed_int_core!(i8, i16, i32, i64, isize);
impl_unsigned_int_core!(u8, u16, u32, u64, usize);

impl IntoCoreValue for f64 {
    fn into_core_value(self) -> CoreValue {
        CoreValue::Float(if self == 0.0 { 0.0 } else { self })
    }
}

impl FromCoreValue for f64 {
    fn from_core_value_at(val: &CoreValue, path: &[PathSeg]) -> Result<Self, SchemaIssue> {
        match val {
            CoreValue::Float(f) => Ok(*f),
            CoreValue::Int(b) => b
                .to_string()
                .parse::<f64>()
                .ok()
                .filter(|f| f.is_finite())
                .ok_or_else(|| {
                    decode_issue(
                        Some("E5008"),
                        format!("integer {b} exceeds finite f64 range"),
                        path,
                    )
                }),
            _ => Err(decode_issue(Some("E4001"), "expected float", path)),
        }
    }
}

impl<Target> IntoCoreValue for RefPath<Target> {
    fn into_core_value(self) -> CoreValue {
        CoreValue::Str(self.path)
    }
}

impl<Target> FromCoreValue for RefPath<Target> {
    fn from_core_value_at(val: &CoreValue, path: &[PathSeg]) -> Result<Self, SchemaIssue> {
        match val {
            CoreValue::Str(s) => Ok(Self::new(s.clone())),
            _ => Err(decode_issue(
                Some("E4001"),
                "expected reference path string",
                path,
            )),
        }
    }
}

impl IntoCoreValue for QuantityValue {
    fn into_core_value(self) -> CoreValue {
        CoreValue::Object(vec![
            (
                "value".into(),
                CoreValue::Float(if self.value == 0.0 { 0.0 } else { self.value }),
            ),
            ("unit".into(), CoreValue::Str(self.unit)),
        ])
    }
}

impl FromCoreValue for QuantityValue {
    fn from_core_value_at(val: &CoreValue, path: &[PathSeg]) -> Result<Self, SchemaIssue> {
        let CoreValue::Object(entries) = val else {
            return Err(decode_issue(
                Some("E4001"),
                "expected quantity object",
                path,
            ));
        };
        let mut num = None;
        let mut unit = None;
        for (k, v) in entries {
            if k == "value" {
                let mut child = path.to_vec();
                child.push(PathSeg::Key("value".into()));
                num = Some(f64::from_core_value_at(v, &child)?);
            } else if k == "unit" {
                let mut child = path.to_vec();
                child.push(PathSeg::Key("unit".into()));
                unit = Some(String::from_core_value_at(v, &child)?);
            }
        }
        match (num, unit) {
            (Some(value), Some(unit)) => Ok(Self::new(value, unit)),
            _ => Err(decode_issue(
                Some("E4001"),
                "expected { value, unit } quantity",
                path,
            )),
        }
    }
}

impl<T: IntoCoreValue> IntoCoreValue for Option<T> {
    fn into_core_value(self) -> CoreValue {
        match self {
            Some(v) => v.into_core_value(),
            None => CoreValue::Null,
        }
    }
}

impl<T: FromCoreValue> FromCoreValue for Option<T> {
    fn from_core_value_at(val: &CoreValue, path: &[PathSeg]) -> Result<Self, SchemaIssue> {
        match val {
            CoreValue::Null => Ok(None),
            other => T::from_core_value_at(other, path).map(Some),
        }
    }
}

impl<T: IntoCoreValue> IntoCoreValue for Vec<T> {
    fn into_core_value(self) -> CoreValue {
        CoreValue::Array(
            self.into_iter()
                .map(IntoCoreValue::into_core_value)
                .collect(),
        )
    }
}

impl<T: FromCoreValue> FromCoreValue for Vec<T> {
    fn from_core_value_at(val: &CoreValue, path: &[PathSeg]) -> Result<Self, SchemaIssue> {
        let CoreValue::Array(items) = val else {
            return Err(decode_issue(Some("E4001"), "expected array", path));
        };
        let mut out = Vec::with_capacity(items.len());
        for (i, item) in items.iter().enumerate() {
            let mut child = path.to_vec();
            child.push(PathSeg::Index(i));
            out.push(T::from_core_value_at(item, &child)?);
        }
        Ok(out)
    }
}

impl<T: IntoCoreValue> IntoCoreValue for IndexMap<String, T> {
    fn into_core_value(self) -> CoreValue {
        CoreValue::Object(
            self.into_iter()
                .map(|(k, v)| (k, v.into_core_value()))
                .collect(),
        )
    }
}

impl<T: FromCoreValue> FromCoreValue for IndexMap<String, T> {
    fn from_core_value_at(val: &CoreValue, path: &[PathSeg]) -> Result<Self, SchemaIssue> {
        let CoreValue::Object(entries) = val else {
            return Err(decode_issue(Some("E4001"), "expected object", path));
        };
        let mut out = IndexMap::with_capacity(entries.len());
        for (k, v) in entries {
            let mut child = path.to_vec();
            child.push(PathSeg::Key(k.clone()));
            out.insert(k.clone(), T::from_core_value_at(v, &child)?);
        }
        Ok(out)
    }
}

impl<T: IntoCoreValue> IntoCoreValue for BTreeMap<String, T> {
    fn into_core_value(self) -> CoreValue {
        CoreValue::Object(
            self.into_iter()
                .map(|(k, v)| (k, v.into_core_value()))
                .collect(),
        )
    }
}

impl<T: FromCoreValue> FromCoreValue for BTreeMap<String, T> {
    fn from_core_value_at(val: &CoreValue, path: &[PathSeg]) -> Result<Self, SchemaIssue> {
        let CoreValue::Object(entries) = val else {
            return Err(decode_issue(Some("E4001"), "expected object", path));
        };
        let mut out = BTreeMap::new();
        for (k, v) in entries {
            let mut child = path.to_vec();
            child.push(PathSeg::Key(k.clone()));
            out.insert(k.clone(), T::from_core_value_at(v, &child)?);
        }
        Ok(out)
    }
}

// ---------------- Reference resolution helper ----------------

/// Traverse a evaluated [`CoreValue`] tree along a canonical Decl reference path (`$.a[0]`).
pub fn resolve_ref_raw<'a>(root: &'a CoreValue, ref_path: &str) -> Option<&'a CoreValue> {
    if ref_path.is_empty() {
        return None;
    }
    let segs = parse_path(ref_path, "$").ok()?;
    if segs.is_empty() || seg_text(&segs[0]) != "$" {
        return None;
    }
    let mut cur = root;
    for seg in &segs[1..] {
        match seg {
            Seg::Idx(idx) => {
                let CoreValue::Array(items) = cur else {
                    return None;
                };
                cur = items.get(*idx)?;
            }
            Seg::Name(name) | Seg::Key(name) => {
                let CoreValue::Object(entries) = cur else {
                    return None;
                };
                cur = entries
                    .iter()
                    .find(|(k, _)| k.as_str() == &**name)
                    .map(|(_, v)| v)?;
            }
        }
    }
    Some(cur)
}

/// Resolve a canonical Decl reference path against `root` and decode it as `T`.
pub fn resolve_ref<T: FromCoreValue>(root: &CoreValue, ref_path: &str) -> Option<T> {
    let val = resolve_ref_raw(root, ref_path)?;
    T::from_core_value(val).ok()
}

// ---------------- SchemaError ----------------

/// Error returned when schema compilation, validation, or decoding produces error diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaError {
    /// Human-readable summary message.
    pub message: String,
    /// Structured Stage 2 diagnostics attached to this failure.
    pub issues: Vec<SchemaIssue>,
}

impl SchemaError {
    /// Construct a [`SchemaError`] from structured issues and an optional summary override.
    pub fn new(issues: Vec<SchemaIssue>, message: Option<String>) -> Self {
        let msg = message.unwrap_or_else(|| {
            if let Some(first) = issues.first() {
                let p = if first.decl_path.is_empty() {
                    "$"
                } else {
                    &first.decl_path
                };
                format!("{p}: {}", first.message)
            } else {
                "schema validation failed".to_string()
            }
        });
        Self {
            message: msg,
            issues,
        }
    }
}

impl fmt::Display for SchemaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SchemaError {}

// ---------------- Deterministic binder counter ----------------

thread_local! {
    static BINDER_DEPTH: Cell<usize> = const { Cell::new(0) };
}

fn with_binder<R>(as_name: Option<&str>, f: impl FnOnce(String) -> R) -> (String, R) {
    let depth = BINDER_DEPTH.with(|d| {
        let cur = d.get();
        d.set(cur + 1);
        cur
    });
    let param = as_name
        .map(str::to_string)
        .unwrap_or_else(|| format!("_v{depth}"));
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            BINDER_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
        }
    }
    let _g = Guard;
    let res = f(param.clone());
    (param, res)
}

fn with_binder2<R>(f: impl FnOnce(String, String) -> R) -> (String, String, R) {
    let (p1, p2) = BINDER_DEPTH.with(|d| {
        let cur = d.get();
        d.set(cur + 2);
        (format!("_v{cur}"), format!("_v{}", cur + 1))
    });
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            BINDER_DEPTH.with(|d| d.set(d.get().saturating_sub(2)));
        }
    }
    let _g = Guard;
    let res = f(p1.clone(), p2.clone());
    (p1, p2, res)
}

// ---------------- Schema descriptors ----------------

/// Structural host kind tag recorded for each [`SchemaType`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HostKindTag {
    /// String primitive or length-refined string.
    String,
    /// Arbitrary-precision integer (`int`).
    Int,
    /// Non-negative integer (`uint` / bounded bit-width).
    Uint,
    /// Explicit big integer (`bigint` host target).
    BigInt,
    /// Finite IEEE-754 float (`float`).
    Float,
    /// Boolean (`bool`).
    Bool,
    /// Null (`null`).
    Null,
    /// Literal singleton.
    Lit,
    /// Inclusive or half-open numeric range.
    Range,
    /// Regular-expression string pattern.
    Pattern,
    /// Homogeneous array.
    Array,
    /// Key-value map.
    Map,
    /// Record / object.
    Object,
    /// Union (`A | B`).
    Union,
    /// Intersection (`A & B`).
    Isect,
    /// Nullable sugar (`T | null`).
    Nullable,
    /// Optional record field (`k?: T`).
    Optional,
    /// Defaulted record field (`k: T = expr`).
    Default,
    /// First-class path reference (`ref<T>`).
    Ref,
    /// Named type reference placeholder.
    RefType,
    /// Dimensional quantity (`quantity<D>`).
    Quantity,
    /// Predicate refinement (`T where ...`).
    Refine,
}

/// Symbolic schema expression paired with referenced [`SchemaType`] nodes for auto-lifting.
#[derive(Debug, Clone)]
pub struct SchemaExpr {
    /// Underlying portable IR expression.
    pub ir: IrExpr,
    /// Referenced schema handles collected while composing this expression.
    pub refs: Vec<SchemaType>,
}

impl SchemaExpr {
    /// Construct a symbolic expression directly from an [`IrExpr`] and schema references.
    pub fn new(ir: IrExpr, refs: Vec<SchemaType>) -> Self {
        Self { ir, refs }
    }

    /// Construct a symbolic expression from an [`IrExpr`].
    pub fn from_ir(ir: IrExpr) -> Self {
        Self {
            ir,
            refs: Vec::new(),
        }
    }

    fn bin(&self, op: &str, rhs: impl Into<SchemaExpr>) -> Self {
        let r = rhs.into();
        let mut refs = self.refs.clone();
        refs.extend(r.refs);
        Self {
            ir: IrExpr::Bin {
                op: op.to_string(),
                l: Box::new(self.ir.clone()),
                r: Box::new(r.ir),
            },
            refs,
        }
    }

    /// Equality (`==`).
    pub fn eq(&self, rhs: impl Into<SchemaExpr>) -> Self {
        self.bin("==", rhs)
    }
    /// Inequality (`!=`).
    pub fn ne(&self, rhs: impl Into<SchemaExpr>) -> Self {
        self.bin("!=", rhs)
    }
    /// Less-than (`<`).
    pub fn lt(&self, rhs: impl Into<SchemaExpr>) -> Self {
        self.bin("<", rhs)
    }
    /// Less-than-or-equal (`<=`).
    pub fn le(&self, rhs: impl Into<SchemaExpr>) -> Self {
        self.bin("<=", rhs)
    }
    /// Greater-than (`>`).
    pub fn gt(&self, rhs: impl Into<SchemaExpr>) -> Self {
        self.bin(">", rhs)
    }
    /// Greater-than-or-equal (`>=`).
    pub fn ge(&self, rhs: impl Into<SchemaExpr>) -> Self {
        self.bin(">=", rhs)
    }
    /// Addition (`+`).
    pub fn add(&self, rhs: impl Into<SchemaExpr>) -> Self {
        self.bin("+", rhs)
    }
    /// Subtraction (`-`).
    pub fn sub(&self, rhs: impl Into<SchemaExpr>) -> Self {
        self.bin("-", rhs)
    }
    /// Multiplication (`*`).
    pub fn mul(&self, rhs: impl Into<SchemaExpr>) -> Self {
        self.bin("*", rhs)
    }
    /// Division (`/`).
    pub fn div(&self, rhs: impl Into<SchemaExpr>) -> Self {
        self.bin("/", rhs)
    }
    /// Remainder (`%`).
    pub fn modulo(&self, rhs: impl Into<SchemaExpr>) -> Self {
        self.bin("%", rhs)
    }
    /// Bitwise AND (`&`).
    pub fn bit_and(&self, rhs: impl Into<SchemaExpr>) -> Self {
        self.bin("&", rhs)
    }
    /// Bitwise OR (`|`).
    pub fn bit_or(&self, rhs: impl Into<SchemaExpr>) -> Self {
        self.bin("|", rhs)
    }
    /// Bitwise XOR (`^`).
    pub fn bit_xor(&self, rhs: impl Into<SchemaExpr>) -> Self {
        self.bin("^", rhs)
    }
    /// Bitwise shift left (`<<`).
    pub fn shl(&self, rhs: impl Into<SchemaExpr>) -> Self {
        self.bin("<<", rhs)
    }
    /// Bitwise shift right (`>>`).
    pub fn shr(&self, rhs: impl Into<SchemaExpr>) -> Self {
        self.bin(">>", rhs)
    }
    /// Logical AND (`&&`).
    pub fn and(&self, rhs: impl Into<SchemaExpr>) -> Self {
        self.bin("&&", rhs)
    }
    /// Logical OR (`||`).
    pub fn or(&self, rhs: impl Into<SchemaExpr>) -> Self {
        self.bin("||", rhs)
    }
    /// Null/absence coalescing (`??`).
    pub fn coalesce(&self, rhs: impl Into<SchemaExpr>) -> Self {
        self.bin("??", rhs)
    }
    /// Membership test for a literal key (`has`).
    pub fn has(&self, key: impl Into<String>) -> Self {
        self.bin(
            "has",
            SchemaExpr::from_ir(IrExpr::Lit(IrScalar::Str(key.into()))),
        )
    }
    /// Membership test (`in`).
    pub fn is_in(&self, container: impl Into<SchemaExpr>) -> Self {
        self.bin("in", container)
    }
    /// Regular-expression match (`matches`).
    pub fn matches(&self, pattern: impl Into<String>) -> Self {
        Self {
            ir: IrExpr::Bin {
                op: "matches".into(),
                l: Box::new(self.ir.clone()),
                r: Box::new(IrExpr::Pattern(pattern.into())),
            },
            refs: self.refs.clone(),
        }
    }
    /// Logical negation (`!`).
    pub fn not(&self) -> Self {
        Self {
            ir: IrExpr::Un {
                op: "!".into(),
                x: Box::new(self.ir.clone()),
            },
            refs: self.refs.clone(),
        }
    }
    /// Unary negation (`-`).
    pub fn neg(&self) -> Self {
        Self {
            ir: IrExpr::Un {
                op: "-".into(),
                x: Box::new(self.ir.clone()),
            },
            refs: self.refs.clone(),
        }
    }
    /// Bitwise NOT (`~`).
    pub fn bit_not(&self) -> Self {
        Self {
            ir: IrExpr::Un {
                op: "~".into(),
                x: Box::new(self.ir.clone()),
            },
            refs: self.refs.clone(),
        }
    }
    /// Required property projection (`x.name`).
    pub fn prop(&self, name: impl Into<String>) -> Self {
        Self {
            ir: IrExpr::Member {
                x: Box::new(self.ir.clone()),
                name: name.into(),
                safe: false,
            },
            refs: self.refs.clone(),
        }
    }
    /// Safe/optional property projection (`x?.name`).
    pub fn opt_prop(&self, name: impl Into<String>) -> Self {
        Self {
            ir: IrExpr::Member {
                x: Box::new(self.ir.clone()),
                name: name.into(),
                safe: true,
            },
            refs: self.refs.clone(),
        }
    }
    /// Sequence or map indexing (`x[idx]`).
    pub fn at(&self, idx: impl Into<SchemaExpr>) -> Self {
        let ix = idx.into();
        let mut refs = self.refs.clone();
        refs.extend(ix.refs);
        Self {
            ir: IrExpr::Index {
                x: Box::new(self.ir.clone()),
                i: Box::new(ix.ir),
            },
            refs,
        }
    }
    /// Shallow record copy-update (`base with { ... }`).
    pub fn with_patch(&self, entries: Vec<(String, SchemaExpr)>) -> Self {
        let mut refs = self.refs.clone();
        let mut ir_entries = Vec::with_capacity(entries.len());
        for (key, val) in entries {
            refs.extend(val.refs);
            ir_entries.push(IrObjEntry::Kv { key, val: val.ir });
        }
        Self {
            ir: IrExpr::With {
                base: Box::new(self.ir.clone()),
                patch: Box::new(IrExpr::Obj(ir_entries)),
            },
            refs,
        }
    }
    /// Conditional expression (`if self then then_branch else else_branch`).
    pub fn if_then_else(
        &self,
        then_expr: impl Into<SchemaExpr>,
        else_expr: impl Into<SchemaExpr>,
    ) -> Self {
        expr::if_else(self.clone(), then_expr, else_expr)
    }
    /// Array comprehension (`[head for v in self if where]`).
    pub fn select<F, W>(&self, project: F, where_pred: Option<W>, as_name: Option<&str>) -> Self
    where
        F: FnOnce(&SchemaExpr) -> SchemaExpr,
        W: FnOnce(&SchemaExpr) -> SchemaExpr,
    {
        let mut refs = self.refs.clone();
        let mut filters = Vec::new();
        let (param, head_ir) = with_binder(as_name, |v| {
            let sym = SchemaExpr::from_ir(IrExpr::Name(v));
            if let Some(wf) = where_pred {
                let w = wf(&sym);
                refs.extend(w.refs);
                filters.push(w.ir);
            }
            let h = project(&sym);
            refs.extend(h.refs);
            h.ir
        });
        Self {
            ir: IrExpr::Comp {
                head: Box::new(head_ir),
                clauses: vec![IrForClause {
                    v: param,
                    iter: self.ir.clone(),
                    filters,
                }],
            },
            refs,
        }
    }
    /// Map comprehension (`{ k: v for item in self if where }`).
    pub fn to_map<KF, VF, W>(
        &self,
        key_fn: KF,
        val_fn: VF,
        where_pred: Option<W>,
        as_name: Option<&str>,
    ) -> Self
    where
        KF: FnOnce(&SchemaExpr) -> SchemaExpr,
        VF: FnOnce(&SchemaExpr) -> SchemaExpr,
        W: FnOnce(&SchemaExpr) -> SchemaExpr,
    {
        let mut refs = self.refs.clone();
        let mut filters = Vec::new();
        let (param, (key_ir, val_ir)) = with_binder(as_name, |v| {
            let sym = SchemaExpr::from_ir(IrExpr::Name(v));
            if let Some(wf) = where_pred {
                let w = wf(&sym);
                refs.extend(w.refs);
                filters.push(w.ir);
            }
            let k = key_fn(&sym);
            let val = val_fn(&sym);
            refs.extend(k.refs);
            refs.extend(val.refs);
            (k.ir, val.ir)
        });
        Self {
            ir: IrExpr::MapComp {
                key: Box::new(key_ir),
                val: Box::new(val_ir),
                clauses: vec![IrForClause {
                    v: param,
                    iter: self.ir.clone(),
                    filters,
                }],
            },
            refs,
        }
    }
}

impl From<&SchemaExpr> for SchemaExpr {
    fn from(v: &SchemaExpr) -> Self {
        v.clone()
    }
}
impl From<IrExpr> for SchemaExpr {
    fn from(ir: IrExpr) -> Self {
        Self::from_ir(ir)
    }
}
impl From<&str> for SchemaExpr {
    fn from(s: &str) -> Self {
        Self::from_ir(IrExpr::Lit(IrScalar::Str(s.to_string())))
    }
}
impl From<String> for SchemaExpr {
    fn from(s: String) -> Self {
        Self::from_ir(IrExpr::Lit(IrScalar::Str(s)))
    }
}
impl From<bool> for SchemaExpr {
    fn from(b: bool) -> Self {
        Self::from_ir(IrExpr::Lit(IrScalar::Bool(b)))
    }
}
impl From<i32> for SchemaExpr {
    fn from(n: i32) -> Self {
        Self::from_ir(IrExpr::Lit(IrScalar::Int(n.to_string())))
    }
}
impl From<i64> for SchemaExpr {
    fn from(n: i64) -> Self {
        Self::from_ir(IrExpr::Lit(IrScalar::Int(n.to_string())))
    }
}
impl From<u64> for SchemaExpr {
    fn from(n: u64) -> Self {
        Self::from_ir(IrExpr::Lit(IrScalar::Int(n.to_string())))
    }
}
impl From<BigInt> for SchemaExpr {
    fn from(n: BigInt) -> Self {
        Self::from_ir(IrExpr::Lit(IrScalar::Int(n.to_string())))
    }
}
impl From<&BigInt> for SchemaExpr {
    fn from(n: &BigInt) -> Self {
        Self::from_ir(IrExpr::Lit(IrScalar::Int(n.to_string())))
    }
}
impl From<f64> for SchemaExpr {
    fn from(n: f64) -> Self {
        let cf = canonical_float(n).expect("finite float literal");
        Self::from_ir(IrExpr::Lit(IrScalar::Float(cf)))
    }
}

/// Template interpolation fragment input for [`tpl`].
#[derive(Clone)]
pub enum TemplateFragment {
    /// Static text fragment.
    Text(String),
    /// Dynamic interpolated expression fragment.
    Expr(SchemaExpr),
}

impl From<&str> for TemplateFragment {
    fn from(s: &str) -> Self {
        Self::Text(s.to_string())
    }
}

impl From<String> for TemplateFragment {
    fn from(s: String) -> Self {
        Self::Text(s)
    }
}

impl From<SchemaExpr> for TemplateFragment {
    fn from(e: SchemaExpr) -> Self {
        Self::Expr(e)
    }
}

impl From<&SchemaExpr> for TemplateFragment {
    fn from(e: &SchemaExpr) -> Self {
        Self::Expr(e.clone())
    }
}

/// Build an interpolated string template [`SchemaExpr`].
pub fn tpl<I>(fragments: I) -> SchemaExpr
where
    I: IntoIterator,
    I::Item: Into<TemplateFragment>,
{
    let mut parts = Vec::new();
    let mut refs = Vec::new();
    for frag in fragments {
        match frag.into() {
            TemplateFragment::Text(t) => {
                if !t.is_empty() {
                    parts.push(IrTemplatePart::Text(t));
                }
            }
            TemplateFragment::Expr(e) => {
                refs.extend(e.refs);
                parts.push(IrTemplatePart::Expr(e.ir));
            }
        }
    }
    SchemaExpr::new(IrExpr::Template(parts), refs)
}

/// Object/array item wrapper supporting spread syntax (`...expr`).
#[derive(Clone)]
pub enum SpreadOrExpr {
    /// Spread element or object properties.
    Spread(SchemaExpr),
    /// Plain value item.
    Expr(SchemaExpr),
}

impl<T: Into<SchemaExpr>> From<T> for SpreadOrExpr {
    fn from(v: T) -> Self {
        Self::Expr(v.into())
    }
}

/// Match arm descriptor for [`expr::match_expr`].
pub struct MatchArmSpec {
    /// Matched type (or `None` for wildcard fallback arm `_`).
    pub ty: Option<MatchTypeTarget>,
    /// Optional explicit arm binder name.
    pub as_name: Option<String>,
    /// Matched body builder.
    pub body: Box<dyn FnOnce(&SchemaExpr) -> SchemaExpr>,
    /// Referenced schema handles collected from the target type.
    pub refs: Vec<SchemaType>,
}

/// Target type reference in [`MatchArmSpec`].
#[derive(Clone)]
pub enum MatchTypeTarget {
    /// Named type reference by string.
    Named(String),
    /// Schema descriptor.
    Schema(SchemaType),
}

impl From<&str> for MatchTypeTarget {
    fn from(s: &str) -> Self {
        Self::Named(s.to_string())
    }
}
impl From<String> for MatchTypeTarget {
    fn from(s: String) -> Self {
        Self::Named(s)
    }
}
impl From<&SchemaType> for MatchTypeTarget {
    fn from(s: &SchemaType) -> Self {
        Self::Schema(s.clone())
    }
}
impl From<SchemaType> for MatchTypeTarget {
    fn from(s: SchemaType) -> Self {
        Self::Schema(s)
    }
}

/// Comprehension loop clause specification for [`expr::comp`] and [`expr::map_comp`].
pub struct CompClauseSpec {
    /// Iterable expression.
    pub iter: SchemaExpr,
    /// Optional explicit loop binder name.
    pub as_name: Option<String>,
    /// Optional filter predicate.
    pub where_pred: Option<Box<dyn FnOnce(&SchemaExpr) -> SchemaExpr>>,
}

/// Lift any host [`CoreValue`] cleanly into a literal [`IrExpr`].
pub fn lift_core_value_to_ir(val: &CoreValue) -> IrExpr {
    match val {
        CoreValue::Null => IrExpr::Lit(IrScalar::Null),
        CoreValue::Bool(b) => IrExpr::Lit(IrScalar::Bool(*b)),
        CoreValue::Int(b) => IrExpr::Lit(IrScalar::Int(b.to_string())),
        CoreValue::Float(f) => {
            let cf = canonical_float(*f).expect("finite float");
            IrExpr::Lit(IrScalar::Float(cf))
        }
        CoreValue::Str(s) => IrExpr::Lit(IrScalar::Str(s.clone())),
        CoreValue::Array(items) => IrExpr::Arr(
            items
                .iter()
                .map(|it| IrArrItem {
                    spread: false,
                    expr: lift_core_value_to_ir(it),
                })
                .collect(),
        ),
        CoreValue::Object(entries) => IrExpr::Obj(
            entries
                .iter()
                .map(|(k, v)| IrObjEntry::Kv {
                    key: k.clone(),
                    val: lift_core_value_to_ir(v),
                })
                .collect(),
        ),
    }
}

fn std_member(ns: &str, fn_name: &str) -> IrExpr {
    IrExpr::Member {
        x: Box::new(IrExpr::Member {
            x: Box::new(IrExpr::Name("std".into())),
            name: ns.into(),
            safe: false,
        }),
        name: fn_name.into(),
        safe: false,
    }
}

fn std_call(ns: &str, fn_name: &str, args: Vec<SchemaExpr>) -> SchemaExpr {
    let mut refs = Vec::new();
    let mut ir_args = Vec::with_capacity(args.len());
    for a in args {
        refs.extend(a.refs);
        ir_args.push(a.ir);
    }
    SchemaExpr::new(
        IrExpr::Call {
            fun: Box::new(std_member(ns, fn_name)),
            args: ir_args,
        },
        refs,
    )
}

fn lambda1(fn_body: impl FnOnce(&SchemaExpr) -> SchemaExpr, as_name: Option<&str>) -> SchemaExpr {
    let mut refs = Vec::new();
    let (param, body) = with_binder(as_name, |v| {
        let res = fn_body(&SchemaExpr::from_ir(IrExpr::Name(v)));
        refs.extend(res.refs);
        res.ir
    });
    SchemaExpr::new(
        IrExpr::Lambda {
            params: vec![param],
            body: Box::new(body),
        },
        refs,
    )
}

fn lambda2(fn_body: impl FnOnce(&SchemaExpr, &SchemaExpr) -> SchemaExpr) -> SchemaExpr {
    let mut refs = Vec::new();
    let (p1, p2, body) = with_binder2(|a, b| {
        let res = fn_body(
            &SchemaExpr::from_ir(IrExpr::Name(a)),
            &SchemaExpr::from_ir(IrExpr::Name(b)),
        );
        refs.extend(res.refs);
        res.ir
    });
    SchemaExpr::new(
        IrExpr::Lambda {
            params: vec![p1, p2],
            body: Box::new(body),
        },
        refs,
    )
}

/// Symbolic expression builders (Tiers 0–2).
pub mod expr {
    use super::*;

    /// Literal null expression.
    pub fn null() -> SchemaExpr {
        SchemaExpr::from_ir(IrExpr::Lit(IrScalar::Null))
    }
    /// Literal integer expression.
    pub fn int(v: impl Into<BigInt>) -> SchemaExpr {
        SchemaExpr::from_ir(IrExpr::Lit(IrScalar::Int(v.into().to_string())))
    }
    /// Literal finite float expression.
    pub fn float(v: f64) -> SchemaExpr {
        let cf = canonical_float(v).expect("non-finite expr::float literal");
        SchemaExpr::from_ir(IrExpr::Lit(IrScalar::Float(cf)))
    }
    /// Literal string expression.
    pub fn str(v: impl Into<String>) -> SchemaExpr {
        SchemaExpr::from_ir(IrExpr::Lit(IrScalar::Str(v.into())))
    }
    /// Literal boolean expression.
    pub fn bool(v: bool) -> SchemaExpr {
        SchemaExpr::from_ir(IrExpr::Lit(IrScalar::Bool(v)))
    }
    /// Identifier reference.
    pub fn name(ident: impl Into<String>) -> SchemaExpr {
        SchemaExpr::from_ir(IrExpr::Name(ident.into()))
    }
    /// Quantity literal expression.
    pub fn qty(num: f64, unit: impl Into<String>) -> SchemaExpr {
        let cf = canonical_float(num).expect("non-finite quantity magnitude");
        SchemaExpr::from_ir(IrExpr::Quantity {
            num: cf,
            unit: unit.into(),
        })
    }
    /// Regular-expression literal node.
    pub fn pattern(re: impl Into<String>) -> SchemaExpr {
        SchemaExpr::from_ir(IrExpr::Pattern(re.into()))
    }
    /// Range expression (`lo..hi` or `lo..<hi`).
    pub fn range(lo: impl Into<SchemaExpr>, hi: impl Into<SchemaExpr>, excl: bool) -> SchemaExpr {
        let l = lo.into();
        let r = hi.into();
        let mut refs = l.refs;
        refs.extend(r.refs);
        SchemaExpr::new(
            IrExpr::Bin {
                op: if excl { "..<".into() } else { "..".into() },
                l: Box::new(l.ir),
                r: Box::new(r.ir),
            },
            refs,
        )
    }
    /// Conditional expression (`if c then t else f`).
    pub fn if_else(
        cond: impl Into<SchemaExpr>,
        t_branch: impl Into<SchemaExpr>,
        f_branch: impl Into<SchemaExpr>,
    ) -> SchemaExpr {
        let c = cond.into();
        let t = t_branch.into();
        let f = f_branch.into();
        let mut refs = c.refs;
        refs.extend(t.refs);
        refs.extend(f.refs);
        SchemaExpr::new(
            IrExpr::If {
                c: Box::new(c.ir),
                t: Box::new(t.ir),
                f: Box::new(f.ir),
            },
            refs,
        )
    }
    /// Construct a spread array item (`...expr`).
    pub fn spread(expr: impl Into<SchemaExpr>) -> SpreadOrExpr {
        SpreadOrExpr::Spread(expr.into())
    }
    /// Construct an array literal expression with optional spread items.
    pub fn arr<I>(items: I) -> SchemaExpr
    where
        I: IntoIterator,
        I::Item: Into<SpreadOrExpr>,
    {
        let mut refs = Vec::new();
        let mut ir_items = Vec::new();
        for it in items {
            match it.into() {
                SpreadOrExpr::Spread(e) => {
                    refs.extend(e.refs);
                    ir_items.push(IrArrItem {
                        spread: true,
                        expr: e.ir,
                    });
                }
                SpreadOrExpr::Expr(e) => {
                    refs.extend(e.refs);
                    ir_items.push(IrArrItem {
                        spread: false,
                        expr: e.ir,
                    });
                }
            }
        }
        SchemaExpr::new(IrExpr::Arr(ir_items), refs)
    }
    /// Object entry descriptor (either key-value pair or spread).
    pub enum ObjEntryInput {
        /// Explicit key-value entry.
        Kv(String, SchemaExpr),
        /// Spread entry.
        Spread(SchemaExpr),
    }
    /// Helper for key-value entries inside [`expr::obj`].
    pub fn kv(key: impl Into<String>, val: impl Into<SchemaExpr>) -> ObjEntryInput {
        ObjEntryInput::Kv(key.into(), val.into())
    }
    /// Helper for object spreads inside [`expr::obj`].
    pub fn obj_spread(expr: impl Into<SchemaExpr>) -> ObjEntryInput {
        ObjEntryInput::Spread(expr.into())
    }
    /// Construct an object expression (`{ ... }`).
    pub fn obj(entries: Vec<ObjEntryInput>) -> SchemaExpr {
        let mut refs = Vec::new();
        let mut out = Vec::with_capacity(entries.len());
        for entry in entries {
            match entry {
                ObjEntryInput::Kv(key, val) => {
                    refs.extend(val.refs);
                    out.push(IrObjEntry::Kv { key, val: val.ir });
                }
                ObjEntryInput::Spread(e) => {
                    refs.extend(e.refs);
                    out.push(IrObjEntry::Spread(e.ir));
                }
            }
        }
        SchemaExpr::new(IrExpr::Obj(out), refs)
    }
    /// Match arm matching a named/schema type.
    pub fn arm(
        type_target: impl Into<MatchTypeTarget>,
        body_fn: impl FnOnce(&SchemaExpr) -> SchemaExpr + 'static,
        as_name: Option<&str>,
    ) -> MatchArmSpec {
        let tgt = type_target.into();
        let refs = match &tgt {
            MatchTypeTarget::Schema(s) => vec![s.clone()],
            MatchTypeTarget::Named(_) => Vec::new(),
        };
        MatchArmSpec {
            ty: Some(tgt),
            as_name: as_name.map(str::to_string),
            body: Box::new(body_fn),
            refs,
        }
    }
    /// Wildcard fallback arm (`_`).
    pub fn otherwise(
        body_fn: impl FnOnce(&SchemaExpr) -> SchemaExpr + 'static,
        as_name: Option<&str>,
    ) -> MatchArmSpec {
        MatchArmSpec {
            ty: None,
            as_name: as_name.map(str::to_string),
            body: Box::new(body_fn),
            refs: Vec::new(),
        }
    }
    /// Pattern match expression (`match subject { ... }`).
    pub fn match_expr(subject: impl Into<SchemaExpr>, arms: Vec<MatchArmSpec>) -> SchemaExpr {
        let subj = subject.into();
        let mut refs = subj.refs;
        let mut ir_arms = Vec::with_capacity(arms.len());
        for arm in arms {
            refs.extend(arm.refs);
            let mut body_refs = Vec::new();
            let (param, body_ir) = with_binder(arm.as_name.as_deref(), |v| {
                let res = (arm.body)(&SchemaExpr::from_ir(IrExpr::Name(v)));
                body_refs.extend(res.refs);
                res.ir
            });
            refs.extend(body_refs);
            let arm_ty = arm.ty.map(|t| match t {
                MatchTypeTarget::Named(n) => IrType::Named {
                    name: n,
                    args: Vec::new(),
                    preds: Vec::new(),
                    ext: None,
                },
                MatchTypeTarget::Schema(s) => {
                    if let Some(nm) = s.name() {
                        IrType::Named {
                            name: nm.to_string(),
                            args: Vec::new(),
                            preds: Vec::new(),
                            ext: None,
                        }
                    } else {
                        s.ir().clone()
                    }
                }
            });
            ir_arms.push(IrMatchArm {
                v: param,
                ty: arm_ty,
                body: body_ir,
            });
        }
        SchemaExpr::new(
            IrExpr::Match {
                subject: Box::new(subj.ir),
                arms: ir_arms,
            },
            refs,
        )
    }
    /// Function call expression (`fn_expr(args...)`).
    pub fn call(fn_expr: impl Into<SchemaExpr>, args: Vec<SchemaExpr>) -> SchemaExpr {
        let f = fn_expr.into();
        let mut refs = f.refs;
        let mut ir_args = Vec::with_capacity(args.len());
        for a in args {
            refs.extend(a.refs);
            ir_args.push(a.ir);
        }
        SchemaExpr::new(
            IrExpr::Call {
                fun: Box::new(f.ir),
                args: ir_args,
            },
            refs,
        )
    }
    /// Array comprehension (`[head for ... ]`).
    pub fn comp(
        clauses: Vec<CompClauseSpec>,
        head_fn: impl FnOnce(&[SchemaExpr]) -> SchemaExpr,
    ) -> SchemaExpr {
        let mut refs = Vec::new();
        let added = clauses.len();
        struct Guard(usize);
        impl Drop for Guard {
            fn drop(&mut self) {
                BINDER_DEPTH.with(|d| d.set(d.get().saturating_sub(self.0)));
            }
        }
        let _guard = Guard(added);
        let mut syms = Vec::with_capacity(added);
        let mut ir_clauses = Vec::with_capacity(added);
        for cl in clauses {
            refs.extend(cl.iter.refs.clone());
            let v_name = cl.as_name.unwrap_or_else(|| {
                BINDER_DEPTH.with(|d| {
                    let cur = d.get();
                    d.set(cur + 1);
                    format!("_v{cur}")
                })
            });
            let sym = SchemaExpr::from_ir(IrExpr::Name(v_name.clone()));
            let mut filters = Vec::new();
            if let Some(wf) = cl.where_pred {
                let w = wf(&sym);
                refs.extend(w.refs);
                filters.push(w.ir);
            }
            syms.push(sym);
            ir_clauses.push(IrForClause {
                v: v_name,
                iter: cl.iter.ir,
                filters,
            });
        }
        let head = head_fn(&syms);
        refs.extend(head.refs);
        SchemaExpr::new(
            IrExpr::Comp {
                head: Box::new(head.ir),
                clauses: ir_clauses,
            },
            refs,
        )
    }
    /// Map comprehension (`{ k: v for ... }`).
    pub fn map_comp(
        clauses: Vec<CompClauseSpec>,
        key_fn: impl FnOnce(&[SchemaExpr]) -> SchemaExpr,
        val_fn: impl FnOnce(&[SchemaExpr]) -> SchemaExpr,
    ) -> SchemaExpr {
        let mut refs = Vec::new();
        let added = clauses.len();
        struct Guard(usize);
        impl Drop for Guard {
            fn drop(&mut self) {
                BINDER_DEPTH.with(|d| d.set(d.get().saturating_sub(self.0)));
            }
        }
        let _guard = Guard(added);
        let mut syms = Vec::with_capacity(added);
        let mut ir_clauses = Vec::with_capacity(added);
        for cl in clauses {
            refs.extend(cl.iter.refs.clone());
            let v_name = cl.as_name.unwrap_or_else(|| {
                BINDER_DEPTH.with(|d| {
                    let cur = d.get();
                    d.set(cur + 1);
                    format!("_v{cur}")
                })
            });
            let sym = SchemaExpr::from_ir(IrExpr::Name(v_name.clone()));
            let mut filters = Vec::new();
            if let Some(wf) = cl.where_pred {
                let w = wf(&sym);
                refs.extend(w.refs);
                filters.push(w.ir);
            }
            syms.push(sym);
            ir_clauses.push(IrForClause {
                v: v_name,
                iter: cl.iter.ir,
                filters,
            });
        }
        let k = key_fn(&syms);
        let v = val_fn(&syms);
        refs.extend(k.refs);
        refs.extend(v.refs);
        SchemaExpr::new(
            IrExpr::MapComp {
                key: Box::new(k.ir),
                val: Box::new(v.ir),
                clauses: ir_clauses,
            },
            refs,
        )
    }
    /// Wrap a raw [`IrExpr`] into [`SchemaExpr`] (Tier 2 escape hatch).
    pub fn from_ir(ir: IrExpr) -> SchemaExpr {
        SchemaExpr::from_ir(ir)
    }
}

/// Evaluation context symbols and reverse-query builder (`$this`, `$parent`, `$root`, `$key`, `$path`, `$referrers`).
pub mod ctx {
    use super::*;

    /// Current record instance (`$this`).
    pub fn this() -> SchemaExpr {
        SchemaExpr::from_ir(IrExpr::Ctx("$this".into()))
    }
    /// Enclosing container (`$parent`).
    pub fn parent() -> SchemaExpr {
        SchemaExpr::from_ir(IrExpr::Ctx("$parent".into()))
    }
    /// Top-level universe root (`$root`).
    pub fn root() -> SchemaExpr {
        SchemaExpr::from_ir(IrExpr::Ctx("$root".into()))
    }
    /// Enclosing map key (`$key`).
    pub fn key() -> SchemaExpr {
        SchemaExpr::from_ir(IrExpr::Ctx("$key".into()))
    }
    /// Current canonical instance path (`$path`).
    pub fn path() -> SchemaExpr {
        SchemaExpr::from_ir(IrExpr::Ctx("$path".into()))
    }
    /// Inbound reverse-reference query (`$referrers(Type, member)`).
    pub fn referrers(target: impl Into<MatchTypeTarget>, member: impl Into<String>) -> SchemaExpr {
        match target.into() {
            MatchTypeTarget::Named(name) => SchemaExpr::from_ir(IrExpr::Referrers {
                ty: name,
                member: member.into(),
            }),
            MatchTypeTarget::Schema(s) => {
                let name = schema_ref_name(&s);
                SchemaExpr::new(
                    IrExpr::Referrers {
                        ty: name,
                        member: member.into(),
                    },
                    vec![s],
                )
            }
        }
    }
}

/// Standard library symbolic helpers (`std.*`).
pub mod std_fn {
    use super::*;

    /// Integer conversions and constraint helpers (`std.int.*`).
    pub mod int {
        use super::*;
        /// `std.int.of(x)`
        pub fn of(x: impl Into<SchemaExpr>) -> SchemaExpr {
            std_call("int", "of", vec![x.into()])
        }
        /// `std.int.at_least(n)`
        pub fn at_least(n: impl Into<BigInt>) -> SchemaExpr {
            std_call("int", "at_least", vec![expr::int(n)])
        }
        /// `std.int.at_most(n)`
        pub fn at_most(n: impl Into<BigInt>) -> SchemaExpr {
            std_call("int", "at_most", vec![expr::int(n)])
        }
    }

    /// Floating-point conversions (`std.float.*`).
    pub mod float {
        use super::*;
        /// `std.float.of(x)`
        pub fn of(x: impl Into<SchemaExpr>) -> SchemaExpr {
            std_call("float", "of", vec![x.into()])
        }
    }

    /// String helpers (`std.string.*`).
    pub mod string {
        use super::*;
        /// `std.string.length(s)`
        pub fn length(s: impl Into<SchemaExpr>) -> SchemaExpr {
            std_call("string", "length", vec![s.into()])
        }
        /// `std.string.of(x)`
        pub fn of(x: impl Into<SchemaExpr>) -> SchemaExpr {
            std_call("string", "of", vec![x.into()])
        }
        /// `std.string.join(arr, sep)`
        pub fn join(arr: impl Into<SchemaExpr>, sep: impl Into<SchemaExpr>) -> SchemaExpr {
            std_call("string", "join", vec![arr.into(), sep.into()])
        }
        /// `std.string.starts_with(s, prefix)`
        pub fn starts_with(s: impl Into<SchemaExpr>, prefix: impl Into<SchemaExpr>) -> SchemaExpr {
            std_call("string", "starts_with", vec![s.into(), prefix.into()])
        }
        /// `std.string.ends_with(s, suffix)`
        pub fn ends_with(s: impl Into<SchemaExpr>, suffix: impl Into<SchemaExpr>) -> SchemaExpr {
            std_call("string", "ends_with", vec![s.into(), suffix.into()])
        }
        /// `std.string.contains(s, sub)`
        pub fn contains(s: impl Into<SchemaExpr>, sub: impl Into<SchemaExpr>) -> SchemaExpr {
            std_call("string", "contains", vec![s.into(), sub.into()])
        }
        /// `std.string.split(s, sep)`
        pub fn split(s: impl Into<SchemaExpr>, sep: impl Into<SchemaExpr>) -> SchemaExpr {
            std_call("string", "split", vec![s.into(), sep.into()])
        }
    }

    /// Array helpers (`std.array.*`).
    pub mod array {
        use super::*;
        /// `std.array.count(arr)`
        pub fn count(arr: impl Into<SchemaExpr>) -> SchemaExpr {
            std_call("array", "count", vec![arr.into()])
        }
        /// `std.array.all(arr, pred)`
        pub fn all(
            arr: impl Into<SchemaExpr>,
            pred: impl FnOnce(&SchemaExpr) -> SchemaExpr,
            as_name: Option<&str>,
        ) -> SchemaExpr {
            std_call("array", "all", vec![arr.into(), lambda1(pred, as_name)])
        }
        /// `std.array.any(arr, pred)`
        pub fn any(
            arr: impl Into<SchemaExpr>,
            pred: impl FnOnce(&SchemaExpr) -> SchemaExpr,
            as_name: Option<&str>,
        ) -> SchemaExpr {
            std_call("array", "any", vec![arr.into(), lambda1(pred, as_name)])
        }
        /// `std.array.filter(arr, pred)`
        pub fn filter(
            arr: impl Into<SchemaExpr>,
            pred: impl FnOnce(&SchemaExpr) -> SchemaExpr,
            as_name: Option<&str>,
        ) -> SchemaExpr {
            std_call("array", "filter", vec![arr.into(), lambda1(pred, as_name)])
        }
        /// `std.array.all_distinct(arr)`
        pub fn all_distinct(arr: impl Into<SchemaExpr>) -> SchemaExpr {
            std_call("array", "all_distinct", vec![arr.into()])
        }
        /// `std.array.sum(arr)`
        pub fn sum(arr: impl Into<SchemaExpr>) -> SchemaExpr {
            std_call("array", "sum", vec![arr.into()])
        }
        /// `std.array.fold(arr, init, step)`
        pub fn fold(
            arr: impl Into<SchemaExpr>,
            init: impl Into<SchemaExpr>,
            step: impl FnOnce(&SchemaExpr, &SchemaExpr) -> SchemaExpr,
        ) -> SchemaExpr {
            std_call(
                "array",
                "fold",
                vec![arr.into(), init.into(), lambda2(step)],
            )
        }
        /// `std.array.sort(arr)`
        pub fn sort(arr: impl Into<SchemaExpr>) -> SchemaExpr {
            std_call("array", "sort", vec![arr.into()])
        }
        /// `std.array.sort_by(arr, key_fn)`
        pub fn sort_by(
            arr: impl Into<SchemaExpr>,
            key_fn: impl FnOnce(&SchemaExpr) -> SchemaExpr,
            as_name: Option<&str>,
        ) -> SchemaExpr {
            std_call(
                "array",
                "sort_by",
                vec![arr.into(), lambda1(key_fn, as_name)],
            )
        }
        /// `std.array.unique(arr)`
        pub fn unique(arr: impl Into<SchemaExpr>) -> SchemaExpr {
            std_call("array", "unique", vec![arr.into()])
        }
        /// `std.array.reverse(arr)`
        pub fn reverse(arr: impl Into<SchemaExpr>) -> SchemaExpr {
            std_call("array", "reverse", vec![arr.into()])
        }
    }

    /// Map helpers (`std.map.*`).
    pub mod map {
        use super::*;
        /// `std.map.keys(m)`
        pub fn keys(m: impl Into<SchemaExpr>) -> SchemaExpr {
            std_call("map", "keys", vec![m.into()])
        }
        /// `std.map.values(m)`
        pub fn values(m: impl Into<SchemaExpr>) -> SchemaExpr {
            std_call("map", "values", vec![m.into()])
        }
        /// `std.map.entries(m)`
        pub fn entries(m: impl Into<SchemaExpr>) -> SchemaExpr {
            std_call("map", "entries", vec![m.into()])
        }
    }

    /// Math helpers (`std.math.*`).
    pub mod math {
        use super::*;
        /// `std.math.abs(x)`
        pub fn abs(x: impl Into<SchemaExpr>) -> SchemaExpr {
            std_call("math", "abs", vec![x.into()])
        }
        /// `std.math.min(a, b)`
        pub fn min(a: impl Into<SchemaExpr>, b: impl Into<SchemaExpr>) -> SchemaExpr {
            std_call("math", "min", vec![a.into(), b.into()])
        }
        /// `std.math.max(a, b)`
        pub fn max(a: impl Into<SchemaExpr>, b: impl Into<SchemaExpr>) -> SchemaExpr {
            std_call("math", "max", vec![a.into(), b.into()])
        }
        /// `std.math.clog2(n)`
        pub fn clog2(n: impl Into<SchemaExpr>) -> SchemaExpr {
            std_call("math", "clog2", vec![n.into()])
        }
        /// `std.math.floor(x)`
        pub fn floor(x: impl Into<SchemaExpr>) -> SchemaExpr {
            std_call("math", "floor", vec![x.into()])
        }
        /// `std.math.ceil(x)`
        pub fn ceil(x: impl Into<SchemaExpr>) -> SchemaExpr {
            std_call("math", "ceil", vec![x.into()])
        }
        /// `std.math.round(x)`
        pub fn round(x: impl Into<SchemaExpr>) -> SchemaExpr {
            std_call("math", "round", vec![x.into()])
        }
    }

    /// Object helpers (`std.object.*`).
    pub mod object {
        use super::*;
        /// `std.object.merge(a, b)`
        pub fn merge(a: impl Into<SchemaExpr>, b: impl Into<SchemaExpr>) -> SchemaExpr {
            std_call("object", "merge", vec![a.into(), b.into()])
        }
    }

    /// Reference helpers (`std.ref.*`).
    pub mod ref_fn {
        use super::*;
        /// `std.ref.path(r)`
        pub fn path(r: impl Into<SchemaExpr>) -> SchemaExpr {
            std_call("ref", "path", vec![r.into()])
        }
    }
}

// ---------------- Diagnostics, Assert, When ----------------

/// Scope map passed to record rule and diagnostic message closures.
#[derive(Clone, Default)]
pub struct FieldScope {
    fields: BTreeMap<String, SchemaExpr>,
}

impl FieldScope {
    /// Retrieve a symbolic [`SchemaExpr`] for `name`.
    pub fn field(&self, name: &str) -> SchemaExpr {
        self.fields
            .get(name)
            .cloned()
            .unwrap_or_else(|| SchemaExpr::from_ir(IrExpr::Name(name.to_string())))
    }
}

/// Diagnostic template parameter declaration.
#[derive(Clone)]
pub struct DiagnosticParamSpec {
    /// Parameter name.
    pub name: String,
    /// Parameter type schema.
    pub ty: SchemaType,
}

impl DiagnosticParamSpec {
    /// Construct a diagnostic parameter descriptor.
    pub fn new(name: impl Into<String>, ty: &SchemaType) -> Self {
        Self {
            name: name.into(),
            ty: ty.clone(),
        }
    }
}

/// Inner representation of a named reusable diagnostic template.
#[derive(Clone)]
pub struct DiagnosticDef {
    pub(crate) inner: Rc<DiagnosticDefInner>,
}

pub(crate) struct DiagnosticDefInner {
    pub(crate) diag_name: String,
    pub(crate) params: Vec<DiagnosticParamSpec>,
    pub(crate) severity: IrSeverity,
    pub(crate) template: Vec<IrTemplatePart>,
    pub(crate) refs: Vec<SchemaType>,
}

impl DiagnosticDef {
    /// Instantiate this diagnostic template with concrete argument expressions.
    pub fn call(&self, args: Vec<SchemaExpr>) -> AssertTail {
        AssertTail::Diag {
            def: self.clone(),
            args,
        }
    }
}

/// Define a reusable parameterized diagnostic declaration.
pub fn diagnostic(
    name: impl Into<String>,
    params: Vec<DiagnosticParamSpec>,
    severity: IrSeverity,
    message: impl FnOnce(&FieldScope) -> SchemaExpr,
) -> DiagnosticDef {
    let mut fields = BTreeMap::new();
    let mut refs = Vec::with_capacity(params.len());
    for p in &params {
        fields.insert(
            p.name.clone(),
            SchemaExpr::from_ir(IrExpr::Name(p.name.clone())),
        );
        refs.push(p.ty.clone());
    }
    let scope = FieldScope { fields };
    let msg_expr = message(&scope);
    let template = match msg_expr.ir {
        IrExpr::Template(parts) => parts,
        other => vec![IrTemplatePart::Expr(other)],
    };
    DiagnosticDef {
        inner: Rc::new(DiagnosticDefInner {
            diag_name: name.into(),
            params,
            severity,
            template,
            refs,
        }),
    }
}

/// Optional `else` tail attached to an [`AssertSpec`].
#[derive(Clone)]
pub enum AssertTail {
    /// Inline message text (`else "message"` or `else warn "message"`).
    Text {
        /// Diagnostic severity.
        severity: IrSeverity,
        /// Message text.
        message: String,
    },
    /// Inline interpolated template expression (`else warn tpl!(...)`).
    Template {
        /// Diagnostic severity.
        severity: IrSeverity,
        /// Template expression.
        message: SchemaExpr,
    },
    /// Reference to a declared [`DiagnosticDef`].
    Diag {
        /// Target diagnostic declaration.
        def: DiagnosticDef,
        /// Argument expressions matching `def.params`.
        args: Vec<SchemaExpr>,
    },
}

impl AssertTail {
    /// Construct an inline error message tail.
    pub fn message(msg: impl Into<String>) -> Self {
        Self::Text {
            severity: IrSeverity::Error,
            message: msg.into(),
        }
    }
    /// Construct an inline message tail with explicit severity.
    pub fn message_with(severity: IrSeverity, msg: impl Into<String>) -> Self {
        Self::Text {
            severity,
            message: msg.into(),
        }
    }
    /// Construct a template message tail with explicit severity.
    pub fn template_with(severity: IrSeverity, msg: SchemaExpr) -> Self {
        Self::Template {
            severity,
            message: msg,
        }
    }
}

/// Record-level assertion constraint descriptor.
#[derive(Clone)]
pub struct AssertSpec {
    /// Assertion identifier (`#name`).
    pub name: String,
    /// Boolean predicate condition.
    pub cond: SchemaExpr,
    /// Optional lowered IR `else` tail.
    pub tail: Option<IrElseTail>,
    /// Referenced parameterized diagnostic definition if any.
    pub diag_def: Option<DiagnosticDef>,
    /// Collected schema handles referenced inside condition/tail.
    pub refs: Vec<SchemaType>,
}

/// Conditional guarded constraint block (`when cond { ... }`).
#[derive(Clone)]
pub struct WhenSpec {
    /// Guard predicate.
    pub cond: SchemaExpr,
    /// Body assertions and nested `when` blocks.
    pub body: Vec<RuleItem>,
    /// Collected schema handles referenced inside condition/body.
    pub refs: Vec<SchemaType>,
}

/// Member rule inside a [`WhenSpec`] block.
#[derive(Clone)]
pub enum RuleItem {
    /// Assertion item.
    Assert(AssertSpec),
    /// Nested `when` block.
    When(WhenSpec),
}

impl From<AssertSpec> for RuleItem {
    fn from(a: AssertSpec) -> Self {
        Self::Assert(a)
    }
}
impl From<WhenSpec> for RuleItem {
    fn from(w: WhenSpec) -> Self {
        Self::When(w)
    }
}

/// Build an assertion descriptor.
pub fn assert_rule(
    name: impl Into<String>,
    cond: impl Into<SchemaExpr>,
    tail_spec: Option<AssertTail>,
) -> AssertSpec {
    let cond_expr = cond.into();
    let mut refs = cond_expr.refs.clone();
    let mut diag_def = None;
    let tail = match tail_spec {
        None => None,
        Some(AssertTail::Text { severity, message }) => Some(IrElseTail::Inline {
            severity,
            template: vec![IrTemplatePart::Text(message)],
        }),
        Some(AssertTail::Template { severity, message }) => {
            refs.extend(message.refs);
            let template = match message.ir {
                IrExpr::Template(parts) => parts,
                other => vec![IrTemplatePart::Expr(other)],
            };
            Some(IrElseTail::Inline { severity, template })
        }
        Some(AssertTail::Diag { def, args }) => {
            refs.extend(def.inner.refs.clone());
            for a in &args {
                refs.extend(a.refs.clone());
            }
            let ir_args = args.into_iter().map(|a| a.ir).collect();
            let tail = IrElseTail::Ref {
                name: def.inner.diag_name.clone(),
                args: ir_args,
            };
            diag_def = Some(def);
            Some(tail)
        }
    };
    AssertSpec {
        name: name.into(),
        cond: cond_expr,
        tail,
        diag_def,
        refs,
    }
}

/// Build a guarded `when` constraint block.
pub fn when_rule<I>(cond: impl Into<SchemaExpr>, body: I) -> WhenSpec
where
    I: IntoIterator,
    I::Item: Into<RuleItem>,
{
    let cond_expr = cond.into();
    let mut refs = cond_expr.refs.clone();
    let mut items = Vec::new();
    for item in body {
        let ri = item.into();
        match &ri {
            RuleItem::Assert(a) => refs.extend(a.refs.clone()),
            RuleItem::When(w) => refs.extend(w.refs.clone()),
        }
        items.push(ri);
    }
    WhenSpec {
        cond: cond_expr,
        body: items,
        refs,
    }
}

// ---------------- Record rules & Type.* option structs ----------------

/// Derived member computation specification (`Type::record_with_rules`).
#[derive(Clone)]
pub enum DerivedSpec {
    /// Typed derived slot `[Type, expr]`.
    Typed(SchemaType, SchemaExpr),
    /// Inferred derived slot (`expr`).
    Untyped(SchemaExpr),
}

impl From<(SchemaType, SchemaExpr)> for DerivedSpec {
    fn from((ty, expr): (SchemaType, SchemaExpr)) -> Self {
        Self::Typed(ty, expr)
    }
}
impl From<(&SchemaType, SchemaExpr)> for DerivedSpec {
    fn from((ty, expr): (&SchemaType, SchemaExpr)) -> Self {
        Self::Typed(ty.clone(), expr)
    }
}
impl From<SchemaExpr> for DerivedSpec {
    fn from(expr: SchemaExpr) -> Self {
        Self::Untyped(expr)
    }
}

/// Record rule configuration returned by the rule-builder callback in [`Type::object_with`].
#[derive(Clone, Default)]
pub struct ObjectRules {
    /// Derived members keyed by member name.
    pub derived: IndexMap<String, DerivedSpec>,
    /// Hidden members keyed by member name.
    pub hidden: IndexMap<String, DerivedSpec>,
    /// Record-level assertions.
    pub asserts: Vec<AssertSpec>,
    /// Conditional `when` constraint groups.
    pub when: Vec<WhenSpec>,
}

type RulesBuilderFn = Rc<dyn Fn(&FieldScope) -> ObjectRules>;

#[derive(Clone)]
pub(crate) enum DefaultRaw {
    Literal(CoreValue),
    Expr(SchemaExpr),
}

impl From<SchemaExpr> for DefaultRaw {
    fn from(e: SchemaExpr) -> Self {
        Self::Expr(e)
    }
}
impl From<&SchemaExpr> for DefaultRaw {
    fn from(e: &SchemaExpr) -> Self {
        Self::Expr(e.clone())
    }
}
impl From<IrExpr> for DefaultRaw {
    fn from(e: IrExpr) -> Self {
        Self::Expr(SchemaExpr::from_ir(e))
    }
}
impl From<CoreValue> for DefaultRaw {
    fn from(v: CoreValue) -> Self {
        Self::Literal(v)
    }
}
impl From<&str> for DefaultRaw {
    fn from(v: &str) -> Self {
        Self::Literal(CoreValue::Str(v.to_string()))
    }
}
impl From<String> for DefaultRaw {
    fn from(v: String) -> Self {
        Self::Literal(CoreValue::Str(v))
    }
}
impl From<bool> for DefaultRaw {
    fn from(v: bool) -> Self {
        Self::Literal(CoreValue::Bool(v))
    }
}
impl From<i32> for DefaultRaw {
    fn from(v: i32) -> Self {
        Self::Literal(CoreValue::Int(BigInt::from(v)))
    }
}
impl From<i64> for DefaultRaw {
    fn from(v: i64) -> Self {
        Self::Literal(CoreValue::Int(BigInt::from(v)))
    }
}
impl From<BigInt> for DefaultRaw {
    fn from(v: BigInt) -> Self {
        Self::Literal(CoreValue::Int(v))
    }
}
impl From<f64> for DefaultRaw {
    fn from(v: f64) -> Self {
        Self::Literal(CoreValue::Float(if v == 0.0 { 0.0 } else { v }))
    }
}

/// Scalar literal input accepted by [`Type::literal`] and [`Type::enum_values`].
#[derive(Debug, Clone)]
pub enum ScalarLiteral {
    /// Null literal.
    Null,
    /// Boolean literal.
    Bool(bool),
    /// String literal.
    Str(String),
    /// Integer literal.
    Int(BigInt),
    /// Float literal.
    Float(f64),
}

impl From<&str> for ScalarLiteral {
    fn from(v: &str) -> Self {
        Self::Str(v.to_string())
    }
}
impl From<String> for ScalarLiteral {
    fn from(v: String) -> Self {
        Self::Str(v)
    }
}
impl From<bool> for ScalarLiteral {
    fn from(v: bool) -> Self {
        Self::Bool(v)
    }
}
impl From<i64> for ScalarLiteral {
    fn from(v: i64) -> Self {
        Self::Int(BigInt::from(v))
    }
}
impl From<BigInt> for ScalarLiteral {
    fn from(v: BigInt) -> Self {
        Self::Int(v)
    }
}
impl From<f64> for ScalarLiteral {
    fn from(v: f64) -> Self {
        Self::Float(v)
    }
}

impl ScalarLiteral {
    fn to_ir_scalar(&self) -> IrScalar {
        match self {
            Self::Null => IrScalar::Null,
            Self::Bool(b) => IrScalar::Bool(*b),
            Self::Str(s) => IrScalar::Str(s.clone()),
            Self::Int(i) => IrScalar::Int(i.to_string()),
            Self::Float(f) => IrScalar::Float(canonical_float(*f).expect("finite float literal")),
        }
    }
}

/// Base metadata options accepted across `Type::*` builders.
#[derive(Debug, Clone, Default)]
pub struct BaseOptions {
    /// Optional declared type name emitted as `type Name = ...`.
    pub name: Option<String>,
    /// Optional documentation description attached as `@doc(...)`.
    pub description: Option<String>,
    /// Whether `@deprecated` is attached.
    pub deprecated: bool,
}

/// Options for [`Type::string`].
#[derive(Debug, Clone, Default)]
pub struct StringOptions {
    /// Optional declared type name.
    pub name: Option<String>,
    /// Optional `@doc(...)` text.
    pub description: Option<String>,
    /// Whether `@deprecated` is attached.
    pub deprecated: bool,
    /// Optional regex pattern string.
    pub pattern: Option<String>,
    /// Optional minimum UTF-8 character length (`std.string.length`).
    pub min_length: Option<usize>,
    /// Optional maximum UTF-8 character length (`std.string.length`).
    pub max_length: Option<usize>,
}

/// Options for [`Type::integer`] and [`Type::bigint`].
#[derive(Debug, Clone, Default)]
pub struct IntOptions {
    /// Optional declared type name.
    pub name: Option<String>,
    /// Optional `@doc(...)` text.
    pub description: Option<String>,
    /// Whether `@deprecated` is attached.
    pub deprecated: bool,
    /// Inclusive lower bound.
    pub minimum: Option<BigInt>,
    /// Inclusive upper bound.
    pub maximum: Option<BigInt>,
    /// Exclusive upper bound (`..<`).
    pub exclusive_maximum: Option<BigInt>,
}

/// Options for [`Type::uint`].
#[derive(Debug, Clone, Default)]
pub struct UintOptions {
    /// Optional declared type name.
    pub name: Option<String>,
    /// Optional `@doc(...)` text.
    pub description: Option<String>,
    /// Whether `@deprecated` is attached.
    pub deprecated: bool,
    /// Unsigned integer bit-width (`0 .. (2^bits - 1)`).
    pub bits: Option<u32>,
    /// Inclusive upper bound.
    pub maximum: Option<BigInt>,
    /// Exclusive upper bound (`..<`).
    pub exclusive_maximum: Option<BigInt>,
}

/// Options for [`Type::number`].
#[derive(Debug, Clone, Default)]
pub struct NumberOptions {
    /// Optional declared type name.
    pub name: Option<String>,
    /// Optional `@doc(...)` text.
    pub description: Option<String>,
    /// Whether `@deprecated` is attached.
    pub deprecated: bool,
    /// Inclusive lower bound.
    pub minimum: Option<f64>,
    /// Inclusive upper bound.
    pub maximum: Option<f64>,
    /// Exclusive upper bound (`..<`).
    pub exclusive_maximum: Option<f64>,
}

/// Options for [`Type::array`].
#[derive(Debug, Clone, Default)]
pub struct ArrayOptions {
    /// Optional declared type name.
    pub name: Option<String>,
    /// Optional `@doc(...)` text.
    pub description: Option<String>,
    /// Whether `@deprecated` is attached.
    pub deprecated: bool,
    /// Inclusive minimum element count.
    pub min_items: Option<usize>,
    /// Inclusive maximum element count.
    pub max_items: Option<usize>,
    /// Exclusive maximum element count.
    pub exclusive_max_items: Option<usize>,
}

/// Options for [`Type::object`] and [`Type::object_with`].
#[derive(Debug, Clone, Default)]
pub struct ObjectOptions {
    /// Optional declared type name.
    pub name: Option<String>,
    /// Optional `@doc(...)` text.
    pub description: Option<String>,
    /// Whether `@deprecated` is attached.
    pub deprecated: bool,
    /// Whether unspecified fields are permitted (`...`).
    pub additional_properties: bool,
}

/// Immutable shared schema descriptor handle created via [`Type`].
#[derive(Clone)]
pub struct SchemaType {
    pub(crate) inner: Rc<SchemaInner>,
}

impl fmt::Debug for SchemaType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SchemaType")
            .field("kind", &self.inner.kind)
            .field("name", &self.inner.name)
            .finish()
    }
}

pub(crate) struct SchemaInner {
    pub(crate) kind: HostKindTag,
    pub(crate) ir: IrType,
    pub(crate) annotations: Vec<IrAnnotation>,
    pub(crate) name: Option<String>,
    pub(crate) description: Option<String>,
    pub(crate) deprecated: bool,
    pub(crate) optional: bool,
    pub(crate) has_default: bool,
    pub(crate) default_raw: Option<DefaultRaw>,
    pub(crate) bigint: bool,
    pub(crate) int_bounded: bool,
    pub(crate) uint_flag: bool,
    pub(crate) float_flag: bool,
    pub(crate) nullable_inner: Option<SchemaType>,
    pub(crate) elem_schema: Option<SchemaType>,
    pub(crate) key_schema: Option<SchemaType>,
    pub(crate) val_schema: Option<SchemaType>,
    pub(crate) prop_schemas: IndexMap<String, SchemaType>,
    pub(crate) derived_types: IndexMap<String, SchemaType>,
    pub(crate) arms: Vec<SchemaType>,
    pub(crate) ref_target: Option<SchemaType>,
    pub(crate) ref_target_name: Option<String>,
    pub(crate) inner_schema: Option<SchemaType>,
    pub(crate) additional_properties: bool,
    pub(crate) rules_builder: Option<RulesBuilderFn>,
    pub(crate) diag_refs: Vec<DiagnosticDef>,
}

impl SchemaType {
    pub(crate) fn ptr_id(&self) -> usize {
        Rc::as_ptr(&self.inner) as usize
    }
    /// Borrow the underlying [`IrType`].
    pub fn ir(&self) -> &IrType {
        &self.inner.ir
    }
    /// Optional declared type name.
    pub fn name(&self) -> Option<&str> {
        self.inner.name.as_deref()
    }
    /// Structural host kind tag.
    pub fn kind(&self) -> HostKindTag {
        self.inner.kind
    }
}

fn make_annotations(description: Option<&str>, deprecated: bool) -> Vec<IrAnnotation> {
    let mut out = Vec::new();
    if let Some(desc) = description {
        out.push(IrAnnotation {
            name: "doc".into(),
            args: vec![IrExpr::Lit(IrScalar::Str(desc.to_string()))],
            origin: None,
        });
    }
    if deprecated {
        out.push(IrAnnotation {
            name: "deprecated".into(),
            args: Vec::new(),
            origin: None,
        });
    }
    out
}

fn is_float_based(schema: &SchemaType) -> bool {
    if schema.inner.float_flag {
        return true;
    }
    if let Some(inner) = &schema.inner.inner_schema {
        return is_float_based(inner);
    }
    match &schema.inner.ir {
        IrType::Prim(n) => n == "float",
        IrType::Range { lo, .. } => matches!(lo, IrBound::Float(_)),
        _ => false,
    }
}

fn is_int_based(schema: &SchemaType) -> bool {
    if schema.inner.bigint || schema.inner.int_bounded || schema.inner.uint_flag {
        return true;
    }
    if let Some(inner) = &schema.inner.inner_schema {
        return is_int_based(inner);
    }
    match &schema.inner.ir {
        IrType::Prim(n) => n == "int" || n == "uint",
        IrType::Range { lo, .. } => matches!(lo, IrBound::Int(_)),
        _ => false,
    }
}

fn schema_ref_name(s: &SchemaType) -> String {
    if let Some(n) = s.name() {
        return n.to_string();
    }
    if let IrType::Named { name, .. } = s.ir() {
        return name.clone();
    }
    panic!("target schema must carry a type name")
}

fn str_len_pred(op: &str, bound: usize) -> IrExpr {
    let param = "_v0";
    IrExpr::Lambda {
        params: vec![param.into()],
        body: Box::new(IrExpr::Bin {
            op: op.into(),
            l: Box::new(IrExpr::Call {
                fun: Box::new(std_member("string", "length")),
                args: vec![IrExpr::Name(param.into())],
            }),
            r: Box::new(IrExpr::Lit(IrScalar::Int(bound.to_string()))),
        }),
    }
}

fn float_pred(op: &str, limit: f64) -> IrExpr {
    let param = "_v0";
    IrExpr::Lambda {
        params: vec![param.into()],
        body: Box::new(IrExpr::Bin {
            op: op.into(),
            l: Box::new(IrExpr::Name(param.into())),
            r: Box::new(IrExpr::Lit(IrScalar::Float(
                canonical_float(limit).expect("finite float bound"),
            ))),
        }),
    }
}

fn props_to_ir_members(props: &IndexMap<String, SchemaType>) -> Vec<IrMember> {
    let mut members = Vec::with_capacity(props.len());
    for (name, s) in props {
        let anns = s.inner.annotations.clone();
        if s.inner.optional {
            let inner = s.inner.inner_schema.as_ref().expect("optional inner");
            let ty = if let Some(nm) = inner.name() {
                IrType::Named {
                    name: nm.to_string(),
                    args: Vec::new(),
                    preds: Vec::new(),
                    ext: None,
                }
            } else {
                inner.ir().clone()
            };
            members.push(IrMember {
                body: IrMemberBody::Optional {
                    name: name.clone(),
                    ty,
                },
                annotations: anns,
                origin: None,
            });
        } else if s.inner.has_default {
            let inner = s.inner.inner_schema.as_ref().expect("default inner");
            let ty = if let Some(nm) = inner.name() {
                IrType::Named {
                    name: nm.to_string(),
                    args: Vec::new(),
                    preds: Vec::new(),
                    ext: None,
                }
            } else {
                inner.ir().clone()
            };
            let dflt_expr = match s.inner.default_raw.as_ref().expect("default raw") {
                DefaultRaw::Expr(e) => e.ir.clone(),
                DefaultRaw::Literal(cv) => {
                    if let CoreValue::Int(b) = cv {
                        if is_float_based(inner) {
                            let f = b.to_string().parse::<f64>().unwrap_or(0.0);
                            IrExpr::Lit(IrScalar::Float(
                                canonical_float(f).expect("finite float default"),
                            ))
                        } else {
                            lift_core_value_to_ir(cv)
                        }
                    } else {
                        lift_core_value_to_ir(cv)
                    }
                }
            };
            members.push(IrMember {
                body: IrMemberBody::Defaulted {
                    name: name.clone(),
                    ty,
                    expr: dflt_expr,
                },
                annotations: anns,
                origin: None,
            });
        } else {
            let ty = if let Some(nm) = s.name() {
                IrType::Named {
                    name: nm.to_string(),
                    args: Vec::new(),
                    preds: Vec::new(),
                    ext: None,
                }
            } else {
                s.ir().clone()
            };
            members.push(IrMember {
                body: IrMemberBody::Required {
                    name: name.clone(),
                    ty,
                },
                annotations: anns,
                origin: None,
            });
        }
    }
    members
}

fn member_list_from_rules(
    rules: &ObjectRules,
) -> (
    Vec<IrMember>,
    IndexMap<String, SchemaType>,
    Vec<DiagnosticDef>,
) {
    let mut members = Vec::new();
    let mut derived_types = IndexMap::new();
    let mut diag_refs = Vec::new();

    for (name, spec) in &rules.derived {
        match spec {
            DerivedSpec::Typed(ty_schema, ex) => {
                derived_types.insert(name.clone(), ty_schema.clone());
                let ty = if let Some(nm) = ty_schema.name() {
                    IrType::Named {
                        name: nm.to_string(),
                        args: Vec::new(),
                        preds: Vec::new(),
                        ext: None,
                    }
                } else {
                    ty_schema.ir().clone()
                };
                members.push(IrMember {
                    body: IrMemberBody::Derived {
                        name: name.clone(),
                        ty: Some(ty),
                        expr: ex.ir.clone(),
                    },
                    annotations: ty_schema.inner.annotations.clone(),
                    origin: None,
                });
            }
            DerivedSpec::Untyped(ex) => {
                members.push(IrMember {
                    body: IrMemberBody::Derived {
                        name: name.clone(),
                        ty: None,
                        expr: ex.ir.clone(),
                    },
                    annotations: Vec::new(),
                    origin: None,
                });
            }
        }
    }
    for (name, spec) in &rules.hidden {
        match spec {
            DerivedSpec::Typed(ty_schema, ex) => {
                let ty = if let Some(nm) = ty_schema.name() {
                    IrType::Named {
                        name: nm.to_string(),
                        args: Vec::new(),
                        preds: Vec::new(),
                        ext: None,
                    }
                } else {
                    ty_schema.ir().clone()
                };
                members.push(IrMember {
                    body: IrMemberBody::Hidden {
                        name: name.clone(),
                        ty: Some(ty),
                        expr: ex.ir.clone(),
                    },
                    annotations: Vec::new(),
                    origin: None,
                });
            }
            DerivedSpec::Untyped(ex) => {
                members.push(IrMember {
                    body: IrMemberBody::Hidden {
                        name: name.clone(),
                        ty: None,
                        expr: ex.ir.clone(),
                    },
                    annotations: Vec::new(),
                    origin: None,
                });
            }
        }
    }
    for a in &rules.asserts {
        if let Some(d) = &a.diag_def {
            diag_refs.push(d.clone());
        }
        members.push(IrMember {
            body: IrMemberBody::Assert {
                name: a.name.clone(),
                cond: a.cond.ir.clone(),
                tail: a.tail.clone(),
            },
            annotations: Vec::new(),
            origin: None,
        });
    }
    fn convert_when(w: &WhenSpec, diag_refs: &mut Vec<DiagnosticDef>) -> IrMember {
        let body = w
            .body
            .iter()
            .map(|b| match b {
                RuleItem::When(nw) => convert_when(nw, diag_refs),
                RuleItem::Assert(a) => {
                    if let Some(d) = &a.diag_def {
                        diag_refs.push(d.clone());
                    }
                    IrMember {
                        body: IrMemberBody::Assert {
                            name: a.name.clone(),
                            cond: a.cond.ir.clone(),
                            tail: a.tail.clone(),
                        },
                        annotations: Vec::new(),
                        origin: None,
                    }
                }
            })
            .collect();
        IrMember {
            body: IrMemberBody::When {
                cond: w.cond.ir.clone(),
                body,
            },
            annotations: Vec::new(),
            origin: None,
        }
    }
    for w in &rules.when {
        members.push(convert_when(w, &mut diag_refs));
    }
    (members, derived_types, diag_refs)
}

/// Programmatic Decl schema descriptor constructors (`Type::*`).
pub struct Type;

impl Type {
    fn make(
        kind: HostKindTag,
        ir: IrType,
        name: Option<String>,
        description: Option<String>,
        deprecated: bool,
        init: impl FnOnce(&mut SchemaInner),
    ) -> SchemaType {
        let annotations = make_annotations(description.as_deref(), deprecated);
        let mut inner = SchemaInner {
            kind,
            ir,
            annotations,
            name,
            description,
            deprecated,
            optional: false,
            has_default: false,
            default_raw: None,
            bigint: false,
            int_bounded: false,
            uint_flag: false,
            float_flag: false,
            nullable_inner: None,
            elem_schema: None,
            key_schema: None,
            val_schema: None,
            prop_schemas: IndexMap::new(),
            derived_types: IndexMap::new(),
            arms: Vec::new(),
            ref_target: None,
            ref_target_name: None,
            inner_schema: None,
            additional_properties: false,
            rules_builder: None,
            diag_refs: Vec::new(),
        };
        init(&mut inner);
        SchemaType {
            inner: Rc::new(inner),
        }
    }

    /// String type, optionally constrained by regex pattern and/or UTF-8 length bounds.
    pub fn string(opts: StringOptions) -> SchemaType {
        let mut preds = Vec::new();
        if let Some(min_l) = opts.min_length {
            preds.push(str_len_pred(">=", min_l));
        }
        if let Some(max_l) = opts.max_length {
            preds.push(str_len_pred("<=", max_l));
        }
        let kind = if opts.pattern.is_some() && preds.is_empty() {
            HostKindTag::Pattern
        } else {
            HostKindTag::String
        };
        let ir = match (&opts.pattern, preds.is_empty()) {
            (Some(pat), false) => IrType::Isect(vec![
                IrType::Pattern(pat.clone()),
                IrType::Named {
                    name: "string".into(),
                    args: Vec::new(),
                    preds,
                    ext: None,
                },
            ]),
            (Some(pat), true) => IrType::Pattern(pat.clone()),
            (None, false) => IrType::Named {
                name: "string".into(),
                args: Vec::new(),
                preds,
                ext: None,
            },
            (None, true) => IrType::Prim("string".into()),
        };
        Self::make(
            kind,
            ir,
            opts.name,
            opts.description,
            opts.deprecated,
            |_| {},
        )
    }

    /// Integer type with optional lower/upper range bounds.
    pub fn integer(opts: IntOptions) -> SchemaType {
        let lo = opts.minimum.as_ref();
        let excl = opts.exclusive_maximum.is_some();
        let hi_val = opts.exclusive_maximum.as_ref().or(opts.maximum.as_ref());
        let both = lo.is_some() && hi_val.is_some();
        let ir = if let (Some(l), Some(h)) = (lo, hi_val) {
            IrType::Range {
                lo: IrBound::Int(l.to_string()),
                hi: IrBound::Int(h.to_string()),
                excl,
            }
        } else if lo.is_some() || hi_val.is_some() {
            let mut preds = Vec::new();
            if let Some(l) = lo {
                preds.push(std_fn::int::at_least(l.clone()).ir);
            }
            if let Some(h) = hi_val {
                let adj = if excl { h - BigInt::from(1) } else { h.clone() };
                preds.push(std_fn::int::at_most(adj).ir);
            }
            IrType::Named {
                name: "int".into(),
                args: Vec::new(),
                preds,
                ext: None,
            }
        } else {
            IrType::Prim("int".into())
        };
        Self::make(
            if both {
                HostKindTag::Range
            } else {
                HostKindTag::Int
            },
            ir,
            opts.name,
            opts.description,
            opts.deprecated,
            |inner| {
                inner.int_bounded = true;
            },
        )
    }

    /// Explicit arbitrary-precision integer descriptor (`BigInt`).
    pub fn bigint(opts: IntOptions) -> SchemaType {
        let name = opts.name.clone();
        let desc = opts.description.clone();
        let dep = opts.deprecated;
        let base = Self::integer(IntOptions {
            name: None,
            description: None,
            deprecated: false,
            ..opts
        });
        Self::make(
            HostKindTag::BigInt,
            base.ir().clone(),
            name,
            desc,
            dep,
            |inner| {
                inner.bigint = true;
            },
        )
    }

    /// Unsigned integer type (`uint`, optional bit width `0 .. (2^bits - 1)` or upper bound).
    pub fn uint(opts: UintOptions) -> SchemaType {
        let ir = if let Some(bits) = opts.bits {
            assert!(bits >= 1, "Uint bits must be positive integer, got {bits}");
            let hi = (BigInt::from(1) << bits) - BigInt::from(1);
            IrType::Range {
                lo: IrBound::Int("0".into()),
                hi: IrBound::Int(hi.to_string()),
                excl: false,
            }
        } else if opts.exclusive_maximum.is_some() || opts.maximum.is_some() {
            let excl = opts.exclusive_maximum.is_some();
            let hi = opts
                .exclusive_maximum
                .as_ref()
                .or(opts.maximum.as_ref())
                .expect("checked hi");
            IrType::Range {
                lo: IrBound::Int("0".into()),
                hi: IrBound::Int(hi.to_string()),
                excl,
            }
        } else {
            IrType::Named {
                name: "int".into(),
                args: Vec::new(),
                preds: vec![std_fn::int::at_least(0).ir],
                ext: None,
            }
        };
        Self::make(
            HostKindTag::Uint,
            ir,
            opts.name,
            opts.description,
            opts.deprecated,
            |inner| {
                inner.int_bounded = true;
                inner.uint_flag = true;
            },
        )
    }

    /// Floating-point number type (`float`) with optional numeric bounds.
    pub fn number(opts: NumberOptions) -> SchemaType {
        let lo = opts.minimum;
        let excl = opts.exclusive_maximum.is_some();
        let hi_val = opts.exclusive_maximum.or(opts.maximum);
        let ir = if let (Some(l), Some(h)) = (lo, hi_val) {
            IrType::Range {
                lo: IrBound::Float(canonical_float(l).expect("finite float minimum")),
                hi: IrBound::Float(canonical_float(h).expect("finite float maximum")),
                excl,
            }
        } else if lo.is_some() || hi_val.is_some() {
            let mut preds = Vec::new();
            if let Some(l) = lo {
                preds.push(float_pred(">=", l));
            }
            if let Some(h) = hi_val {
                preds.push(float_pred(if excl { "<" } else { "<=" }, h));
            }
            IrType::Named {
                name: "float".into(),
                args: Vec::new(),
                preds,
                ext: None,
            }
        } else {
            IrType::Prim("float".into())
        };
        Self::make(
            HostKindTag::Float,
            ir,
            opts.name,
            opts.description,
            opts.deprecated,
            |inner| {
                inner.float_flag = true;
            },
        )
    }

    /// Boolean type (`bool`).
    pub fn boolean(opts: BaseOptions) -> SchemaType {
        Self::make(
            HostKindTag::Bool,
            IrType::Prim("bool".into()),
            opts.name,
            opts.description,
            opts.deprecated,
            |_| {},
        )
    }

    /// Null type (`null`).
    pub fn null(opts: BaseOptions) -> SchemaType {
        Self::make(
            HostKindTag::Null,
            IrType::Prim("null".into()),
            opts.name,
            opts.description,
            opts.deprecated,
            |_| {},
        )
    }

    /// Literal singleton type.
    pub fn literal(value: impl Into<ScalarLiteral>, opts: BaseOptions) -> SchemaType {
        let lit = value.into();
        let is_float = matches!(lit, ScalarLiteral::Float(_));
        Self::make(
            HostKindTag::Lit,
            IrType::Lit(lit.to_ir_scalar()),
            opts.name,
            opts.description,
            opts.deprecated,
            |inner| {
                inner.float_flag = is_float;
            },
        )
    }

    /// Literal union enum type.
    pub fn enum_values<I>(values: I, opts: BaseOptions) -> SchemaType
    where
        I: IntoIterator,
        I::Item: Into<ScalarLiteral>,
    {
        let arms = values
            .into_iter()
            .map(|v| IrType::Lit(v.into().to_ir_scalar()))
            .collect();
        Self::make(
            HostKindTag::Union,
            IrType::Union(arms),
            opts.name,
            opts.description,
            opts.deprecated,
            |_| {},
        )
    }

    /// Nullable sugar (`T | null`).
    pub fn nullable(schema: &SchemaType, opts: Option<BaseOptions>) -> SchemaType {
        let o = opts.unwrap_or_else(|| BaseOptions {
            name: None,
            description: schema.inner.description.clone(),
            deprecated: schema.inner.deprecated,
        });
        let first = if let Some(nm) = schema.name() {
            IrType::Named {
                name: nm.to_string(),
                args: Vec::new(),
                preds: Vec::new(),
                ext: None,
            }
        } else {
            schema.ir().clone()
        };
        Self::make(
            HostKindTag::Nullable,
            IrType::Union(vec![first, IrType::Prim("null".into())]),
            o.name,
            o.description,
            o.deprecated,
            |inner| {
                inner.nullable_inner = Some(schema.clone());
                inner.inner_schema = Some(schema.clone());
            },
        )
    }

    /// Optional record field (`k?: T`).
    pub fn optional(schema: &SchemaType, opts: BaseOptions) -> SchemaType {
        let desc = opts
            .description
            .or_else(|| schema.inner.description.clone());
        let dep = opts.deprecated || schema.inner.deprecated;
        Self::make(
            HostKindTag::Optional,
            schema.ir().clone(),
            opts.name,
            desc,
            dep,
            |inner| {
                inner.optional = true;
                inner.inner_schema = Some(schema.clone());
                inner.bigint = schema.inner.bigint;
                inner.int_bounded = schema.inner.int_bounded;
                inner.float_flag = schema.inner.float_flag;
                inner.uint_flag = schema.inner.uint_flag;
            },
        )
    }

    /// Defaulted record field (`k: T = default`).
    pub(crate) fn defaulted_raw(
        schema: &SchemaType,
        default_val: DefaultRaw,
        opts: BaseOptions,
    ) -> SchemaType {
        let desc = opts
            .description
            .or_else(|| schema.inner.description.clone());
        let dep = opts.deprecated || schema.inner.deprecated;
        Self::make(
            HostKindTag::Default,
            schema.ir().clone(),
            opts.name,
            desc,
            dep,
            |inner| {
                inner.has_default = true;
                inner.default_raw = Some(default_val);
                inner.inner_schema = Some(schema.clone());
                inner.bigint = schema.inner.bigint;
                inner.int_bounded = schema.inner.int_bounded;
                inner.float_flag = schema.inner.float_flag;
                inner.uint_flag = schema.inner.uint_flag;
            },
        )
    }

    /// Defaulted record field (`k: T = default`), accepting either a literal or [`SchemaExpr`].
    #[allow(private_bounds)]
    pub fn defaulted(
        schema: &SchemaType,
        default_val: impl Into<DefaultRaw>,
        opts: BaseOptions,
    ) -> SchemaType {
        Self::defaulted_raw(schema, default_val.into(), opts)
    }

    /// Array type `[T]` with optional size bounds.
    pub fn array(elem: &SchemaType, opts: ArrayOptions) -> SchemaType {
        let elem_ir = if let Some(nm) = elem.name() {
            IrType::Named {
                name: nm.to_string(),
                args: Vec::new(),
                preds: Vec::new(),
                ext: None,
            }
        } else {
            elem.ir().clone()
        };
        let excl = opts.exclusive_max_items.is_some();
        let hi = opts
            .exclusive_max_items
            .or(opts.max_items)
            .map(|n| IrBound::Int(n.to_string()));
        let lo = opts.min_items.map(|n| IrBound::Int(n.to_string()));
        Self::make(
            HostKindTag::Array,
            IrType::Array {
                elem: Box::new(elem_ir),
                lo,
                hi,
                excl,
            },
            opts.name,
            opts.description,
            opts.deprecated,
            |inner| {
                inner.elem_schema = Some(elem.clone());
            },
        )
    }

    /// Homogeneous key-value map type `map<K, V>`.
    pub fn map(key_schema: &SchemaType, val_schema: &SchemaType, opts: BaseOptions) -> SchemaType {
        let key_ir = if let Some(nm) = key_schema.name() {
            IrType::Named {
                name: nm.to_string(),
                args: Vec::new(),
                preds: Vec::new(),
                ext: None,
            }
        } else {
            key_schema.ir().clone()
        };
        let val_ir = if let Some(nm) = val_schema.name() {
            IrType::Named {
                name: nm.to_string(),
                args: Vec::new(),
                preds: Vec::new(),
                ext: None,
            }
        } else {
            val_schema.ir().clone()
        };
        Self::make(
            HostKindTag::Map,
            IrType::Map {
                key: Box::new(key_ir),
                val: Box::new(val_ir),
            },
            opts.name,
            opts.description,
            opts.deprecated,
            |inner| {
                inner.key_schema = Some(key_schema.clone());
                inner.val_schema = Some(val_schema.clone());
            },
        )
    }

    /// Structural union type (`A | B`).
    pub fn union(arms: Vec<SchemaType>, opts: BaseOptions) -> SchemaType {
        let ir_arms = arms
            .iter()
            .map(|a| {
                if let Some(nm) = a.name() {
                    IrType::Named {
                        name: nm.to_string(),
                        args: Vec::new(),
                        preds: Vec::new(),
                        ext: None,
                    }
                } else {
                    a.ir().clone()
                }
            })
            .collect();
        Self::make(
            HostKindTag::Union,
            IrType::Union(ir_arms),
            opts.name,
            opts.description,
            opts.deprecated,
            |inner| {
                inner.arms = arms;
            },
        )
    }

    /// Structural intersection type (`A & B`).
    pub fn intersect(arms: Vec<SchemaType>, opts: BaseOptions) -> SchemaType {
        let ir_arms = arms
            .iter()
            .map(|a| {
                if let Some(nm) = a.name() {
                    IrType::Named {
                        name: nm.to_string(),
                        args: Vec::new(),
                        preds: Vec::new(),
                        ext: None,
                    }
                } else {
                    a.ir().clone()
                }
            })
            .collect();
        Self::make(
            HostKindTag::Isect,
            IrType::Isect(ir_arms),
            opts.name,
            opts.description,
            opts.deprecated,
            |inner| {
                inner.arms = arms;
            },
        )
    }

    /// Closed or open record type without attached derived/assert/when rules.
    pub fn object(props: IndexMap<String, SchemaType>, opts: ObjectOptions) -> SchemaType {
        Self::object_impl(props, None, opts)
    }

    /// Record type with derived members, hidden members, assertions, and guarded `when` blocks.
    pub fn object_with<F>(
        props: IndexMap<String, SchemaType>,
        rules_builder: F,
        opts: ObjectOptions,
    ) -> SchemaType
    where
        F: Fn(&FieldScope) -> ObjectRules + 'static,
    {
        let rb: RulesBuilderFn = Rc::new(rules_builder);
        Self::object_impl(props, Some(rb), opts)
    }

    fn object_impl(
        props: IndexMap<String, SchemaType>,
        rules_builder: Option<RulesBuilderFn>,
        opts: ObjectOptions,
    ) -> SchemaType {
        let mut members = props_to_ir_members(&props);
        let mut derived_types = IndexMap::new();
        let mut diag_refs = Vec::new();
        if let Some(rb) = &rules_builder {
            let mut scope_fields = BTreeMap::new();
            for k in props.keys() {
                scope_fields.insert(k.clone(), SchemaExpr::from_ir(IrExpr::Name(k.clone())));
            }
            let scope = FieldScope {
                fields: scope_fields,
            };
            let rules = rb(&scope);
            let (rule_members, dt, dr) = member_list_from_rules(&rules);
            members.extend(rule_members);
            derived_types = dt;
            diag_refs = dr;
        }
        let open = opts.additional_properties;
        Self::make(
            HostKindTag::Object,
            IrType::Record { members, open },
            opts.name,
            opts.description,
            opts.deprecated,
            |inner| {
                inner.prop_schemas = props;
                inner.derived_types = derived_types;
                inner.additional_properties = open;
                inner.rules_builder = rules_builder;
                inner.diag_refs = diag_refs;
            },
        )
    }

    /// First-class typed reference path `ref<T>`.
    pub fn ref_to(target: impl Into<MatchTypeTarget>, opts: BaseOptions) -> SchemaType {
        let tgt = target.into();
        let (target_schema, target_name, arg_ir) = match tgt {
            MatchTypeTarget::Named(nm) => (
                None,
                Some(nm.clone()),
                IrType::Named {
                    name: nm,
                    args: Vec::new(),
                    preds: Vec::new(),
                    ext: None,
                },
            ),
            MatchTypeTarget::Schema(sc) => {
                let tname = sc.name().map(str::to_string);
                let arg = if let Some(ref nm) = tname {
                    IrType::Named {
                        name: nm.clone(),
                        args: Vec::new(),
                        preds: Vec::new(),
                        ext: None,
                    }
                } else {
                    sc.ir().clone()
                };
                (Some(sc), tname, arg)
            }
        };
        Self::make(
            HostKindTag::Ref,
            IrType::Named {
                name: "ref".into(),
                args: vec![arg_ir],
                preds: Vec::new(),
                ext: None,
            },
            opts.name,
            opts.description,
            opts.deprecated,
            |inner| {
                inner.ref_target = target_schema;
                inner.ref_target_name = target_name;
            },
        )
    }

    /// Forward or mutually recursive named type reference placeholder.
    pub fn ref_type(
        name: impl Into<String>,
        target: Option<SchemaType>,
        opts: BaseOptions,
    ) -> SchemaType {
        let nm = name.into();
        let ir = IrType::Named {
            name: nm.clone(),
            args: Vec::new(),
            preds: Vec::new(),
            ext: None,
        };
        Self::make(
            HostKindTag::RefType,
            ir,
            opts.name,
            opts.description,
            opts.deprecated,
            |inner| {
                if let Some(ref t) = target {
                    inner.bigint = t.inner.bigint;
                    inner.int_bounded = t.inner.int_bounded;
                    inner.float_flag = t.inner.float_flag;
                    inner.uint_flag = t.inner.uint_flag;
                }
                inner.ref_target = target;
                inner.ref_target_name = Some(nm);
            },
        )
    }

    /// Dimensional quantity type `quantity<Dimension>`.
    pub fn quantity(dimension: impl Into<String>, opts: BaseOptions) -> SchemaType {
        let dim = dimension.into();
        Self::make(
            HostKindTag::Quantity,
            IrType::Named {
                name: "quantity".into(),
                args: vec![IrType::Named {
                    name: dim,
                    args: Vec::new(),
                    preds: Vec::new(),
                    ext: None,
                }],
                preds: Vec::new(),
                ext: None,
            },
            opts.name,
            opts.description,
            opts.deprecated,
            |_| {},
        )
    }

    /// Attach a predicate refinement (`where x -> ...`) around a base schema.
    pub fn refine(
        base: &SchemaType,
        predicate: impl FnOnce(&SchemaExpr) -> SchemaExpr,
        refine_name: Option<String>,
        as_name: Option<&str>,
        opts: BaseOptions,
    ) -> SchemaType {
        let (param, body) = with_binder(as_name, |name| {
            predicate(&SchemaExpr::from_ir(IrExpr::Name(name))).ir
        });
        let pred_lambda = IrExpr::Lambda {
            params: vec![param],
            body: Box::new(body),
        };
        let ir = match base.ir() {
            IrType::Named {
                name,
                args,
                preds,
                ext,
            } => {
                let mut next_preds = preds.clone();
                next_preds.push(pred_lambda);
                IrType::Named {
                    name: name.clone(),
                    args: args.clone(),
                    preds: next_preds,
                    ext: ext.clone(),
                }
            }
            IrType::Prim(prim_name) => IrType::Named {
                name: prim_name.clone(),
                args: Vec::new(),
                preds: vec![pred_lambda],
                ext: None,
            },
            _ if refine_name.is_some() => IrType::Named {
                name: refine_name.clone().expect("checked"),
                args: Vec::new(),
                preds: vec![pred_lambda],
                ext: None,
            },
            other => IrType::Named {
                name: "__RefineBase".into(),
                args: Vec::new(),
                preds: vec![pred_lambda],
                ext: Some(Box::new(other.clone())),
            },
        };
        Self::make(
            HostKindTag::Refine,
            ir,
            opts.name,
            opts.description,
            opts.deprecated,
            |inner| {
                inner.inner_schema = Some(base.clone());
                inner.bigint = base.inner.bigint;
                inner.int_bounded = base.inner.int_bounded;
                inner.float_flag = base.inner.float_flag;
                inner.uint_flag = base.inner.uint_flag;
            },
        )
    }
}

// ---------------- Schema IR assembly & pure-structural analysis ----------------

/// Dimension declaration descriptor passed inside [`SchemaCompileInput`].
#[derive(Debug, Clone)]
pub struct DimensionSpec {
    /// Dimension name (e.g. `"Time"`, `"Velocity"`).
    pub name: String,
    /// Optional derived exponent terms (`Length * Time^-1`).
    pub terms: Vec<IrDimTerm>,
    /// Whether this declaration is exported (default `true`).
    pub exported: bool,
}

/// Unit declaration descriptor passed inside [`SchemaCompileInput`].
#[derive(Debug, Clone)]
pub struct UnitSpec {
    /// Unit symbol (e.g. `"ms"`, `"s"`).
    pub name: String,
    /// Associated base dimension name when declaring a base unit.
    pub dim: Option<String>,
    /// Linear conversion factor expression when declaring a derived unit.
    pub factor: Option<SchemaExpr>,
    /// Reference unit name for derived units.
    pub base: Option<String>,
    /// Whether this declaration is exported (default `true`).
    pub exported: bool,
}

/// Module-level constant specification passed inside [`SchemaCompileInput`].
#[derive(Clone)]
pub struct ConstSpec {
    /// Optional declared constant type.
    pub ty: Option<SchemaType>,
    /// Constant expression body.
    pub expr: SchemaExpr,
    /// Whether exported (default `true`).
    pub exported: bool,
}

/// Runtime validation mode selection (`auto` uses fast structural path when eligible; `core` forces full engine).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EngineMode {
    /// Use fast structural validation for pure-structural schemas, core engine otherwise.
    #[default]
    Auto,
    /// Always evaluate through the full Decl engine.
    Core,
}

/// Complete schema universe descriptor supplied to [`TypeCompiler::compile_spec`].
#[derive(Clone)]
pub struct SchemaCompileInput {
    /// Explicit named types keyed by type name.
    pub types: IndexMap<String, SchemaType>,
    /// Parameterized diagnostics used across schemas.
    pub diagnostics: Vec<DiagnosticDef>,
    /// Custom dimension declarations.
    pub dimensions: Vec<DimensionSpec>,
    /// Custom unit declarations.
    pub units: Vec<UnitSpec>,
    /// Module-level constants.
    pub consts: IndexMap<String, ConstSpec>,
    /// Root schema bound as `__value`.
    pub root: SchemaType,
    /// Optional synthetic module id (defaults to `"<schema>"`).
    pub module_id: Option<String>,
    /// Default validation engine mode.
    pub engine_mode: Option<EngineMode>,
}

impl SchemaCompileInput {
    /// Create a minimal [`SchemaCompileInput`] for a single root schema.
    pub fn from_root(root: &SchemaType) -> Self {
        Self {
            types: IndexMap::new(),
            diagnostics: Vec::new(),
            dimensions: Vec::new(),
            units: Vec::new(),
            consts: IndexMap::new(),
            root: root.clone(),
            module_id: None,
            engine_mode: None,
        }
    }
}

/// Options accepted by [`TypeCompiler::compile`].
#[derive(Debug, Clone, Default)]
pub struct SchemaCompileOptions {
    /// Override default validation engine mode.
    pub engine_mode: Option<EngineMode>,
    /// Override synthetic module id.
    pub module_id: Option<String>,
}

/// Options accepted by [`CompiledSchema`] parse and validate methods.
#[derive(Debug, Clone, Default)]
pub struct ParseOptions {
    /// Override engine execution mode (`auto` vs `core`).
    pub engine_mode: Option<EngineMode>,
}

/// Result returned by non-throwing `safe_parse*` validation calls.
#[derive(Debug, Clone, PartialEq)]
pub struct ValidationOutcome<T> {
    /// `true` when zero error diagnostics occurred (warnings alone keep `ok: true`).
    pub ok: bool,
    /// Validated, defaulted, derived-materialized output value when `ok == true`.
    pub value: Option<T>,
    /// All normalized issues (errors, warnings, infos) in deterministic Decl order.
    pub issues: Vec<SchemaIssue>,
    /// Warning/info subset (`severity != Error`).
    pub warnings: Vec<SchemaIssue>,
}

/// Standard Schema-style options controlling warning promotion/reporting.
#[derive(Debug, Clone, Default)]
pub struct StandardOptions {
    /// Treat warning/info diagnostics as Standard Schema validation failures.
    pub fail_on_warn: bool,
}

/// Standard Schema validation issue entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandardIssue {
    /// Issue message.
    pub message: String,
    /// Path segments to the offending value when non-empty.
    pub path: Option<Vec<PathSeg>>,
}

/// Standard Schema v1 validation return shape.
#[derive(Debug, Clone, PartialEq)]
pub enum StandardResult<T> {
    /// Validation passed with resulting output value.
    Success(T),
    /// Validation failed with issues.
    Failure(Vec<StandardIssue>),
}

/// Compiled schema envelope metadata produced by [`build_schema_ir_envelope`].
pub struct SchemaIrBundle {
    /// Validated `decl-ir/v1` envelope.
    pub envelope: IrEnvelope,
    /// Root schema descriptor.
    pub root_schema: SchemaType,
    /// Named schemas collected keyed by name.
    pub schemas_by_name: IndexMap<String, SchemaType>,
    /// Synthetic anonymous root type name (`"__Root"`) if root had no explicit name.
    pub anon_root_name: Option<String>,
}

pub(crate) fn find_schema_named(
    s: &SchemaType,
    named_schemas: &mut HashMap<usize, String>,
    diags: &mut IndexMap<String, DiagnosticDef>,
    schemas_by_name: &mut IndexMap<String, SchemaType>,
    auto_count: &mut usize,
    visited: &mut BTreeSet<usize>,
) {
    let id = s.ptr_id();
    if !visited.insert(id) {
        return;
    }
    if let Some(nm) = s.name() {
        if !schemas_by_name.contains_key(nm) {
            schemas_by_name.insert(nm.to_string(), s.clone());
            named_schemas.insert(id, nm.to_string());
        }
    }
    for d in &s.inner.diag_refs {
        if !diags.contains_key(&d.inner.diag_name) {
            diags.insert(d.inner.diag_name.clone(), d.clone());
            for r in &d.inner.refs {
                find_schema_named(
                    r,
                    named_schemas,
                    diags,
                    schemas_by_name,
                    auto_count,
                    visited,
                );
            }
        }
    }
    if s.inner.kind == HostKindTag::RefType {
        if let (Some(target), Some(tname)) = (&s.inner.ref_target, &s.inner.ref_target_name) {
            if !schemas_by_name.contains_key(tname) {
                schemas_by_name.insert(tname.clone(), target.clone());
                named_schemas.insert(target.ptr_id(), tname.clone());
            }
            find_schema_named(
                target,
                named_schemas,
                diags,
                schemas_by_name,
                auto_count,
                visited,
            );
        }
    }
    if s.inner.kind == HostKindTag::Ref {
        if let Some(target) = &s.inner.ref_target {
            let tid = target.ptr_id();
            let nm = named_schemas
                .get(&tid)
                .cloned()
                .or_else(|| target.name().map(str::to_string))
                .unwrap_or_else(|| {
                    *auto_count += 1;
                    format!("__RefTarget{}", *auto_count)
                });
            named_schemas.entry(tid).or_insert_with(|| nm.clone());
            if !schemas_by_name.contains_key(&nm) {
                schemas_by_name.insert(nm, target.clone());
            }
            find_schema_named(
                target,
                named_schemas,
                diags,
                schemas_by_name,
                auto_count,
                visited,
            );
        }
    }
    if let Some(inner) = &s.inner.inner_schema {
        find_schema_named(
            inner,
            named_schemas,
            diags,
            schemas_by_name,
            auto_count,
            visited,
        );
    }
    if let Some(elem) = &s.inner.elem_schema {
        find_schema_named(
            elem,
            named_schemas,
            diags,
            schemas_by_name,
            auto_count,
            visited,
        );
    }
    if let Some(ks) = &s.inner.key_schema {
        find_schema_named(
            ks,
            named_schemas,
            diags,
            schemas_by_name,
            auto_count,
            visited,
        );
    }
    if let Some(vs) = &s.inner.val_schema {
        find_schema_named(
            vs,
            named_schemas,
            diags,
            schemas_by_name,
            auto_count,
            visited,
        );
    }
    for a in &s.inner.arms {
        find_schema_named(
            a,
            named_schemas,
            diags,
            schemas_by_name,
            auto_count,
            visited,
        );
    }
    for ps in s.inner.prop_schemas.values() {
        find_schema_named(
            ps,
            named_schemas,
            diags,
            schemas_by_name,
            auto_count,
            visited,
        );
    }
    for dt in s.inner.derived_types.values() {
        find_schema_named(
            dt,
            named_schemas,
            diags,
            schemas_by_name,
            auto_count,
            visited,
        );
    }
    if let Some(DefaultRaw::Expr(ex)) = &s.inner.default_raw {
        for r in &ex.refs {
            find_schema_named(
                r,
                named_schemas,
                diags,
                schemas_by_name,
                auto_count,
                visited,
            );
        }
    }
    if let Some(rb) = &s.inner.rules_builder {
        let mut dummy = BTreeMap::new();
        for k in s.inner.prop_schemas.keys() {
            dummy.insert(k.clone(), SchemaExpr::from_ir(IrExpr::Name(k.clone())));
        }
        let rules = rb(&FieldScope { fields: dummy });
        for spec in rules.derived.values() {
            match spec {
                DerivedSpec::Typed(ts, ex) => {
                    find_schema_named(
                        ts,
                        named_schemas,
                        diags,
                        schemas_by_name,
                        auto_count,
                        visited,
                    );
                    for r in &ex.refs {
                        find_schema_named(
                            r,
                            named_schemas,
                            diags,
                            schemas_by_name,
                            auto_count,
                            visited,
                        );
                    }
                }
                DerivedSpec::Untyped(ex) => {
                    for r in &ex.refs {
                        find_schema_named(
                            r,
                            named_schemas,
                            diags,
                            schemas_by_name,
                            auto_count,
                            visited,
                        );
                    }
                }
            }
        }
        for spec in rules.hidden.values() {
            match spec {
                DerivedSpec::Typed(ts, ex) => {
                    find_schema_named(
                        ts,
                        named_schemas,
                        diags,
                        schemas_by_name,
                        auto_count,
                        visited,
                    );
                    for r in &ex.refs {
                        find_schema_named(
                            r,
                            named_schemas,
                            diags,
                            schemas_by_name,
                            auto_count,
                            visited,
                        );
                    }
                }
                DerivedSpec::Untyped(ex) => {
                    for r in &ex.refs {
                        find_schema_named(
                            r,
                            named_schemas,
                            diags,
                            schemas_by_name,
                            auto_count,
                            visited,
                        );
                    }
                }
            }
        }
        for a in &rules.asserts {
            for r in &a.refs {
                find_schema_named(
                    r,
                    named_schemas,
                    diags,
                    schemas_by_name,
                    auto_count,
                    visited,
                );
            }
        }
        for w in &rules.when {
            for r in &w.refs {
                find_schema_named(
                    r,
                    named_schemas,
                    diags,
                    schemas_by_name,
                    auto_count,
                    visited,
                );
            }
        }
    }
}

pub(crate) fn resolve_ir_refs(
    sc: &SchemaType,
    named_schemas: &HashMap<usize, String>,
    is_root_decl: bool,
) -> IrType {
    if !is_root_decl {
        if let Some(nm) = named_schemas.get(&sc.ptr_id()) {
            return IrType::Named {
                name: nm.clone(),
                args: Vec::new(),
                preds: Vec::new(),
                ext: None,
            };
        }
    }
    match sc.kind() {
        HostKindTag::Optional | HostKindTag::Default => resolve_ir_refs(
            sc.inner.inner_schema.as_ref().expect("inner"),
            named_schemas,
            false,
        ),
        HostKindTag::Nullable => IrType::Union(vec![
            resolve_ir_refs(
                sc.inner.nullable_inner.as_ref().expect("nullable inner"),
                named_schemas,
                false,
            ),
            IrType::Prim("null".into()),
        ]),
        HostKindTag::Array => match sc.ir() {
            IrType::Array { lo, hi, excl, .. } => IrType::Array {
                elem: Box::new(resolve_ir_refs(
                    sc.inner.elem_schema.as_ref().expect("elem"),
                    named_schemas,
                    false,
                )),
                lo: lo.clone(),
                hi: hi.clone(),
                excl: *excl,
            },
            other => other.clone(),
        },
        HostKindTag::Map => IrType::Map {
            key: Box::new(resolve_ir_refs(
                sc.inner.key_schema.as_ref().expect("key"),
                named_schemas,
                false,
            )),
            val: Box::new(resolve_ir_refs(
                sc.inner.val_schema.as_ref().expect("val"),
                named_schemas,
                false,
            )),
        },
        HostKindTag::Union => {
            if !sc.inner.arms.is_empty() {
                IrType::Union(
                    sc.inner
                        .arms
                        .iter()
                        .map(|a| resolve_ir_refs(a, named_schemas, false))
                        .collect(),
                )
            } else {
                sc.ir().clone()
            }
        }
        HostKindTag::Isect => {
            if !sc.inner.arms.is_empty() {
                IrType::Isect(
                    sc.inner
                        .arms
                        .iter()
                        .map(|a| resolve_ir_refs(a, named_schemas, false))
                        .collect(),
                )
            } else {
                sc.ir().clone()
            }
        }
        HostKindTag::Ref => {
            if let Some(target) = &sc.inner.ref_target {
                IrType::Named {
                    name: "ref".into(),
                    args: vec![resolve_ir_refs(target, named_schemas, false)],
                    preds: Vec::new(),
                    ext: None,
                }
            } else {
                sc.ir().clone()
            }
        }
        HostKindTag::Object => {
            let prop_count = sc.inner.prop_schemas.len();
            let prop_members: Vec<IrMember> = props_to_ir_members(&sc.inner.prop_schemas)
                .into_iter()
                .map(|mem| match &mem.body {
                    IrMemberBody::Required { name, .. } | IrMemberBody::Optional { name, .. } => {
                        let ps = &sc.inner.prop_schemas[name];
                        let inner = if ps.inner.optional || ps.inner.has_default {
                            ps.inner.inner_schema.as_ref().expect("inner")
                        } else {
                            ps
                        };
                        let resolved = resolve_ir_refs(inner, named_schemas, false);
                        IrMember {
                            body: match mem.body {
                                IrMemberBody::Required { name, .. } => {
                                    IrMemberBody::Required { name, ty: resolved }
                                }
                                IrMemberBody::Optional { name, .. } => {
                                    IrMemberBody::Optional { name, ty: resolved }
                                }
                                _ => unreachable!(),
                            },
                            annotations: mem.annotations,
                            origin: mem.origin,
                        }
                    }
                    IrMemberBody::Defaulted { name, expr, .. } => {
                        let ps = &sc.inner.prop_schemas[name];
                        let inner = if ps.inner.optional || ps.inner.has_default {
                            ps.inner.inner_schema.as_ref().expect("inner")
                        } else {
                            ps
                        };
                        IrMember {
                            body: IrMemberBody::Defaulted {
                                name: name.clone(),
                                ty: resolve_ir_refs(inner, named_schemas, false),
                                expr: expr.clone(),
                            },
                            annotations: mem.annotations,
                            origin: mem.origin,
                        }
                    }
                    _ => mem,
                })
                .collect();
            let rule_members: Vec<IrMember> = match sc.ir() {
                IrType::Record { members, .. } => members
                    .iter()
                    .skip(prop_count)
                    .map(|mem| match &mem.body {
                        IrMemberBody::Derived { name, expr, .. } => {
                            if let Some(dt) = sc.inner.derived_types.get(name) {
                                IrMember {
                                    body: IrMemberBody::Derived {
                                        name: name.clone(),
                                        ty: Some(resolve_ir_refs(dt, named_schemas, false)),
                                        expr: expr.clone(),
                                    },
                                    annotations: mem.annotations.clone(),
                                    origin: mem.origin.clone(),
                                }
                            } else {
                                mem.clone()
                            }
                        }
                        _ => mem.clone(),
                    })
                    .collect(),
                _ => Vec::new(),
            };
            let mut all_members = prop_members;
            all_members.extend(rule_members);
            IrType::Record {
                members: all_members,
                open: sc.inner.additional_properties,
            }
        }
        _ => sc.ir().clone(),
    }
}

/// Assemble a canonical single-module [`IrEnvelope`] for `spec` with synthetic input `__value`.
pub fn build_schema_ir_envelope(
    spec: &SchemaCompileInput,
    options: Option<&SchemaCompileOptions>,
) -> SchemaIrBundle {
    let mod_id = spec
        .module_id
        .clone()
        .or_else(|| options.and_then(|o| o.module_id.clone()))
        .unwrap_or_else(|| "<schema>".to_string());

    let mut named_schemas: HashMap<usize, String> = HashMap::new();
    let mut schemas_by_name: IndexMap<String, SchemaType> = IndexMap::new();
    let mut diags_map: IndexMap<String, DiagnosticDef> = IndexMap::new();
    let mut auto_count = 0usize;
    let mut visited = BTreeSet::new();

    for d in &spec.diagnostics {
        diags_map.insert(d.inner.diag_name.clone(), d.clone());
    }
    for (name, s) in &spec.types {
        schemas_by_name.insert(name.clone(), s.clone());
        named_schemas.insert(s.ptr_id(), name.clone());
    }
    let seed: Vec<SchemaType> = schemas_by_name.values().cloned().collect();
    for s in &seed {
        find_schema_named(
            s,
            &mut named_schemas,
            &mut diags_map,
            &mut schemas_by_name,
            &mut auto_count,
            &mut visited,
        );
    }
    find_schema_named(
        &spec.root,
        &mut named_schemas,
        &mut diags_map,
        &mut schemas_by_name,
        &mut auto_count,
        &mut visited,
    );

    let mut decls = Vec::new();
    for dim in &spec.dimensions {
        decls.push(IrDecl {
            body: IrDeclBody::Dimension {
                name: dim.name.clone(),
                terms: if dim.terms.is_empty() {
                    None
                } else {
                    Some(dim.terms.clone())
                },
            },
            exported: dim.exported,
            annotations: Vec::new(),
            origin: None,
        });
    }
    for unit in &spec.units {
        decls.push(IrDecl {
            body: IrDeclBody::Unit {
                name: unit.name.clone(),
                dim: unit.dim.clone(),
                factor: unit.factor.as_ref().map(|e| e.ir.clone()),
                base: unit.base.clone(),
            },
            exported: unit.exported,
            annotations: Vec::new(),
            origin: None,
        });
    }
    for (name, c) in &spec.consts {
        decls.push(IrDecl {
            body: IrDeclBody::Const {
                name: name.clone(),
                ty: c
                    .ty
                    .as_ref()
                    .map(|t| resolve_ir_refs(t, &named_schemas, false)),
                expr: c.expr.ir.clone(),
            },
            exported: c.exported,
            annotations: Vec::new(),
            origin: None,
        });
    }
    for d in diags_map.values() {
        let params = d
            .inner
            .params
            .iter()
            .map(|p| IrTypedParam {
                name: p.name.clone(),
                ty: resolve_ir_refs(&p.ty, &named_schemas, false),
            })
            .collect();
        decls.push(IrDecl {
            body: IrDeclBody::Diagnostic {
                name: d.inner.diag_name.clone(),
                params,
                severity: d.inner.severity,
                template: d.inner.template.clone(),
            },
            exported: true,
            annotations: Vec::new(),
            origin: None,
        });
    }
    for (name, s) in &schemas_by_name {
        decls.push(IrDecl {
            body: IrDeclBody::Type {
                name: name.clone(),
                params: Vec::new(),
                ty: resolve_ir_refs(s, &named_schemas, true),
                tail: None,
            },
            exported: true,
            annotations: s.inner.annotations.clone(),
            origin: None,
        });
    }

    let mut anon_root_name = None;
    let root_type_name = if let Some(nm) = named_schemas.get(&spec.root.ptr_id()) {
        nm.clone()
    } else {
        let nm = "__Root".to_string();
        anon_root_name = Some(nm.clone());
        decls.push(IrDecl {
            body: IrDeclBody::Type {
                name: nm.clone(),
                params: Vec::new(),
                ty: resolve_ir_refs(&spec.root, &named_schemas, true),
                tail: None,
            },
            exported: true,
            annotations: spec.root.inner.annotations.clone(),
            origin: None,
        });
        nm
    };
    decls.push(IrDecl {
        body: IrDeclBody::Input {
            name: "__value".into(),
            ty: IrType::Named {
                name: root_type_name,
                args: Vec::new(),
                preds: Vec::new(),
                ext: None,
            },
            fallback: None,
        },
        exported: true,
        annotations: Vec::new(),
        origin: None,
    });

    let envelope = IrEnvelope {
        ir_version: IR_VERSION.into(),
        entry: mod_id.clone(),
        modules: vec![IrModule {
            id: mod_id,
            declarations: decls,
            origin: None,
        }],
        extensions: Vec::new(),
    };
    SchemaIrBundle {
        envelope,
        root_schema: spec.root.clone(),
        schemas_by_name,
        anon_root_name,
    }
}

fn check_type_pure_structural(ty: &IrType) -> bool {
    match ty {
        IrType::Prim(_) | IrType::Lit(_) | IrType::Range { .. } | IrType::Pattern(_) => true,
        IrType::Array { elem, lo, hi, .. } => {
            lo.as_ref().is_none_or(|b| matches!(b, IrBound::Int(_)))
                && hi.as_ref().is_none_or(|b| matches!(b, IrBound::Int(_)))
                && check_type_pure_structural(elem)
        }
        IrType::Map { key, val } => {
            check_type_pure_structural(key) && check_type_pure_structural(val)
        }
        IrType::Union(arms) | IrType::Isect(arms) => arms.iter().all(check_type_pure_structural),
        IrType::Func { .. } => false,
        IrType::Named {
            name,
            args,
            preds,
            ext,
        } => {
            if name == "ref" || name == "quantity" {
                return false;
            }
            if !preds.is_empty() || ext.is_some() {
                return false;
            }
            args.iter().all(check_type_pure_structural)
        }
        IrType::Record { members, .. } => members.iter().all(|mem| match &mem.body {
            IrMemberBody::Required { ty, .. } | IrMemberBody::Optional { ty, .. } => {
                check_type_pure_structural(ty)
            }
            _ => false,
        }),
    }
}

/// Return `true` when `envelope` uses only pure structural checks eligible for fast validation.
pub fn is_pure_structural_envelope(envelope: &IrEnvelope) -> bool {
    if envelope.modules.len() != 1 {
        return false;
    }
    for decl in &envelope.modules[0].declarations {
        match &decl.body {
            IrDeclBody::Type {
                params, ty, tail, ..
            } => {
                if tail.is_some() || !params.is_empty() || !check_type_pure_structural(ty) {
                    return false;
                }
            }
            IrDeclBody::Input { ty, fallback, .. } => {
                if fallback.is_some() || !check_type_pure_structural(ty) {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

// ---------------- Compiled pure structural fast plan ----------------

struct FastDiag {
    severity: IrSeverity,
    id: Option<String>,
    message: String,
    segs: Vec<Seg>,
    code: String,
}

#[derive(Clone)]
struct FastTail {
    id: Option<String>,
    message: String,
}

#[derive(Clone)]
enum FastPrimKind {
    Int,
    Float,
    Bool,
    String,
    Null,
    Other(String),
}

#[derive(Clone)]
enum FastLitVal {
    Null,
    Bool(bool),
    Str(String),
    Int(BigInt, Option<i64>),
    Float(f64),
    Unsupported,
}

#[derive(Clone)]
struct FastMemberPlan {
    name: String,
    optional: bool,
    plans: Vec<usize>,
}

#[derive(Clone)]
struct FastRecPlan {
    closed_suffix: String,
    open: bool,
    declared_set: FxHashSet<String>,
    member_index: FxHashMap<String, usize>,
    members: Vec<FastMemberPlan>,
}

#[derive(Clone)]
enum FastSingleDisc {
    Str {
        field: String,
        map: FxHashMap<String, usize>,
    },
    Bool {
        field: String,
        map: [Option<usize>; 2],
    },
    Int {
        field: String,
        map: FxHashMap<i64, usize>,
        big: Vec<(BigInt, usize)>,
    },
}

#[derive(Clone)]
struct FastUnionLeaf {
    plan: usize,
    disc_sets: FxHashMap<String, Vec<FastLitVal>>,
}

#[derive(Clone)]
enum FastNodeKind {
    Prim(FastPrimKind),
    Lit {
        val: FastLitVal,
        fail_msg: String,
    },
    RangeInt {
        lo: BigInt,
        hi: BigInt,
        lo_i64: Option<i64>,
        hi_i64: Option<i64>,
        excl: bool,
        fail_msg: String,
    },
    RangeFloat {
        lo: f64,
        hi: f64,
        excl: bool,
        fail_msg: String,
    },
    Pattern {
        re: Regex,
        fail_msg: String,
    },
    Arr {
        elem: usize,
        lo: Option<i64>,
        hi: Option<i64>,
        size_err_hi: i64,
    },
    Map {
        key: usize,
        val: usize,
    },
    Rec(FastRecPlan),
    Union {
        arms: Vec<usize>,
        leaves: Vec<FastUnionLeaf>,
        top_disc_names: Vec<String>,
        single_disc: Option<FastSingleDisc>,
    },
    Isect(Vec<usize>),
    Any,
    Other,
}

#[derive(Clone)]
struct FastNode {
    kind: FastNodeKind,
    tail: Option<FastTail>,
}

#[derive(Clone)]
struct CompiledFastPlan {
    nodes: Vec<FastNode>,
    root: usize,
}

fn num_to_bigint(n: &Num) -> BigInt {
    match n {
        Num::Small(i) => BigInt::from(*i),
        Num::Big(b) => b.as_ref().clone(),
    }
}

fn num_to_f64(n: &Num) -> f64 {
    match n {
        Num::Small(i) => *i as f64,
        Num::Big(b) => b.to_string().parse::<f64>().unwrap_or(f64::INFINITY),
    }
}

pub(crate) fn bigint_to_exact_f64(b: &BigInt) -> Option<f64> {
    let f = b.to_string().parse::<f64>().ok()?;
    if !f.is_finite() {
        return None;
    }
    Some(if f == 0.0 { 0.0 } else { f })
}

fn extract_fast_tail(rt: &RT) -> Option<FastTail> {
    let tail = rt.tail.borrow();
    if let Some(Tail::Inline { template, .. }) = &*tail {
        let text: String = template
            .iter()
            .filter_map(|p| match p {
                TPart::Text(s) => Some(s.as_str()),
                _ => None,
            })
            .collect();
        return Some(FastTail {
            id: rt.name.borrow().clone(),
            message: text,
        });
    }
    None
}

fn value_to_fast_lit(v: &Value) -> FastLitVal {
    match v {
        Value::Null => FastLitVal::Null,
        Value::Bool(b) => FastLitVal::Bool(*b),
        Value::Str(s) => FastLitVal::Str(s.to_string()),
        Value::Int(n) => {
            let b = num_to_bigint(n);
            let small = i64::try_from(&b).ok();
            FastLitVal::Int(b, small)
        }
        Value::Float(f) => FastLitVal::Float(*f),
        _ => FastLitVal::Unsupported,
    }
}

fn fast_lit_eq_core(mv: &CoreValue, target: &FastLitVal) -> bool {
    match (target, mv) {
        (FastLitVal::Null, CoreValue::Null) => true,
        (FastLitVal::Bool(a), CoreValue::Bool(b)) => a == b,
        (FastLitVal::Str(a), CoreValue::Str(b)) => a == b,
        (FastLitVal::Int(a, small), CoreValue::Int(b)) => {
            if let Some(sa) = small {
                if let Ok(sb) = i64::try_from(b) {
                    return *sa == sb;
                }
            }
            a == b
        }
        (FastLitVal::Float(a), CoreValue::Float(b)) => *b == *a,
        (FastLitVal::Float(a), CoreValue::Int(b)) => {
            bigint_to_exact_f64(b).is_some_and(|f| f == *a)
        }
        _ => false,
    }
}

fn fast_lit_set(leaf: &RT, field_name: &str) -> Option<Vec<FastLitVal>> {
    let mems = rec_members(leaf);
    let mem = mems.iter().find(|m| m.name == field_name)?;
    let t = mem.ty.as_ref()?;
    match &t.k {
        RTk::Lit(v) => Some(vec![value_to_fast_lit(v)]),
        RTk::Union(arms) => {
            let arms_ref = arms.borrow();
            if arms_ref.iter().all(|a| matches!(a.k, RTk::Lit(_))) {
                Some(
                    arms_ref
                        .iter()
                        .filter_map(|a| match &a.k {
                            RTk::Lit(v) => Some(value_to_fast_lit(v)),
                            _ => None,
                        })
                        .collect(),
                )
            } else {
                None
            }
        }
        _ => None,
    }
}

fn build_single_disc(field: &str, leaves: &[FastUnionLeaf]) -> Option<FastSingleDisc> {
    enum Mode {
        Str,
        Bool,
        Int,
    }
    let mut mode: Option<Mode> = None;
    for leaf in leaves {
        let vals = leaf.disc_sets.get(field)?;
        if vals.is_empty() {
            return None;
        }
        for v in vals {
            match (v, &mode) {
                (FastLitVal::Str(_), None) => mode = Some(Mode::Str),
                (FastLitVal::Str(_), Some(Mode::Str)) => {}
                (FastLitVal::Bool(_), None) => mode = Some(Mode::Bool),
                (FastLitVal::Bool(_), Some(Mode::Bool)) => {}
                (FastLitVal::Int(_, _), None) => mode = Some(Mode::Int),
                (FastLitVal::Int(_, _), Some(Mode::Int)) => {}
                _ => return None,
            }
        }
    }
    match mode? {
        Mode::Str => {
            let mut map = FxHashMap::default();
            for leaf in leaves {
                for v in leaf.disc_sets.get(field)? {
                    if let FastLitVal::Str(s) = v {
                        if map.contains_key(s.as_str()) {
                            return None;
                        }
                        map.insert(s.clone(), leaf.plan);
                    }
                }
            }
            Some(FastSingleDisc::Str {
                field: field.to_string(),
                map,
            })
        }
        Mode::Bool => {
            let mut map: [Option<usize>; 2] = [None, None];
            for leaf in leaves {
                for v in leaf.disc_sets.get(field)? {
                    if let FastLitVal::Bool(b) = v {
                        let slot = usize::from(*b);
                        if map[slot].is_some() {
                            return None;
                        }
                        map[slot] = Some(leaf.plan);
                    }
                }
            }
            Some(FastSingleDisc::Bool {
                field: field.to_string(),
                map,
            })
        }
        Mode::Int => {
            let mut map = FxHashMap::default();
            let mut big: Vec<(BigInt, usize)> = Vec::new();
            for leaf in leaves {
                for v in leaf.disc_sets.get(field)? {
                    if let FastLitVal::Int(b, small) = v {
                        if let Some(i) = small {
                            if map.contains_key(i) {
                                return None;
                            }
                            map.insert(*i, leaf.plan);
                        } else {
                            if big.iter().any(|(existing, _)| existing == b) {
                                return None;
                            }
                            big.push((b.clone(), leaf.plan));
                        }
                    }
                }
            }
            Some(FastSingleDisc::Int {
                field: field.to_string(),
                map,
                big,
            })
        }
    }
}

struct FastCompiler {
    nodes: Vec<FastNode>,
    seen: FxHashMap<usize, usize>,
}

impl FastCompiler {
    fn compile(rt: &RT) -> CompiledFastPlan {
        let mut compiler = Self {
            nodes: Vec::new(),
            seen: FxHashMap::default(),
        };
        let root = compiler.compile_node(rt);
        CompiledFastPlan {
            nodes: compiler.nodes,
            root,
        }
    }

    fn compile_node(&mut self, rt: &RT) -> usize {
        let ptr = Rc::as_ptr(rt) as usize;
        if let Some(&idx) = self.seen.get(&ptr) {
            return idx;
        }
        let idx = self.nodes.len();
        self.nodes.push(FastNode {
            kind: FastNodeKind::Any,
            tail: None,
        });
        self.seen.insert(ptr, idx);

        let tail = extract_fast_tail(rt);
        let kind = match &rt.k {
            RTk::Prim(name) => FastNodeKind::Prim(match name.as_str() {
                "int" => FastPrimKind::Int,
                "float" => FastPrimKind::Float,
                "bool" => FastPrimKind::Bool,
                "string" => FastPrimKind::String,
                "null" => FastPrimKind::Null,
                other => FastPrimKind::Other(other.to_string()),
            }),
            RTk::Lit(v) => FastNodeKind::Lit {
                val: value_to_fast_lit(v),
                fail_msg: format!("expected {v:?}"),
            },
            RTk::Range { lo, hi, excl, base } => {
                if base == "int" {
                    let lo_b = match lo {
                        Value::Int(n) => num_to_bigint(n),
                        _ => BigInt::from(0),
                    };
                    let hi_b = match hi {
                        Value::Int(n) => num_to_bigint(n),
                        _ => BigInt::from(0),
                    };
                    let valid = matches!((lo, hi), (Value::Int(_), Value::Int(_)));
                    if valid {
                        FastNodeKind::RangeInt {
                            lo_i64: i64::try_from(&lo_b).ok(),
                            hi_i64: i64::try_from(&hi_b).ok(),
                            fail_msg: format!(
                                "out of range {lo_b}..{}{hi_b}",
                                if *excl { "<" } else { "" }
                            ),
                            lo: lo_b,
                            hi: hi_b,
                            excl: *excl,
                        }
                    } else {
                        FastNodeKind::Other
                    }
                } else {
                    let lo_f = match lo {
                        Value::Float(f) => Some(*f),
                        Value::Int(i) => Some(num_to_f64(i)),
                        _ => None,
                    };
                    let hi_f = match hi {
                        Value::Float(f) => Some(*f),
                        Value::Int(i) => Some(num_to_f64(i)),
                        _ => None,
                    };
                    if let (Some(lf), Some(hf)) = (lo_f, hi_f) {
                        FastNodeKind::RangeFloat {
                            lo: lf,
                            hi: hf,
                            excl: *excl,
                            fail_msg: format!(
                                "out of range {lo:?}..{}{hi:?}",
                                if *excl { "<" } else { "" }
                            ),
                        }
                    } else {
                        FastNodeKind::Other
                    }
                }
            }
            RTk::Pattern { src, re } => FastNodeKind::Pattern {
                re: re.clone(),
                fail_msg: format!("does not match /{src}/"),
            },
            RTk::Arr { elem, lo, hi } => FastNodeKind::Arr {
                elem: self.compile_node(elem),
                lo: *lo,
                hi: *hi,
                size_err_hi: hi.unwrap_or(i64::MAX),
            },
            RTk::Map { key, val } => FastNodeKind::Map {
                key: self.compile_node(key),
                val: self.compile_node(val),
            },
            RTk::Rec(rec) => {
                let open = rec.open.get();
                let members_ref = rec.members.borrow();
                let rec_name = rt.name.borrow().clone();
                let closed_suffix = rec_name.map(|nm| format!(" {nm}")).unwrap_or_default();
                let mut declared_set = FxHashSet::default();
                declared_set.reserve(members_ref.len());
                let mut member_index = FxHashMap::default();
                member_index.reserve(members_ref.len());
                let mut members = Vec::with_capacity(members_ref.len());
                for (mi, mem) in members_ref.iter().enumerate() {
                    declared_set.insert(mem.name.clone());
                    member_index.insert(mem.name.clone(), mi);
                    let mut plans = Vec::new();
                    if let Some(conj) = &mem.conj {
                        plans.reserve(conj.len());
                        for sub_ty in conj {
                            plans.push(self.compile_node(sub_ty));
                        }
                    } else if let Some(ty) = &mem.ty {
                        plans.push(self.compile_node(ty));
                    }
                    members.push(FastMemberPlan {
                        name: mem.name.clone(),
                        optional: mem.kind == MKind::Opt,
                        plans,
                    });
                }
                FastNodeKind::Rec(FastRecPlan {
                    closed_suffix,
                    open,
                    declared_set,
                    member_index,
                    members,
                })
            }
            RTk::Union(arms_cell) => {
                let arm_rts: Vec<RT> = arms_cell.borrow().iter().cloned().collect();
                let arms: Vec<usize> = arm_rts.iter().map(|a| self.compile_node(a)).collect();
                let leaf_rt_list = leaf_recs(rt);
                let mut leaves = Vec::with_capacity(leaf_rt_list.len());
                let top_disc_names: Vec<String> = if leaf_rt_list.is_empty() {
                    Vec::new()
                } else {
                    let first_mems = rec_members(&leaf_rt_list[0]);
                    first_mems
                        .iter()
                        .map(|m| m.name.clone())
                        .filter(|n| leaf_rt_list.iter().all(|l| fast_lit_set(l, n).is_some()))
                        .collect()
                };
                for leaf in &leaf_rt_list {
                    let leaf_plan = self.compile_node(leaf);
                    let mut disc_sets = FxHashMap::default();
                    let mems = rec_members(leaf);
                    for mem in mems.iter() {
                        if let Some(vals) = fast_lit_set(leaf, &mem.name) {
                            disc_sets.insert(mem.name.clone(), vals);
                        }
                    }
                    leaves.push(FastUnionLeaf {
                        plan: leaf_plan,
                        disc_sets,
                    });
                }
                let single_disc = if top_disc_names.len() == 1 && !leaves.is_empty() {
                    build_single_disc(&top_disc_names[0], &leaves)
                } else {
                    None
                };
                FastNodeKind::Union {
                    arms,
                    leaves,
                    top_disc_names,
                    single_disc,
                }
            }
            RTk::IsectN(arms) => {
                FastNodeKind::Isect(arms.iter().map(|a| self.compile_node(a)).collect())
            }
            RTk::Any => FastNodeKind::Any,
            _ => FastNodeKind::Other,
        };
        self.nodes[idx] = FastNode { kind, tail };
        idx
    }
}

impl CompiledFastPlan {
    fn fail_node(
        node: &FastNode,
        segs: &[Seg],
        msg: String,
        code: &str,
        diags: &mut Vec<FastDiag>,
    ) {
        if let Some(t) = &node.tail {
            diags.push(FastDiag {
                severity: IrSeverity::Error,
                id: t.id.clone(),
                message: t.message.clone(),
                segs: segs.to_vec(),
                code: "E4001".into(),
            });
        } else {
            diags.push(FastDiag {
                severity: IrSeverity::Error,
                id: None,
                message: msg,
                segs: segs.to_vec(),
                code: code.to_string(),
            });
        }
    }

    fn check_kind_matches(&self, raw: &CoreValue, idx: usize) -> bool {
        match &self.nodes[idx].kind {
            FastNodeKind::Prim(p) => match p {
                FastPrimKind::Int => matches!(raw, CoreValue::Int(_)),
                FastPrimKind::Float => matches!(raw, CoreValue::Float(_) | CoreValue::Int(_)),
                FastPrimKind::Bool => matches!(raw, CoreValue::Bool(_)),
                FastPrimKind::String => matches!(raw, CoreValue::Str(_)),
                FastPrimKind::Null => matches!(raw, CoreValue::Null),
                FastPrimKind::Other(_) => false,
            },
            FastNodeKind::Lit { val, .. } => match (val, raw) {
                (FastLitVal::Null, CoreValue::Null) => true,
                (FastLitVal::Bool(a), CoreValue::Bool(b)) => a == b,
                (FastLitVal::Str(a), CoreValue::Str(b)) => a == b,
                (FastLitVal::Int(a, _), CoreValue::Int(b)) => a == b,
                (FastLitVal::Float(_), CoreValue::Float(_) | CoreValue::Int(_)) => true,
                _ => false,
            },
            FastNodeKind::RangeInt { .. } => matches!(raw, CoreValue::Int(_)),
            FastNodeKind::RangeFloat { .. } => {
                matches!(raw, CoreValue::Float(_) | CoreValue::Int(_))
            }
            FastNodeKind::Pattern { .. } => matches!(raw, CoreValue::Str(_)),
            FastNodeKind::Arr { .. } => matches!(raw, CoreValue::Array(_)),
            FastNodeKind::Rec(_) | FastNodeKind::Map { .. } => matches!(raw, CoreValue::Object(_)),
            _ => true,
        }
    }

    fn route_single_disc_core(
        entries: &[(String, CoreValue)],
        sd: &FastSingleDisc,
    ) -> Option<usize> {
        match sd {
            FastSingleDisc::Str { field, map } => {
                if let Some((_, CoreValue::Str(mv))) =
                    entries.iter().rev().find(|(k, _)| k == field)
                {
                    return map.get(mv.as_str()).copied();
                }
                None
            }
            FastSingleDisc::Bool { field, map } => {
                if let Some((_, CoreValue::Bool(mv))) =
                    entries.iter().rev().find(|(k, _)| k == field)
                {
                    return map[usize::from(*mv)];
                }
                None
            }
            FastSingleDisc::Int { field, map, big } => {
                if let Some((_, CoreValue::Int(mv))) =
                    entries.iter().rev().find(|(k, _)| k == field)
                {
                    if let Ok(i) = i64::try_from(mv) {
                        return map.get(&i).copied();
                    }
                    return big.iter().find(|(b, _)| b == mv).map(|(_, p)| *p);
                }
                None
            }
        }
    }

    fn route_union_core(
        &self,
        entries: &[(String, CoreValue)],
        cands: &[&FastUnionLeaf],
        top_disc_names: &[String],
    ) -> Option<usize> {
        if cands.len() <= 1 {
            return cands.first().map(|l| l.plan);
        }
        let owned_names: Vec<String>;
        let disc_names: &[String] = if !top_disc_names.is_empty() {
            top_disc_names
        } else {
            let first = cands[0];
            owned_names = first
                .disc_sets
                .keys()
                .filter(|n| cands.iter().all(|l| l.disc_sets.contains_key(*n)))
                .cloned()
                .collect();
            &owned_names
        };
        for n in disc_names {
            let Some((_, mv)) = entries.iter().rev().find(|(k, _)| k == n) else {
                continue;
            };
            let kept: Vec<&FastUnionLeaf> = cands
                .iter()
                .copied()
                .filter(|l| {
                    l.disc_sets
                        .get(n.as_str())
                        .is_some_and(|vs| vs.iter().any(|v| fast_lit_eq_core(mv, v)))
                })
                .collect();
            if !kept.is_empty() && kept.len() < cands.len() {
                if let Some(hit) = self.route_union_core(entries, &kept, &[]) {
                    return Some(hit);
                }
            }
        }
        None
    }

    fn check_node(&self, raw: &CoreValue, idx: usize) -> bool {
        match &self.nodes[idx].kind {
            FastNodeKind::Prim(p) => match p {
                FastPrimKind::Int => matches!(raw, CoreValue::Int(_)),
                FastPrimKind::Float => match raw {
                    CoreValue::Float(f) => f.is_finite(),
                    CoreValue::Int(b) => bigint_to_exact_f64(b).is_some(),
                    _ => false,
                },
                FastPrimKind::Bool => matches!(raw, CoreValue::Bool(_)),
                FastPrimKind::String => matches!(raw, CoreValue::Str(_)),
                FastPrimKind::Null => matches!(raw, CoreValue::Null),
                FastPrimKind::Other(_) => false,
            },
            FastNodeKind::Lit { val, .. } => fast_lit_eq_core(raw, val),
            FastNodeKind::RangeInt {
                lo,
                hi,
                lo_i64,
                hi_i64,
                excl,
                ..
            } => {
                let CoreValue::Int(bv) = raw else {
                    return false;
                };
                if let (Some(li), Some(hi_val), Ok(iv)) = (lo_i64, hi_i64, i64::try_from(bv)) {
                    let ok_hi = if *excl { iv < *hi_val } else { iv <= *hi_val };
                    return iv >= *li && ok_hi;
                }
                let ok_hi = if *excl { bv < hi } else { bv <= hi };
                bv >= lo && ok_hi
            }
            FastNodeKind::RangeFloat { lo, hi, excl, .. } => {
                let nv = match raw {
                    CoreValue::Float(f) if f.is_finite() => Some(if *f == 0.0 { 0.0 } else { *f }),
                    CoreValue::Int(b) => bigint_to_exact_f64(b),
                    _ => None,
                };
                let Some(nv) = nv else {
                    return false;
                };
                let ok_hi = if *excl { nv < *hi } else { nv <= *hi };
                nv >= *lo && ok_hi
            }
            FastNodeKind::Pattern { re, .. } => {
                matches!(raw, CoreValue::Str(s) if re.is_match(s))
            }
            FastNodeKind::Arr { elem, lo, hi, .. } => {
                let CoreValue::Array(items) = raw else {
                    return false;
                };
                if let Some(l) = lo {
                    let n = items.len() as i64;
                    let h = hi.unwrap_or(i64::MAX);
                    if n < *l || n > h {
                        return false;
                    }
                }
                items.iter().all(|it| self.check_node(it, *elem))
            }
            FastNodeKind::Map { key, val } => {
                let CoreValue::Object(entries) = raw else {
                    return false;
                };
                for (k, v) in entries {
                    let k_cv = CoreValue::Str(k.clone());
                    if !self.check_node(&k_cv, *key) || !self.check_node(v, *val) {
                        return false;
                    }
                }
                true
            }
            FastNodeKind::Rec(rec) => {
                let CoreValue::Object(entries) = raw else {
                    return false;
                };
                if entries.len() > 24 || rec.members.len() > 24 {
                    let mut supplied: FxHashMap<&str, &CoreValue> = FxHashMap::default();
                    supplied.reserve(entries.len());
                    for (k, v) in entries {
                        if !rec.open && !rec.declared_set.contains(k.as_str()) {
                            return false;
                        }
                        supplied.insert(k.as_str(), v);
                    }
                    for mem in &rec.members {
                        let Some(raw_v) = supplied.get(mem.name.as_str()).copied() else {
                            if !mem.optional {
                                return false;
                            }
                            continue;
                        };
                        for &p in &mem.plans {
                            if !self.check_node(raw_v, p) {
                                return false;
                            }
                        }
                    }
                    return true;
                }
                let mut present_declared = 0usize;
                for mem in &rec.members {
                    if let Some((_, raw_v)) = entries.iter().rev().find(|(k, _)| k == &mem.name) {
                        present_declared += 1;
                        for &p in &mem.plans {
                            if !self.check_node(raw_v, p) {
                                return false;
                            }
                        }
                    } else if !mem.optional {
                        return false;
                    }
                }
                if rec.open || entries.len() == present_declared {
                    return true;
                }
                entries
                    .iter()
                    .all(|(k, _)| rec.declared_set.contains(k.as_str()))
            }
            FastNodeKind::Union {
                arms,
                leaves,
                top_disc_names,
                single_disc,
            } => {
                if let CoreValue::Object(entries) = raw {
                    if !leaves.is_empty() {
                        let hit = if let Some(sd) = single_disc {
                            Self::route_single_disc_core(entries, sd)
                        } else {
                            let leaf_refs: Vec<&FastUnionLeaf> = leaves.iter().collect();
                            self.route_union_core(entries, &leaf_refs, top_disc_names)
                        };
                        let Some(hit) = hit else {
                            return false;
                        };
                        return self.check_node(raw, hit);
                    }
                }
                for &arm in arms {
                    if self.check_kind_matches(raw, arm) {
                        return self.check_node(raw, arm);
                    }
                }
                false
            }
            FastNodeKind::Isect(arms) => arms.iter().all(|&a| self.check_node(raw, a)),
            FastNodeKind::Any => true,
            FastNodeKind::Other => false,
        }
    }

    fn check(&self, raw: &CoreValue) -> bool {
        self.check_node(raw, self.root)
    }

    fn validate_node(
        &self,
        raw: &CoreValue,
        idx: usize,
        segs: &mut Vec<Seg>,
        diags: &mut Vec<FastDiag>,
    ) -> Option<CoreValue> {
        let node = &self.nodes[idx];
        match &node.kind {
            FastNodeKind::Prim(p) => match p {
                FastPrimKind::Int => {
                    if let CoreValue::Int(b) = raw {
                        Some(CoreValue::Int(b.clone()))
                    } else {
                        Self::fail_node(node, segs, "expected int".into(), "E4001", diags);
                        None
                    }
                }
                FastPrimKind::Float => match raw {
                    CoreValue::Float(f) if f.is_finite() => {
                        Some(CoreValue::Float(if *f == 0.0 { 0.0 } else { *f }))
                    }
                    CoreValue::Int(b) => {
                        if let Some(f) = bigint_to_exact_f64(b) {
                            Some(CoreValue::Float(f))
                        } else {
                            Self::fail_node(node, segs, "expected float".into(), "E4001", diags);
                            None
                        }
                    }
                    _ => {
                        Self::fail_node(node, segs, "expected float".into(), "E4001", diags);
                        None
                    }
                },
                FastPrimKind::Bool => match raw {
                    CoreValue::Bool(b) => Some(CoreValue::Bool(*b)),
                    _ => {
                        Self::fail_node(node, segs, "expected bool".into(), "E4001", diags);
                        None
                    }
                },
                FastPrimKind::String => match raw {
                    CoreValue::Str(s) => Some(CoreValue::Str(s.clone())),
                    _ => {
                        Self::fail_node(node, segs, "expected string".into(), "E4001", diags);
                        None
                    }
                },
                FastPrimKind::Null => match raw {
                    CoreValue::Null => Some(CoreValue::Null),
                    _ => {
                        Self::fail_node(node, segs, "expected null".into(), "E4001", diags);
                        None
                    }
                },
                FastPrimKind::Other(other) => {
                    Self::fail_node(node, segs, format!("expected {other:?}"), "E4001", diags);
                    None
                }
            },
            FastNodeKind::Lit { val, fail_msg } => match (val, raw) {
                (FastLitVal::Null, CoreValue::Null) => Some(CoreValue::Null),
                (FastLitVal::Bool(a), CoreValue::Bool(b)) if a == b => Some(CoreValue::Bool(*b)),
                (FastLitVal::Str(a), CoreValue::Str(b)) if a == b => {
                    Some(CoreValue::Str(b.clone()))
                }
                (FastLitVal::Int(a, _), CoreValue::Int(b)) if a == b => {
                    Some(CoreValue::Int(b.clone()))
                }
                (FastLitVal::Float(a), CoreValue::Float(b)) if *b == *a => {
                    Some(CoreValue::Float(if *b == 0.0 { 0.0 } else { *b }))
                }
                (FastLitVal::Float(a), CoreValue::Int(b))
                    if bigint_to_exact_f64(b).is_some_and(|f| f == *a) =>
                {
                    Some(CoreValue::Float(if *a == 0.0 { 0.0 } else { *a }))
                }
                _ => {
                    Self::fail_node(node, segs, fail_msg.clone(), "E4001", diags);
                    None
                }
            },
            FastNodeKind::RangeInt {
                lo,
                hi,
                lo_i64,
                hi_i64,
                excl,
                fail_msg,
            } => {
                let CoreValue::Int(bv) = raw else {
                    Self::fail_node(node, segs, "expected int in range".into(), "E4001", diags);
                    return None;
                };
                let ok =
                    if let (Some(li), Some(hi_val), Ok(iv)) = (lo_i64, hi_i64, i64::try_from(bv)) {
                        iv >= *li && if *excl { iv < *hi_val } else { iv <= *hi_val }
                    } else {
                        bv >= lo && if *excl { bv < hi } else { bv <= hi }
                    };
                if ok {
                    Some(CoreValue::Int(bv.clone()))
                } else {
                    Self::fail_node(node, segs, fail_msg.clone(), "E4001", diags);
                    None
                }
            }
            FastNodeKind::RangeFloat {
                lo,
                hi,
                excl,
                fail_msg,
            } => {
                let nv = match raw {
                    CoreValue::Float(f) if f.is_finite() => Some(if *f == 0.0 { 0.0 } else { *f }),
                    CoreValue::Int(b) => bigint_to_exact_f64(b),
                    _ => None,
                };
                let Some(nv) = nv else {
                    Self::fail_node(node, segs, "expected float in range".into(), "E4001", diags);
                    return None;
                };
                let ok_hi = if *excl { nv < *hi } else { nv <= *hi };
                if nv >= *lo && ok_hi {
                    Some(CoreValue::Float(nv))
                } else {
                    Self::fail_node(node, segs, fail_msg.clone(), "E4001", diags);
                    None
                }
            }
            FastNodeKind::Pattern { re, fail_msg } => match raw {
                CoreValue::Str(s) if re.is_match(s) => Some(CoreValue::Str(s.clone())),
                _ => {
                    Self::fail_node(node, segs, fail_msg.clone(), "E4001", diags);
                    None
                }
            },
            FastNodeKind::Arr {
                elem,
                lo,
                hi,
                size_err_hi,
            } => {
                let CoreValue::Array(items) = raw else {
                    Self::fail_node(node, segs, "expected array".into(), "E4001", diags);
                    return None;
                };
                if let Some(l) = lo {
                    let n = items.len() as i64;
                    let h = hi.unwrap_or(i64::MAX);
                    if n < *l || n > h {
                        Self::fail_node(
                            node,
                            segs,
                            format!("array size {n} outside {l}..{size_err_hi}"),
                            "E4001",
                            diags,
                        );
                        return None;
                    }
                }
                let mut out = Vec::with_capacity(items.len());
                segs.push(Seg::Idx(0));
                let depth = segs.len() - 1;
                for (i, item) in items.iter().enumerate() {
                    segs[depth] = Seg::Idx(i);
                    if let Some(v) = self.validate_node(item, *elem, segs, diags) {
                        out.push(v);
                    }
                }
                segs.pop();
                Some(CoreValue::Array(out))
            }
            FastNodeKind::Map { key, val } => {
                let CoreValue::Object(entries) = raw else {
                    Self::fail_node(node, segs, "expected map".into(), "E4001", diags);
                    return None;
                };
                let key_is_any_str = matches!(
                    self.nodes[*key].kind,
                    FastNodeKind::Prim(FastPrimKind::String) | FastNodeKind::Any
                );
                let mut out = Vec::with_capacity(entries.len());
                for (k, v) in entries {
                    if !key_is_any_str {
                        let k_cv = CoreValue::Str(k.clone());
                        if self.validate_node(&k_cv, *key, segs, diags).is_none() {
                            continue;
                        }
                    }
                    segs.push(Seg::Key(Rc::from(k.as_str())));
                    if let Some(mv) = self.validate_node(v, *val, segs, diags) {
                        out.push((k.clone(), mv));
                    }
                    segs.pop();
                }
                Some(CoreValue::Object(out))
            }
            FastNodeKind::Rec(rec) => {
                let CoreValue::Object(entries) = raw else {
                    diags.push(FastDiag {
                        severity: IrSeverity::Error,
                        id: None,
                        message: "expected record".into(),
                        segs: segs.clone(),
                        code: "E4001".into(),
                    });
                    return None;
                };
                let mut raw_slots: Vec<Option<&CoreValue>> = vec![None; rec.members.len()];
                let mut order: Vec<isize> = Vec::with_capacity(entries.len());
                for (ei, (k, v)) in entries.iter().enumerate() {
                    if let Some(&mi) = rec.member_index.get(k.as_str()) {
                        if raw_slots[mi].is_none() {
                            order.push(mi as isize);
                        }
                        raw_slots[mi] = Some(v);
                    } else if rec.open {
                        order.push(-1 - (ei as isize));
                    } else {
                        segs.push(Seg::Name(Rc::from(k.as_str())));
                        diags.push(FastDiag {
                            severity: IrSeverity::Error,
                            id: None,
                            message: format!(
                                "undeclared member {k} on closed record{}",
                                rec.closed_suffix
                            ),
                            segs: segs.clone(),
                            code: "E4003".into(),
                        });
                        segs.pop();
                    }
                }
                let mut val_slots: Vec<Option<CoreValue>> = vec![None; rec.members.len()];
                for (mi, mem) in rec.members.iter().enumerate() {
                    let Some(raw_v) = raw_slots[mi] else {
                        if !mem.optional {
                            segs.push(Seg::Name(Rc::from(mem.name.as_str())));
                            diags.push(FastDiag {
                                severity: IrSeverity::Error,
                                id: None,
                                message: format!("required member {} missing", mem.name),
                                segs: segs.clone(),
                                code: "E4002".into(),
                            });
                            segs.pop();
                        }
                        continue;
                    };
                    segs.push(Seg::Name(Rc::from(mem.name.as_str())));
                    let res_v = if mem.plans.len() == 1 {
                        self.validate_node(raw_v, mem.plans[0], segs, diags)
                    } else {
                        let mut cur = raw_v.clone();
                        let mut ok = true;
                        for &p in &mem.plans {
                            if let Some(v) = self.validate_node(&cur, p, segs, diags) {
                                cur = v;
                            } else {
                                ok = false;
                                break;
                            }
                        }
                        ok.then_some(cur)
                    };
                    segs.pop();
                    val_slots[mi] = res_v;
                }
                let mut out = Vec::with_capacity(entries.len());
                for tag in order {
                    if tag >= 0 {
                        let mi = tag as usize;
                        if let Some(v) = val_slots[mi].take() {
                            out.push((rec.members[mi].name.clone(), v));
                        }
                    } else {
                        let ei = (-1 - tag) as usize;
                        out.push(entries[ei].clone());
                    }
                }
                Some(CoreValue::Object(out))
            }
            FastNodeKind::Union {
                arms,
                leaves,
                top_disc_names,
                single_disc,
            } => {
                if let CoreValue::Object(entries) = raw {
                    if !leaves.is_empty() {
                        let hit = if let Some(sd) = single_disc {
                            Self::route_single_disc_core(entries, sd)
                        } else {
                            let leaf_refs: Vec<&FastUnionLeaf> = leaves.iter().collect();
                            self.route_union_core(entries, &leaf_refs, top_disc_names)
                        };
                        if let Some(hit) = hit {
                            return self.validate_node(raw, hit, segs, diags);
                        }
                        Self::fail_node(
                            node,
                            segs,
                            "no union arm matches discriminant".into(),
                            "E4001",
                            diags,
                        );
                        return None;
                    }
                }
                for &arm in arms {
                    if self.check_kind_matches(raw, arm) {
                        return self.validate_node(raw, arm, segs, diags);
                    }
                }
                Self::fail_node(node, segs, "no union arm matches".into(), "E4001", diags);
                None
            }
            FastNodeKind::Isect(arms) => {
                let mut out = raw.clone();
                for &arm in arms {
                    out = self.validate_node(raw, arm, segs, diags)?;
                }
                Some(out)
            }
            FastNodeKind::Any => Some(raw.clone()),
            FastNodeKind::Other => {
                Self::fail_node(node, segs, "unsupported fast type".into(), "E4001", diags);
                None
            }
        }
    }

    fn validate(&self, raw: &CoreValue, diags: &mut Vec<FastDiag>) -> Option<CoreValue> {
        let mut segs = Vec::with_capacity(8);
        self.validate_node(raw, self.root, &mut segs, diags)
    }
}

#[cfg(feature = "serde")]
fn serde_lit_eq(mv: &serde_json::Value, target: &FastLitVal) -> bool {
    match (target, mv) {
        (FastLitVal::Null, serde_json::Value::Null) => true,
        (FastLitVal::Bool(a), serde_json::Value::Bool(b)) => a == b,
        (FastLitVal::Str(a), serde_json::Value::String(b)) => a == b,
        (FastLitVal::Int(a, small), serde_json::Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                return small.is_some_and(|si| si == i);
            }
            if let Some(u) = n.as_u64() {
                return *a == BigInt::from(u);
            }
            false
        }
        (FastLitVal::Float(a), serde_json::Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                let f = i as f64;
                return f.is_finite() && f == *a;
            }
            if let Some(u) = n.as_u64() {
                let f = u as f64;
                return f.is_finite() && f == *a;
            }
            n.as_f64().is_some_and(|f| f.is_finite() && f == *a)
        }
        _ => false,
    }
}

#[cfg(feature = "serde")]
impl CompiledFastPlan {
    fn check_serde_kind_matches(&self, raw: &serde_json::Value, idx: usize) -> bool {
        match &self.nodes[idx].kind {
            FastNodeKind::Prim(p) => match p {
                FastPrimKind::Int => {
                    matches!(raw, serde_json::Value::Number(n) if n.is_i64() || n.is_u64())
                }
                FastPrimKind::Float => matches!(raw, serde_json::Value::Number(_)),
                FastPrimKind::Bool => matches!(raw, serde_json::Value::Bool(_)),
                FastPrimKind::String => matches!(raw, serde_json::Value::String(_)),
                FastPrimKind::Null => matches!(raw, serde_json::Value::Null),
                FastPrimKind::Other(_) => false,
            },
            FastNodeKind::Lit { val, .. } => match (val, raw) {
                (FastLitVal::Null, serde_json::Value::Null) => true,
                (FastLitVal::Bool(a), serde_json::Value::Bool(b)) => a == b,
                (FastLitVal::Str(a), serde_json::Value::String(b)) => a == b,
                (FastLitVal::Int(_, _), serde_json::Value::Number(n)) => n.is_i64() || n.is_u64(),
                (FastLitVal::Float(_), serde_json::Value::Number(_)) => true,
                _ => false,
            },
            FastNodeKind::RangeInt { .. } => {
                matches!(raw, serde_json::Value::Number(n) if n.is_i64() || n.is_u64())
            }
            FastNodeKind::RangeFloat { .. } => matches!(raw, serde_json::Value::Number(_)),
            FastNodeKind::Pattern { .. } => matches!(raw, serde_json::Value::String(_)),
            FastNodeKind::Arr { .. } => matches!(raw, serde_json::Value::Array(_)),
            FastNodeKind::Rec(_) | FastNodeKind::Map { .. } => {
                matches!(raw, serde_json::Value::Object(_))
            }
            _ => true,
        }
    }

    fn route_single_disc_serde(
        map: &serde_json::Map<String, serde_json::Value>,
        sd: &FastSingleDisc,
    ) -> Option<usize> {
        match sd {
            FastSingleDisc::Str { field, map: sm } => {
                if let Some(serde_json::Value::String(mv)) = map.get(field) {
                    return sm.get(mv.as_str()).copied();
                }
                None
            }
            FastSingleDisc::Bool { field, map: bm } => {
                if let Some(serde_json::Value::Bool(mv)) = map.get(field) {
                    return bm[usize::from(*mv)];
                }
                None
            }
            FastSingleDisc::Int {
                field,
                map: im,
                big,
            } => {
                if let Some(serde_json::Value::Number(n)) = map.get(field) {
                    if let Some(i) = n.as_i64() {
                        return im.get(&i).copied();
                    }
                    if let Some(u) = n.as_u64() {
                        let ub = BigInt::from(u);
                        return big.iter().find(|(b, _)| *b == ub).map(|(_, p)| *p);
                    }
                }
                None
            }
        }
    }

    fn route_union_serde(
        &self,
        map: &serde_json::Map<String, serde_json::Value>,
        cands: &[&FastUnionLeaf],
        top_disc_names: &[String],
    ) -> Option<usize> {
        if cands.len() <= 1 {
            return cands.first().map(|l| l.plan);
        }
        let owned_names: Vec<String>;
        let disc_names: &[String] = if !top_disc_names.is_empty() {
            top_disc_names
        } else {
            let first = cands[0];
            owned_names = first
                .disc_sets
                .keys()
                .filter(|n| cands.iter().all(|l| l.disc_sets.contains_key(*n)))
                .cloned()
                .collect();
            &owned_names
        };
        for n in disc_names {
            let Some(mv) = map.get(n.as_str()) else {
                continue;
            };
            let kept: Vec<&FastUnionLeaf> = cands
                .iter()
                .copied()
                .filter(|l| {
                    l.disc_sets
                        .get(n.as_str())
                        .is_some_and(|vs| vs.iter().any(|v| serde_lit_eq(mv, v)))
                })
                .collect();
            if !kept.is_empty() && kept.len() < cands.len() {
                if let Some(hit) = self.route_union_serde(map, &kept, &[]) {
                    return Some(hit);
                }
            }
        }
        None
    }

    fn check_serde_node(&self, raw: &serde_json::Value, idx: usize) -> bool {
        match &self.nodes[idx].kind {
            FastNodeKind::Prim(p) => match p {
                FastPrimKind::Int => {
                    matches!(raw, serde_json::Value::Number(n) if n.is_i64() || n.is_u64())
                }
                FastPrimKind::Float => match raw {
                    serde_json::Value::Number(n) => n.as_f64().is_some_and(f64::is_finite),
                    _ => false,
                },
                FastPrimKind::Bool => matches!(raw, serde_json::Value::Bool(_)),
                FastPrimKind::String => matches!(raw, serde_json::Value::String(_)),
                FastPrimKind::Null => matches!(raw, serde_json::Value::Null),
                FastPrimKind::Other(_) => false,
            },
            FastNodeKind::Lit { val, .. } => serde_lit_eq(raw, val),
            FastNodeKind::RangeInt {
                lo,
                hi,
                lo_i64,
                hi_i64,
                excl,
                ..
            } => {
                let serde_json::Value::Number(n) = raw else {
                    return false;
                };
                if let Some(iv) = n.as_i64() {
                    if let (Some(li), Some(hi_val)) = (lo_i64, hi_i64) {
                        let ok_hi = if *excl { iv < *hi_val } else { iv <= *hi_val };
                        return iv >= *li && ok_hi;
                    }
                    let bv = BigInt::from(iv);
                    let ok_hi = if *excl { bv < *hi } else { bv <= *hi };
                    return bv >= *lo && ok_hi;
                }
                if let Some(u) = n.as_u64() {
                    let bv = BigInt::from(u);
                    let ok_hi = if *excl { bv < *hi } else { bv <= *hi };
                    return bv >= *lo && ok_hi;
                }
                false
            }
            FastNodeKind::RangeFloat { lo, hi, excl, .. } => {
                let serde_json::Value::Number(n) = raw else {
                    return false;
                };
                let Some(f) = n.as_f64().filter(|f| f.is_finite()) else {
                    return false;
                };
                let nv = if f == 0.0 { 0.0 } else { f };
                let ok_hi = if *excl { nv < *hi } else { nv <= *hi };
                nv >= *lo && ok_hi
            }
            FastNodeKind::Pattern { re, .. } => {
                matches!(raw, serde_json::Value::String(s) if re.is_match(s))
            }
            FastNodeKind::Arr { elem, lo, hi, .. } => {
                let serde_json::Value::Array(items) = raw else {
                    return false;
                };
                if let Some(l) = lo {
                    let n = items.len() as i64;
                    let h = hi.unwrap_or(i64::MAX);
                    if n < *l || n > h {
                        return false;
                    }
                }
                items.iter().all(|it| self.check_serde_node(it, *elem))
            }
            FastNodeKind::Map { key, val } => {
                let serde_json::Value::Object(map) = raw else {
                    return false;
                };
                for (k, v) in map {
                    let k_ok = match &self.nodes[*key].kind {
                        FastNodeKind::Prim(FastPrimKind::String) | FastNodeKind::Any => true,
                        FastNodeKind::Pattern { re, .. } => re.is_match(k),
                        FastNodeKind::Lit {
                            val: FastLitVal::Str(a),
                            ..
                        } => a == k,
                        _ => {
                            let kv = serde_json::Value::String(k.clone());
                            self.check_serde_node(&kv, *key)
                        }
                    };
                    if !k_ok || !self.check_serde_node(v, *val) {
                        return false;
                    }
                }
                true
            }
            FastNodeKind::Rec(rec) => {
                let serde_json::Value::Object(map) = raw else {
                    return false;
                };
                let mut present_declared = 0usize;
                for mem in &rec.members {
                    if let Some(v) = map.get(&mem.name) {
                        present_declared += 1;
                        for &p in &mem.plans {
                            if !self.check_serde_node(v, p) {
                                return false;
                            }
                        }
                    } else if !mem.optional {
                        return false;
                    }
                }
                rec.open || map.len() == present_declared
            }
            FastNodeKind::Union {
                arms,
                leaves,
                top_disc_names,
                single_disc,
            } => {
                if let serde_json::Value::Object(map) = raw {
                    if !leaves.is_empty() {
                        let hit = if let Some(sd) = single_disc {
                            Self::route_single_disc_serde(map, sd)
                        } else {
                            let leaf_refs: Vec<&FastUnionLeaf> = leaves.iter().collect();
                            self.route_union_serde(map, &leaf_refs, top_disc_names)
                        };
                        let Some(hit) = hit else {
                            return false;
                        };
                        return self.check_serde_node(raw, hit);
                    }
                }
                for &arm in arms {
                    if self.check_serde_kind_matches(raw, arm) {
                        return self.check_serde_node(raw, arm);
                    }
                }
                false
            }
            FastNodeKind::Isect(arms) => arms.iter().all(|&a| self.check_serde_node(raw, a)),
            FastNodeKind::Any => true,
            FastNodeKind::Other => false,
        }
    }

    fn check_serde(&self, raw: &serde_json::Value) -> bool {
        self.check_serde_node(raw, self.root)
    }

    fn normalize_serde_node(&self, raw: &serde_json::Value, idx: usize) -> serde_json::Value {
        match &self.nodes[idx].kind {
            FastNodeKind::Prim(FastPrimKind::Float)
            | FastNodeKind::RangeFloat { .. }
            | FastNodeKind::Lit {
                val: FastLitVal::Float(_),
                ..
            } => {
                if let serde_json::Value::Number(n) = raw {
                    if let Some(f) = n.as_f64() {
                        let nf = if f == 0.0 { 0.0 } else { f };
                        if let Some(num) = serde_json::Number::from_f64(nf) {
                            return serde_json::Value::Number(num);
                        }
                    }
                }
                raw.clone()
            }
            FastNodeKind::Arr { elem, .. } => {
                if let serde_json::Value::Array(items) = raw {
                    serde_json::Value::Array(
                        items
                            .iter()
                            .map(|it| self.normalize_serde_node(it, *elem))
                            .collect(),
                    )
                } else {
                    raw.clone()
                }
            }
            FastNodeKind::Map { val, .. } => {
                if let serde_json::Value::Object(map) = raw {
                    let mut out = serde_json::Map::with_capacity(map.len());
                    for (k, v) in map {
                        out.insert(k.clone(), self.normalize_serde_node(v, *val));
                    }
                    serde_json::Value::Object(out)
                } else {
                    raw.clone()
                }
            }
            FastNodeKind::Rec(rec) => {
                if let serde_json::Value::Object(map) = raw {
                    let mut out = serde_json::Map::with_capacity(map.len());
                    for (k, v) in map {
                        if !rec.declared_set.contains(k.as_str()) && rec.open {
                            out.insert(k.clone(), v.clone());
                        }
                    }
                    for mem in &rec.members {
                        if let Some(v) = map.get(&mem.name) {
                            let mut cur = v.clone();
                            for &p in &mem.plans {
                                cur = self.normalize_serde_node(&cur, p);
                            }
                            out.insert(mem.name.clone(), cur);
                        }
                    }
                    serde_json::Value::Object(out)
                } else {
                    raw.clone()
                }
            }
            FastNodeKind::Union {
                arms,
                leaves,
                top_disc_names,
                single_disc,
            } => {
                if let serde_json::Value::Object(map) = raw {
                    if !leaves.is_empty() {
                        let hit = if let Some(sd) = single_disc {
                            Self::route_single_disc_serde(map, sd)
                        } else {
                            let leaf_refs: Vec<&FastUnionLeaf> = leaves.iter().collect();
                            self.route_union_serde(map, &leaf_refs, top_disc_names)
                        };
                        if let Some(hit) = hit {
                            return self.normalize_serde_node(raw, hit);
                        }
                    }
                }
                for &arm in arms {
                    if self.check_serde_kind_matches(raw, arm) {
                        return self.normalize_serde_node(raw, arm);
                    }
                }
                raw.clone()
            }
            FastNodeKind::Isect(arms) => {
                if let Some(&last) = arms.last() {
                    self.normalize_serde_node(raw, last)
                } else {
                    raw.clone()
                }
            }
            _ => raw.clone(),
        }
    }

    fn normalize_serde(&self, raw: &serde_json::Value) -> serde_json::Value {
        self.normalize_serde_node(raw, self.root)
    }

    fn validate_serde_node(
        &self,
        raw: &serde_json::Value,
        idx: usize,
        segs: &mut Vec<Seg>,
        diags: &mut Vec<FastDiag>,
    ) -> Option<serde_json::Value> {
        let node = &self.nodes[idx];
        match &node.kind {
            FastNodeKind::Prim(p) => match p {
                FastPrimKind::Int => match raw {
                    serde_json::Value::Number(n) if n.is_i64() || n.is_u64() => Some(raw.clone()),
                    _ => {
                        Self::fail_node(node, segs, "expected int".into(), "E4001", diags);
                        None
                    }
                },
                FastPrimKind::Float => {
                    if let serde_json::Value::Number(n) = raw {
                        if let Some(f) = n.as_f64().filter(|f| f.is_finite()) {
                            let nf = if f == 0.0 { 0.0 } else { f };
                            if let Some(num) = serde_json::Number::from_f64(nf) {
                                return Some(serde_json::Value::Number(num));
                            }
                        }
                    }
                    Self::fail_node(node, segs, "expected float".into(), "E4001", diags);
                    None
                }
                FastPrimKind::Bool => match raw {
                    serde_json::Value::Bool(b) => Some(serde_json::Value::Bool(*b)),
                    _ => {
                        Self::fail_node(node, segs, "expected bool".into(), "E4001", diags);
                        None
                    }
                },
                FastPrimKind::String => match raw {
                    serde_json::Value::String(s) => Some(serde_json::Value::String(s.clone())),
                    _ => {
                        Self::fail_node(node, segs, "expected string".into(), "E4001", diags);
                        None
                    }
                },
                FastPrimKind::Null => match raw {
                    serde_json::Value::Null => Some(serde_json::Value::Null),
                    _ => {
                        Self::fail_node(node, segs, "expected null".into(), "E4001", diags);
                        None
                    }
                },
                FastPrimKind::Other(other) => {
                    Self::fail_node(node, segs, format!("expected {other:?}"), "E4001", diags);
                    None
                }
            },
            FastNodeKind::Lit { val, fail_msg } => {
                if serde_lit_eq(raw, val) {
                    if let FastLitVal::Float(a) = val {
                        let nf = if *a == 0.0 { 0.0 } else { *a };
                        if let Some(num) = serde_json::Number::from_f64(nf) {
                            return Some(serde_json::Value::Number(num));
                        }
                    }
                    Some(raw.clone())
                } else {
                    Self::fail_node(node, segs, fail_msg.clone(), "E4001", diags);
                    None
                }
            }
            FastNodeKind::RangeInt {
                lo,
                hi,
                lo_i64,
                hi_i64,
                excl,
                fail_msg,
            } => {
                let serde_json::Value::Number(n) = raw else {
                    Self::fail_node(node, segs, "expected int in range".into(), "E4001", diags);
                    return None;
                };
                let ok = if let Some(iv) = n.as_i64() {
                    if let (Some(li), Some(hi_val)) = (lo_i64, hi_i64) {
                        iv >= *li && if *excl { iv < *hi_val } else { iv <= *hi_val }
                    } else {
                        let bv = BigInt::from(iv);
                        bv >= *lo && if *excl { bv < *hi } else { bv <= *hi }
                    }
                } else if let Some(u) = n.as_u64() {
                    let bv = BigInt::from(u);
                    bv >= *lo && if *excl { bv < *hi } else { bv <= *hi }
                } else {
                    Self::fail_node(node, segs, "expected int in range".into(), "E4001", diags);
                    return None;
                };
                if ok {
                    Some(raw.clone())
                } else {
                    Self::fail_node(node, segs, fail_msg.clone(), "E4001", diags);
                    None
                }
            }
            FastNodeKind::RangeFloat {
                lo,
                hi,
                excl,
                fail_msg,
            } => {
                let serde_json::Value::Number(n) = raw else {
                    Self::fail_node(node, segs, "expected float in range".into(), "E4001", diags);
                    return None;
                };
                let Some(f) = n.as_f64().filter(|f| f.is_finite()) else {
                    Self::fail_node(node, segs, "expected float in range".into(), "E4001", diags);
                    return None;
                };
                let nv = if f == 0.0 { 0.0 } else { f };
                let ok_hi = if *excl { nv < *hi } else { nv <= *hi };
                if nv >= *lo && ok_hi {
                    Some(
                        serde_json::Number::from_f64(nv)
                            .map(serde_json::Value::Number)
                            .unwrap_or_else(|| raw.clone()),
                    )
                } else {
                    Self::fail_node(node, segs, fail_msg.clone(), "E4001", diags);
                    None
                }
            }
            FastNodeKind::Pattern { re, fail_msg } => match raw {
                serde_json::Value::String(s) if re.is_match(s) => Some(raw.clone()),
                _ => {
                    Self::fail_node(node, segs, fail_msg.clone(), "E4001", diags);
                    None
                }
            },
            FastNodeKind::Arr {
                elem,
                lo,
                hi,
                size_err_hi,
            } => {
                let serde_json::Value::Array(items) = raw else {
                    Self::fail_node(node, segs, "expected array".into(), "E4001", diags);
                    return None;
                };
                if let Some(l) = lo {
                    let n = items.len() as i64;
                    let h = hi.unwrap_or(i64::MAX);
                    if n < *l || n > h {
                        Self::fail_node(
                            node,
                            segs,
                            format!("array size {n} outside {l}..{size_err_hi}"),
                            "E4001",
                            diags,
                        );
                        return None;
                    }
                }
                let mut out = Vec::with_capacity(items.len());
                segs.push(Seg::Idx(0));
                let depth = segs.len() - 1;
                for (i, item) in items.iter().enumerate() {
                    segs[depth] = Seg::Idx(i);
                    if let Some(v) = self.validate_serde_node(item, *elem, segs, diags) {
                        out.push(v);
                    }
                }
                segs.pop();
                Some(serde_json::Value::Array(out))
            }
            FastNodeKind::Map { key, val } => {
                let serde_json::Value::Object(map) = raw else {
                    Self::fail_node(node, segs, "expected map".into(), "E4001", diags);
                    return None;
                };
                let key_is_any_str = matches!(
                    self.nodes[*key].kind,
                    FastNodeKind::Prim(FastPrimKind::String) | FastNodeKind::Any
                );
                let mut out = serde_json::Map::with_capacity(map.len());
                for (k, v) in map {
                    if !key_is_any_str {
                        let k_sv = serde_json::Value::String(k.clone());
                        if self.validate_serde_node(&k_sv, *key, segs, diags).is_none() {
                            continue;
                        }
                    }
                    segs.push(Seg::Key(Rc::from(k.as_str())));
                    if let Some(mv) = self.validate_serde_node(v, *val, segs, diags) {
                        out.insert(k.clone(), mv);
                    }
                    segs.pop();
                }
                Some(serde_json::Value::Object(out))
            }
            FastNodeKind::Rec(rec) => {
                let serde_json::Value::Object(map) = raw else {
                    diags.push(FastDiag {
                        severity: IrSeverity::Error,
                        id: None,
                        message: "expected record".into(),
                        segs: segs.clone(),
                        code: "E4001".into(),
                    });
                    return None;
                };
                let mut out = serde_json::Map::with_capacity(map.len());
                if rec.open {
                    for (k, v) in map {
                        if !rec.declared_set.contains(k.as_str()) {
                            out.insert(k.clone(), v.clone());
                        }
                    }
                }
                let mut present_declared = 0usize;
                for mem in &rec.members {
                    let Some(raw_v) = map.get(&mem.name) else {
                        if !mem.optional {
                            segs.push(Seg::Name(Rc::from(mem.name.as_str())));
                            diags.push(FastDiag {
                                severity: IrSeverity::Error,
                                id: None,
                                message: format!("required member {} missing", mem.name),
                                segs: segs.clone(),
                                code: "E4002".into(),
                            });
                            segs.pop();
                        }
                        continue;
                    };
                    present_declared += 1;
                    segs.push(Seg::Name(Rc::from(mem.name.as_str())));
                    let res_v = if mem.plans.len() == 1 {
                        self.validate_serde_node(raw_v, mem.plans[0], segs, diags)
                    } else {
                        let mut cur = raw_v.clone();
                        let mut ok = true;
                        for &p in &mem.plans {
                            if let Some(v) = self.validate_serde_node(&cur, p, segs, diags) {
                                cur = v;
                            } else {
                                ok = false;
                                break;
                            }
                        }
                        ok.then_some(cur)
                    };
                    segs.pop();
                    if let Some(v) = res_v {
                        out.insert(mem.name.clone(), v);
                    }
                }
                if !rec.open && map.len() != present_declared {
                    for (k, _) in map {
                        if !rec.declared_set.contains(k.as_str()) {
                            segs.push(Seg::Name(Rc::from(k.as_str())));
                            diags.push(FastDiag {
                                severity: IrSeverity::Error,
                                id: None,
                                message: format!(
                                    "undeclared member {k} on closed record{}",
                                    rec.closed_suffix
                                ),
                                segs: segs.clone(),
                                code: "E4003".into(),
                            });
                            segs.pop();
                        }
                    }
                }
                Some(serde_json::Value::Object(out))
            }
            FastNodeKind::Union {
                arms,
                leaves,
                top_disc_names,
                single_disc,
            } => {
                if let serde_json::Value::Object(map) = raw {
                    if !leaves.is_empty() {
                        let hit = if let Some(sd) = single_disc {
                            Self::route_single_disc_serde(map, sd)
                        } else {
                            let leaf_refs: Vec<&FastUnionLeaf> = leaves.iter().collect();
                            self.route_union_serde(map, &leaf_refs, top_disc_names)
                        };
                        if let Some(hit) = hit {
                            return self.validate_serde_node(raw, hit, segs, diags);
                        }
                        Self::fail_node(
                            node,
                            segs,
                            "no union arm matches discriminant".into(),
                            "E4001",
                            diags,
                        );
                        return None;
                    }
                }
                for &arm in arms {
                    if self.check_serde_kind_matches(raw, arm) {
                        return self.validate_serde_node(raw, arm, segs, diags);
                    }
                }
                Self::fail_node(node, segs, "no union arm matches".into(), "E4001", diags);
                None
            }
            FastNodeKind::Isect(arms) => {
                let mut out = raw.clone();
                for &arm in arms {
                    out = self.validate_serde_node(raw, arm, segs, diags)?;
                }
                Some(out)
            }
            FastNodeKind::Any => Some(raw.clone()),
            FastNodeKind::Other => {
                Self::fail_node(node, segs, "unsupported fast type".into(), "E4001", diags);
                None
            }
        }
    }

    fn validate_serde(
        &self,
        raw: &serde_json::Value,
        diags: &mut Vec<FastDiag>,
    ) -> Option<serde_json::Value> {
        let mut segs = Vec::with_capacity(8);
        self.validate_serde_node(raw, self.root, &mut segs, diags)
    }
}

fn fast_diags_to_issues(
    mut fast_diags: Vec<FastDiag>,
) -> (Vec<SchemaIssue>, Vec<SchemaIssue>, bool) {
    if fast_diags.is_empty() {
        return (Vec::new(), Vec::new(), false);
    }
    if fast_diags.len() > 1 {
        fast_diags.sort_by(|a, b| {
            cmp_path(&a.segs, &b.segs).then_with(|| {
                a.id.as_deref()
                    .unwrap_or("")
                    .cmp(b.id.as_deref().unwrap_or(""))
            })
        });
    }
    let root_seg = Seg::Name(Rc::from("$"));
    let mut issues = Vec::with_capacity(fast_diags.len());
    let mut has_error = false;
    let mut warn_count = 0usize;
    for d in fast_diags {
        if d.severity == IrSeverity::Error {
            has_error = true;
        } else {
            warn_count += 1;
        }
        let path: Vec<PathSeg> = d
            .segs
            .iter()
            .map(|s| match s {
                Seg::Idx(i) => PathSeg::Index(*i),
                Seg::Name(n) | Seg::Key(n) => PathSeg::Key(n.to_string()),
            })
            .collect();
        let decl_path = if d.segs.is_empty() {
            "$".to_string()
        } else {
            path_str_iter(std::iter::once(&root_seg).chain(d.segs.iter()), None)
        };
        issues.push(SchemaIssue {
            code: Some(d.code),
            id: d.id,
            severity: d.severity,
            message: d.message,
            path,
            decl_path,
        });
    }
    let warnings = if warn_count == 0 {
        Vec::new()
    } else if warn_count == issues.len() {
        issues.clone()
    } else {
        issues
            .iter()
            .filter(|i| i.severity != IrSeverity::Error)
            .cloned()
            .collect()
    };
    (issues, warnings, has_error)
}

// ---------------- CompiledRelPlan (Relational & Constraint Fast Path) ----------------

#[derive(Clone, Copy)]
enum RelBinOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Add,
    Sub,
    Mul,
    And,
    Or,
}

#[derive(Clone, Copy)]
enum RelUnOp {
    Not,
    Neg,
}

#[derive(Clone)]
enum RelLitVal {
    Null,
    Bool(bool),
    Str(String),
    IntSmall(i64),
    IntBig(BigInt),
    Float(f64),
}

#[derive(Clone)]
enum RelExpr {
    Lit(RelLitVal),
    This,
    Parent,
    Root,
    Key,
    Path,
    Slot(usize),
    Member {
        x: Box<RelExpr>,
        name: String,
        safe: bool,
    },
    Tpl {
        strs: Vec<String>,
        exprs: Vec<RelExpr>,
    },
    If {
        c: Box<RelExpr>,
        t: Box<RelExpr>,
        f: Box<RelExpr>,
    },
    Un {
        op: RelUnOp,
        x: Box<RelExpr>,
    },
    Bin {
        op: RelBinOp,
        l: Box<RelExpr>,
        r: Box<RelExpr>,
    },
    RefCount(usize),
    ArrCount(Box<RelExpr>),
}

#[derive(Clone)]
enum RelCompiledDiag {
    DefaultName(String),
    Tpl {
        severity: IrSeverity,
        strs: Vec<String>,
        exprs: Vec<RelExpr>,
    },
}

#[derive(Clone)]
struct RelAssertRule {
    id: String,
    cond: RelExpr,
    diag: RelCompiledDiag,
}

#[derive(Clone)]
enum RelRule {
    Assert(RelAssertRule),
    When {
        cond: RelExpr,
        asserts: Vec<RelAssertRule>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RelSlotKind {
    Req,
    Opt,
    Dflt,
    Der,
}

#[derive(Clone)]
struct RelSlotDesc {
    name: String,
    kind: RelSlotKind,
    node: usize,
    dflt_expr: Option<RelExpr>,
    der_expr: Option<RelExpr>,
}

#[derive(Clone)]
struct RelOutboundEdge {
    slot_idx: usize,
    edge_idx: usize,
}

#[derive(Clone)]
struct RelRecPlan {
    name: Option<String>,
    open: bool,
    closed_suffix: String,
    slot_by_name: FxHashMap<String, usize>,
    slots: Vec<RelSlotDesc>,
    dflt_indices: Vec<usize>,
    der_indices: Vec<usize>,
    rules: Vec<RelRule>,
    outbound_edges: Vec<RelOutboundEdge>,
    has_container_slots: bool,
}

#[derive(Clone)]
enum RelNodeKind {
    Leaf(usize),
    Ref {
        allowed_recs: Vec<bool>,
    },
    Arr {
        elem: usize,
        lo: Option<i64>,
        hi: Option<i64>,
        size_err_hi: i64,
    },
    Map {
        key_leaf: usize,
        val: usize,
    },
    Rec(usize),
}

#[derive(Clone)]
struct RelNode {
    kind: RelNodeKind,
    tail: Option<FastTail>,
}

struct CompiledRelPlan {
    leaf_plan: CompiledFastPlan,
    nodes: Vec<RelNode>,
    root: usize,
    recs: Vec<RelRecPlan>,
    num_edges: usize,
    any_rec_has_behavior: bool,
}

struct RelCompiler {
    leaf_compiler: FastCompiler,
    nodes: Vec<RelNode>,
    recs: Vec<RelRecPlan>,
    rec_rts: Vec<RT>,
    rec_memo: FxHashMap<usize, usize>,
    ref_fixups: Vec<(usize, RT)>,
    edge_index_map: FxHashMap<(String, String), usize>,
}

fn compile_rel_template(
    parts: &[TPart],
    rec: &RelRecPlan,
    allow_referrers: bool,
    edge_index_map: &mut FxHashMap<(String, String), usize>,
    locals: &FxHashMap<String, RelExpr>,
) -> Option<(Vec<String>, Vec<RelExpr>)> {
    let mut strs = Vec::new();
    let mut exprs = Vec::new();
    let mut acc = String::new();
    for p in parts {
        match p {
            TPart::Text(s) => acc.push_str(s),
            TPart::Expr(ex) => {
                let ce = compile_rel_expr(ex, rec, allow_referrers, edge_index_map, locals)?;
                strs.push(std::mem::take(&mut acc));
                exprs.push(ce);
            }
        }
    }
    strs.push(acc);
    Some((strs, exprs))
}

fn compile_rel_expr(
    e: &AstExpr,
    rec: &RelRecPlan,
    allow_referrers: bool,
    edge_index_map: &mut FxHashMap<(String, String), usize>,
    locals: &FxHashMap<String, RelExpr>,
) -> Option<RelExpr> {
    match e {
        AstExpr::Lit(v) => match v {
            Value::Null => Some(RelExpr::Lit(RelLitVal::Null)),
            Value::Bool(b) => Some(RelExpr::Lit(RelLitVal::Bool(*b))),
            Value::Str(s) => Some(RelExpr::Lit(RelLitVal::Str(s.to_string()))),
            Value::Int(n) => {
                let lit = match n {
                    Num::Small(i) => RelLitVal::IntSmall(*i),
                    Num::Big(b) => match i64::try_from(b.as_ref()) {
                        Ok(i) => RelLitVal::IntSmall(i),
                        Err(_) => RelLitVal::IntBig(b.as_ref().clone()),
                    },
                };
                Some(RelExpr::Lit(lit))
            }
            Value::Float(f) if f.is_finite() => {
                Some(RelExpr::Lit(RelLitVal::Float(if *f == 0.0 {
                    0.0
                } else {
                    *f
                })))
            }
            _ => None,
        },
        AstExpr::Name(nm) => {
            if let Some(loc) = locals.get(nm.as_str()) {
                return Some(loc.clone());
            }
            rec.slot_by_name.get(nm.as_str()).map(|&i| RelExpr::Slot(i))
        }
        AstExpr::Ctx(nm) => match nm.as_str() {
            "$this" => Some(RelExpr::This),
            "$parent" => Some(RelExpr::Parent),
            "$root" => Some(RelExpr::Root),
            "$key" => Some(RelExpr::Key),
            "$path" => Some(RelExpr::Path),
            _ => None,
        },
        AstExpr::Paren(x) => compile_rel_expr(x, rec, allow_referrers, edge_index_map, locals),
        AstExpr::Template(parts) => {
            let (strs, exprs) =
                compile_rel_template(parts, rec, allow_referrers, edge_index_map, locals)?;
            Some(RelExpr::Tpl { strs, exprs })
        }
        AstExpr::If { c, t, f } => Some(RelExpr::If {
            c: Box::new(compile_rel_expr(
                c,
                rec,
                allow_referrers,
                edge_index_map,
                locals,
            )?),
            t: Box::new(compile_rel_expr(
                t,
                rec,
                allow_referrers,
                edge_index_map,
                locals,
            )?),
            f: Box::new(compile_rel_expr(
                f,
                rec,
                allow_referrers,
                edge_index_map,
                locals,
            )?),
        }),
        AstExpr::Un { op, x } => {
            let uop = match op.as_str() {
                "!" => RelUnOp::Not,
                "-" => RelUnOp::Neg,
                _ => return None,
            };
            let cx = compile_rel_expr(x, rec, allow_referrers, edge_index_map, locals)?;
            Some(RelExpr::Un {
                op: uop,
                x: Box::new(cx),
            })
        }
        AstExpr::Bin { op, l, r } => {
            if op == "|>" {
                let call_expr = match &**r {
                    AstExpr::Call { fun, args } => {
                        let mut next_args = Vec::with_capacity(args.len() + 1);
                        next_args.push(l.clone());
                        next_args.extend(args.iter().cloned());
                        AstExpr::Call {
                            fun: fun.clone(),
                            args: next_args,
                        }
                    }
                    _ => AstExpr::Call {
                        fun: r.clone(),
                        args: vec![l.clone()],
                    },
                };
                return compile_rel_expr(&call_expr, rec, allow_referrers, edge_index_map, locals);
            }
            let bop = match op.as_str() {
                "==" => RelBinOp::Eq,
                "!=" => RelBinOp::Ne,
                "<" => RelBinOp::Lt,
                "<=" => RelBinOp::Le,
                ">" => RelBinOp::Gt,
                ">=" => RelBinOp::Ge,
                "+" => RelBinOp::Add,
                "-" => RelBinOp::Sub,
                "*" => RelBinOp::Mul,
                "&&" => RelBinOp::And,
                "||" => RelBinOp::Or,
                _ => return None,
            };
            let cl = compile_rel_expr(l, rec, allow_referrers, edge_index_map, locals)?;
            let cr = compile_rel_expr(r, rec, allow_referrers, edge_index_map, locals)?;
            Some(RelExpr::Bin {
                op: bop,
                l: Box::new(cl),
                r: Box::new(cr),
            })
        }
        AstExpr::Member { x, name, safe } => {
            let cx = compile_rel_expr(x, rec, allow_referrers, edge_index_map, locals)?;
            Some(RelExpr::Member {
                x: Box::new(cx),
                name: name.clone(),
                safe: *safe,
            })
        }
        AstExpr::Call { fun, args } => {
            let is_std_array_count = match &**fun {
                AstExpr::Member {
                    x: fun_obj,
                    name,
                    safe: false,
                } if name == "count" => match &**fun_obj {
                    AstExpr::Member {
                        x: root_nm,
                        name: arr_nm,
                        safe: false,
                    } if arr_nm == "array" => matches!(&**root_nm, AstExpr::Name(s) if s == "std"),
                    _ => false,
                },
                _ => false,
            };
            if is_std_array_count && args.len() == 1 {
                match &*args[0] {
                    AstExpr::Referrers { ty, member } => {
                        if !allow_referrers {
                            return None;
                        }
                        let next_idx = edge_index_map.len();
                        let idx = *edge_index_map
                            .entry((ty.clone(), member.clone()))
                            .or_insert(next_idx);
                        return Some(RelExpr::RefCount(idx));
                    }
                    arg0 => {
                        let arr =
                            compile_rel_expr(arg0, rec, allow_referrers, edge_index_map, locals)?;
                        return Some(RelExpr::ArrCount(Box::new(arr)));
                    }
                }
            }
            None
        }
        _ => None,
    }
}

fn rel_contains_ref(nodes: &[RelNode], node_idx: usize) -> bool {
    match &nodes[node_idx].kind {
        RelNodeKind::Ref { .. } => true,
        RelNodeKind::Arr { elem, .. } => rel_contains_ref(nodes, *elem),
        RelNodeKind::Map { val, .. } => rel_contains_ref(nodes, *val),
        RelNodeKind::Leaf(_) | RelNodeKind::Rec(_) => false,
    }
}

impl RelCompiler {
    fn compile_node(&mut self, env: &Rc<Env>, rt: &RT) -> Option<usize> {
        let tail_opt = rt.tail.borrow().clone();
        match &rt.k {
            RTk::Prim(_) | RTk::Lit(_) | RTk::Range { .. } | RTk::Pattern { .. } => {
                if matches!(tail_opt, Some(Tail::Ref { .. })) {
                    return None;
                }
                let leaf_idx = self.leaf_compiler.compile_node(rt);
                if matches!(self.leaf_compiler.nodes[leaf_idx].kind, FastNodeKind::Other) {
                    return None;
                }
                let idx = self.nodes.len();
                self.nodes.push(RelNode {
                    kind: RelNodeKind::Leaf(leaf_idx),
                    tail: None,
                });
                Some(idx)
            }
            RTk::Ref(target_rt) => {
                if !matches!(target_rt.k, RTk::Rec(_)) || matches!(tail_opt, Some(Tail::Ref { .. }))
                {
                    return None;
                }
                let tail = extract_fast_tail(rt);
                let idx = self.nodes.len();
                self.nodes.push(RelNode {
                    kind: RelNodeKind::Ref {
                        allowed_recs: Vec::new(),
                    },
                    tail,
                });
                self.ref_fixups.push((idx, target_rt.clone()));
                Some(idx)
            }
            RTk::Arr { elem, lo, hi } => {
                if matches!(tail_opt, Some(Tail::Ref { .. })) {
                    return None;
                }
                let tail = extract_fast_tail(rt);
                let elem_idx = self.compile_node(env, elem)?;
                let idx = self.nodes.len();
                self.nodes.push(RelNode {
                    kind: RelNodeKind::Arr {
                        elem: elem_idx,
                        lo: *lo,
                        hi: *hi,
                        size_err_hi: hi.unwrap_or(i64::MAX),
                    },
                    tail,
                });
                Some(idx)
            }
            RTk::Map { key, val } => {
                if matches!(tail_opt, Some(Tail::Ref { .. })) {
                    return None;
                }
                if !matches!(key.k, RTk::Prim(_) | RTk::Lit(_) | RTk::Pattern { .. }) {
                    return None;
                }
                let tail = extract_fast_tail(rt);
                let key_leaf = self.leaf_compiler.compile_node(key);
                if matches!(self.leaf_compiler.nodes[key_leaf].kind, FastNodeKind::Other) {
                    return None;
                }
                let val_idx = self.compile_node(env, val)?;
                let idx = self.nodes.len();
                self.nodes.push(RelNode {
                    kind: RelNodeKind::Map {
                        key_leaf,
                        val: val_idx,
                    },
                    tail,
                });
                Some(idx)
            }
            RTk::Rec(rec) => {
                if !rec.ctx_decls.borrow().is_empty() {
                    return None;
                }
                let ptr = Rc::as_ptr(rt) as usize;
                if let Some(&rec_id) = self.rec_memo.get(&ptr) {
                    let idx = self.nodes.len();
                    self.nodes.push(RelNode {
                        kind: RelNodeKind::Rec(rec_id),
                        tail: None,
                    });
                    return Some(idx);
                }
                let rec_name = rt.name.borrow().clone();
                let closed_suffix = rec_name
                    .as_ref()
                    .map(|nm| format!(" {nm}"))
                    .unwrap_or_default();
                let rec_id = self.recs.len();
                self.rec_memo.insert(ptr, rec_id);
                self.rec_rts.push(rt.clone());
                self.recs.push(RelRecPlan {
                    name: rec_name.clone(),
                    open: rec.open.get(),
                    closed_suffix: closed_suffix.clone(),
                    slot_by_name: FxHashMap::default(),
                    slots: Vec::new(),
                    dflt_indices: Vec::new(),
                    der_indices: Vec::new(),
                    rules: Vec::new(),
                    outbound_edges: Vec::new(),
                    has_container_slots: false,
                });

                let members_ref = rec.members.borrow().clone();
                let mut slots = Vec::with_capacity(members_ref.len());
                let mut slot_by_name = FxHashMap::default();
                slot_by_name.reserve(members_ref.len());
                let mut dflt_indices = Vec::new();
                let mut der_indices = Vec::new();
                let mut has_container_slots = false;

                for m in members_ref.iter() {
                    if m.hidden || m.conj.as_ref().is_some_and(|c| c.len() > 1) {
                        return None;
                    }
                    let mem_rt = m.ty.as_ref()?;
                    let skind = match m.kind {
                        MKind::Req => RelSlotKind::Req,
                        MKind::Opt => RelSlotKind::Opt,
                        MKind::Dflt => {
                            if matches!(mem_rt.k, RTk::Ref(_)) {
                                return None;
                            }
                            RelSlotKind::Dflt
                        }
                        MKind::Der => {
                            if !matches!(
                                mem_rt.k,
                                RTk::Prim(_)
                                    | RTk::Lit(_)
                                    | RTk::Range { .. }
                                    | RTk::Pattern { .. }
                            ) {
                                return None;
                            }
                            RelSlotKind::Der
                        }
                    };
                    let mem_node = self.compile_node(env, mem_rt)?;
                    if matches!(
                        self.nodes[mem_node].kind,
                        RelNodeKind::Rec(_) | RelNodeKind::Arr { .. } | RelNodeKind::Map { .. }
                    ) {
                        has_container_slots = true;
                    }
                    let idx = slots.len();
                    slot_by_name.insert(m.name.clone(), idx);
                    slots.push(RelSlotDesc {
                        name: m.name.clone(),
                        kind: skind,
                        node: mem_node,
                        dflt_expr: None,
                        der_expr: None,
                    });
                    if skind == RelSlotKind::Dflt {
                        dflt_indices.push(idx);
                    } else if skind == RelSlotKind::Der {
                        der_indices.push(idx);
                    }
                }

                let mut rec_plan = RelRecPlan {
                    name: rec_name.clone(),
                    open: rec.open.get(),
                    closed_suffix,
                    slot_by_name,
                    slots,
                    dflt_indices,
                    der_indices,
                    rules: Vec::new(),
                    outbound_edges: Vec::new(),
                    has_container_slots,
                };

                let empty_locals = FxHashMap::default();
                for (i, m) in members_ref.iter().enumerate() {
                    if m.kind == MKind::Dflt {
                        let ex = m.dflt.as_ref()?;
                        let ce = compile_rel_expr(
                            ex,
                            &rec_plan,
                            false,
                            &mut self.edge_index_map,
                            &empty_locals,
                        )?;
                        rec_plan.slots[i].dflt_expr = Some(ce);
                    } else if m.kind == MKind::Der {
                        let ex = m.expr.as_ref()?;
                        let ce = compile_rel_expr(
                            ex,
                            &rec_plan,
                            false,
                            &mut self.edge_index_map,
                            &empty_locals,
                        )?;
                        rec_plan.slots[i].der_expr = Some(ce);
                    }
                }

                let compile_assert = |a_name: &str,
                                      a_cond: &AstExpr,
                                      a_tail: Option<&Tail>,
                                      origin: Option<&str>,
                                      menv: Option<&Rc<Env>>,
                                      edge_map: &mut FxHashMap<(String, String), usize>|
                 -> Option<RelAssertRule> {
                    let prefix = origin.or(rec_name.as_deref())?;
                    let cond = compile_rel_expr(a_cond, &rec_plan, true, edge_map, &empty_locals)?;
                    let diag = match a_tail {
                        None => RelCompiledDiag::DefaultName(a_name.to_string()),
                        Some(Tail::Inline { severity, template }) => {
                            let sev = IrSeverity::parse_str(severity)?;
                            let (strs, exprs) = compile_rel_template(
                                template,
                                &rec_plan,
                                true,
                                edge_map,
                                &empty_locals,
                            )?;
                            RelCompiledDiag::Tpl {
                                severity: sev,
                                strs,
                                exprs,
                            }
                        }
                        Some(Tail::Ref {
                            name: diag_nm,
                            args,
                        }) => {
                            let target_env = menv.unwrap_or(env);
                            let diags_ref = target_env.diags.borrow();
                            let def = diags_ref.get(diag_nm.as_str())?;
                            if def.params.len() != args.len() {
                                return None;
                            }
                            let mut param_locals = FxHashMap::default();
                            param_locals.reserve(def.params.len());
                            for (pi, param) in def.params.iter().enumerate() {
                                let arg_ex = compile_rel_expr(
                                    &args[pi],
                                    &rec_plan,
                                    true,
                                    edge_map,
                                    &empty_locals,
                                )?;
                                param_locals.insert(param.name.clone(), arg_ex);
                            }
                            let sev = IrSeverity::parse_str(&def.severity)?;
                            let (strs, exprs) = compile_rel_template(
                                &def.template,
                                &rec_plan,
                                true,
                                edge_map,
                                &param_locals,
                            )?;
                            RelCompiledDiag::Tpl {
                                severity: sev,
                                strs,
                                exprs,
                            }
                        }
                    };
                    Some(RelAssertRule {
                        id: format!("{prefix}.{a_name}"),
                        cond,
                        diag,
                    })
                };

                let asserts_ref = rec.asserts.borrow();
                let mut rules = Vec::with_capacity(asserts_ref.len());
                for a in asserts_ref.iter() {
                    if !a.when {
                        let r = compile_assert(
                            &a.name,
                            &a.cond,
                            a.tail.as_ref(),
                            a.origin.as_deref(),
                            a.menv.as_ref(),
                            &mut self.edge_index_map,
                        )?;
                        rules.push(RelRule::Assert(r));
                    } else {
                        let cond = compile_rel_expr(
                            &a.cond,
                            &rec_plan,
                            true,
                            &mut self.edge_index_map,
                            &empty_locals,
                        )?;
                        let mut inner = Vec::with_capacity(a.body.len());
                        for b in &a.body {
                            let MemberAst::Assert {
                                name,
                                cond: b_cond,
                                tail,
                                ..
                            } = b
                            else {
                                return None;
                            };
                            inner.push(compile_assert(
                                name,
                                b_cond,
                                tail.as_ref(),
                                a.origin.as_deref(),
                                a.menv.as_ref(),
                                &mut self.edge_index_map,
                            )?);
                        }
                        rules.push(RelRule::When {
                            cond,
                            asserts: inner,
                        });
                    }
                }
                rec_plan.rules = rules;

                self.recs[rec_id] = rec_plan;
                let idx = self.nodes.len();
                self.nodes.push(RelNode {
                    kind: RelNodeKind::Rec(rec_id),
                    tail: None,
                });
                Some(idx)
            }
            _ => None,
        }
    }
}

fn compile_rel_plan(model: &CompiledModel) -> Option<CompiledRelPlan> {
    if model.envelope().modules.len() != 1 {
        return None;
    }
    let env = model.linked_entry_env();
    if !env.roots.borrow().borrow().is_empty()
        || !env.consts.borrow().is_empty()
        || !env.funcs.borrow().is_empty()
        || !env.outputs.borrow().is_empty()
        || env.inputs.borrow().len() != 1
    {
        return None;
    }
    let root_rt = model.resolve_input_rt("__value")?;
    let mut compiler = RelCompiler {
        leaf_compiler: FastCompiler {
            nodes: Vec::new(),
            seen: FxHashMap::default(),
        },
        nodes: Vec::new(),
        recs: Vec::new(),
        rec_rts: Vec::new(),
        rec_memo: FxHashMap::default(),
        ref_fixups: Vec::new(),
        edge_index_map: FxHashMap::default(),
    };
    let root = compiler.compile_node(env, &root_rt)?;
    if matches!(compiler.nodes[root].kind, RelNodeKind::Ref { .. }) {
        return None;
    }
    for (node_idx, target_rt) in compiler.ref_fixups {
        let allowed_recs: Vec<bool> = compiler
            .rec_rts
            .iter()
            .map(|rec_rt| subsumes(env, rec_rt, &target_rt))
            .collect();
        if let RelNodeKind::Ref { allowed_recs: slot } = &mut compiler.nodes[node_idx].kind {
            *slot = allowed_recs;
        }
    }
    for ((type_name, member), edge_idx) in &compiler.edge_index_map {
        for rec in &mut compiler.recs {
            if rec.name.as_deref() != Some(type_name.as_str()) {
                continue;
            }
            let Some(&s_idx) = rec.slot_by_name.get(member.as_str()) else {
                continue;
            };
            let s_node = rec.slots[s_idx].node;
            if matches!(compiler.nodes[s_node].kind, RelNodeKind::Ref { .. }) {
                rec.outbound_edges.push(RelOutboundEdge {
                    slot_idx: s_idx,
                    edge_idx: *edge_idx,
                });
            } else if rel_contains_ref(&compiler.nodes, s_node) {
                return None;
            }
        }
    }
    let any_rec_has_behavior = compiler
        .recs
        .iter()
        .any(|r| !r.rules.is_empty() || !r.der_indices.is_empty() || !r.dflt_indices.is_empty());
    Some(CompiledRelPlan {
        leaf_plan: CompiledFastPlan {
            nodes: compiler.leaf_compiler.nodes,
            root: 0,
        },
        nodes: compiler.nodes,
        root,
        recs: compiler.recs,
        num_edges: compiler.edge_index_map.len(),
        any_rec_has_behavior,
    })
}

#[derive(Clone)]
enum RelVal<'a> {
    Absent,
    UnforcedDflt,
    UnforcedDer,
    Forcing,
    Taint,
    Null,
    Bool(bool),
    IntSmall(i64),
    IntBig(BigInt),
    Float(f64),
    Str(Cow<'a, str>),
    Ref {
        target_inst: usize,
        raw_str: Cow<'a, str>,
    },
    Rec(usize),
    Arr(usize),
    Map(usize),
}

#[derive(Clone, Copy)]
enum RelContainerRef {
    Scalar,
    Rec(usize),
    Arr(usize),
    Map(usize),
}

#[derive(Clone, Copy)]
enum RelSegRef<'a> {
    Name(&'a str),
    Idx(usize),
    Key(&'a str),
}

#[derive(Clone, Copy)]
enum RelInputRef<'a> {
    Core(&'a CoreValue),
    #[cfg(feature = "serde")]
    Serde(&'a serde_json::Value),
}

enum RelRecOrderEntry<'a> {
    Slot(usize),
    Extra(&'a str, RelInputRef<'a>),
}

struct RelRecInst<'a> {
    rec_id: usize,
    parent: Option<RelContainerRef>,
    own_seg: Option<RelSegRef<'a>>,
    slots: Vec<RelVal<'a>>,
    slot_containers: Vec<Option<RelContainerRef>>,
    input_order: Vec<RelRecOrderEntry<'a>>,
    supplied_mask: Vec<bool>,
    open_extra_keys: FxHashSet<&'a str>,
}

struct RelArrInst<'a> {
    parent: Option<RelContainerRef>,
    own_seg: Option<RelSegRef<'a>>,
    items: Vec<Option<RelContainerRef>>,
    vals: Vec<RelVal<'a>>,
}

struct RelMapInst<'a> {
    parent: Option<RelContainerRef>,
    own_seg: Option<RelSegRef<'a>>,
    entries_map: FxHashMap<&'a str, RelContainerRef>,
    vals: Vec<(&'a str, RelVal<'a>)>,
}

enum RelPendingTarget {
    Slot { inst_id: usize, slot_idx: usize },
    Arr { arr_id: usize, arr_idx: usize },
    Map { map_id: usize, map_pos: usize },
}

struct RelPendingRef<'a, 'p> {
    target: RelPendingTarget,
    raw_str: &'a str,
    tail: Option<&'p FastTail>,
    allowed_recs: &'p [bool],
    container: RelContainerRef,
    own_seg: RelSegRef<'a>,
}

enum RelPathRes {
    Found(usize),
    Dangling,
    Fallback,
}

enum RelWalkCur {
    Rec(usize),
    Arr(usize),
    Map(usize),
    Scalar,
}

struct RelExecState<'a, 'p: 'a> {
    plan: &'p CompiledRelPlan,
    diags: Vec<FastDiag>,
    instances: Vec<RelRecInst<'a>>,
    arrs: Vec<RelArrInst<'a>>,
    maps: Vec<RelMapInst<'a>>,
    pending_refs: Vec<RelPendingRef<'a, 'p>>,
    edge_counts: Vec<usize>,
    root_container: Option<RelContainerRef>,
    fallback_needed: bool,
    need_output: bool,
}

impl<'a, 'p: 'a> RelExecState<'a, 'p> {
    fn new(plan: &'p CompiledRelPlan, need_output: bool) -> Self {
        Self {
            plan,
            diags: Vec::new(),
            instances: Vec::new(),
            arrs: Vec::new(),
            maps: Vec::new(),
            pending_refs: Vec::new(),
            edge_counts: Vec::new(),
            root_container: None,
            fallback_needed: false,
            need_output,
        }
    }

    fn copy_rel_segs(
        &self,
        container: Option<RelContainerRef>,
        extra: Option<RelSegRef<'a>>,
    ) -> Vec<Seg> {
        let mut rev = Vec::with_capacity(6);
        if let Some(ex) = extra {
            rev.push(match ex {
                RelSegRef::Name(s) => Seg::Name(Rc::from(s)),
                RelSegRef::Key(s) => Seg::Key(Rc::from(s)),
                RelSegRef::Idx(i) => Seg::Idx(i),
            });
        }
        let mut cur = container;
        while let Some(c) = cur {
            let (parent, own_seg) = match c {
                RelContainerRef::Scalar => break,
                RelContainerRef::Rec(id) => (self.instances[id].parent, self.instances[id].own_seg),
                RelContainerRef::Arr(id) => (self.arrs[id].parent, self.arrs[id].own_seg),
                RelContainerRef::Map(id) => (self.maps[id].parent, self.maps[id].own_seg),
            };
            if let Some(os) = own_seg {
                rev.push(match os {
                    RelSegRef::Name(s) => Seg::Name(Rc::from(s)),
                    RelSegRef::Key(s) => Seg::Key(Rc::from(s)),
                    RelSegRef::Idx(i) => Seg::Idx(i),
                });
            }
            cur = parent;
        }
        rev.reverse();
        rev
    }

    fn push_rel_fail(
        &mut self,
        tail: Option<&FastTail>,
        container: Option<RelContainerRef>,
        extra: Option<RelSegRef<'a>>,
        msg: String,
        code: &'static str,
    ) {
        let segs = self.copy_rel_segs(container, extra);
        if let Some(t) = tail {
            self.diags.push(FastDiag {
                severity: IrSeverity::Error,
                id: t.id.clone(),
                message: t.message.clone(),
                segs,
                code: "E4001".into(),
            });
        } else {
            self.diags.push(FastDiag {
                severity: IrSeverity::Error,
                id: None,
                message: msg,
                segs,
                code: code.to_string(),
            });
        }
    }

    fn bind_node_core(
        &mut self,
        raw: &'a CoreValue,
        node_idx: usize,
        parent: Option<RelContainerRef>,
        own_seg: Option<RelSegRef<'a>>,
    ) -> (RelVal<'a>, Option<RelContainerRef>) {
        if self.fallback_needed {
            return (RelVal::Taint, None);
        }
        let node = &self.plan.nodes[node_idx];
        match &node.kind {
            RelNodeKind::Leaf(leaf_idx) => self.bind_leaf_core(raw, *leaf_idx, parent, own_seg),
            RelNodeKind::Ref { .. } => {
                if let CoreValue::Str(s) = raw {
                    (RelVal::Str(Cow::Borrowed(s.as_str())), None)
                } else {
                    self.push_rel_fail(
                        node.tail.as_ref(),
                        parent,
                        own_seg,
                        "expected reference path".into(),
                        "E4001",
                    );
                    (RelVal::Taint, None)
                }
            }
            RelNodeKind::Arr {
                elem,
                lo,
                hi,
                size_err_hi,
            } => {
                let CoreValue::Array(items) = raw else {
                    self.push_rel_fail(
                        node.tail.as_ref(),
                        parent,
                        own_seg,
                        "expected array".into(),
                        "E4001",
                    );
                    return (RelVal::Taint, None);
                };
                if let Some(l) = lo {
                    let n = items.len() as i64;
                    let h = hi.unwrap_or(i64::MAX);
                    if n < *l || n > h {
                        self.push_rel_fail(
                            node.tail.as_ref(),
                            parent,
                            own_seg,
                            format!("array size {n} outside {l}..{size_err_hi}"),
                            "E4001",
                        );
                        return (RelVal::Taint, None);
                    }
                }
                let arr_id = self.arrs.len();
                let arr_ref = RelContainerRef::Arr(arr_id);
                let len = items.len();
                self.arrs.push(RelArrInst {
                    parent,
                    own_seg,
                    items: vec![None; len],
                    vals: Vec::with_capacity(if self.need_output { len } else { 0 }),
                });
                let elem_is_ref = matches!(self.plan.nodes[*elem].kind, RelNodeKind::Ref { .. });
                for (i, item) in items.iter().enumerate() {
                    let seg = RelSegRef::Idx(i);
                    let (rv, rc) = self.bind_node_core(item, *elem, Some(arr_ref), Some(seg));
                    if self.fallback_needed {
                        return (RelVal::Taint, None);
                    }
                    self.arrs[arr_id].items[i] = rc;
                    if !matches!(rv, RelVal::Taint) {
                        if elem_is_ref {
                            let arr_idx = self.arrs[arr_id].vals.len();
                            if let RelVal::Str(Cow::Borrowed(raw_s)) = &rv {
                                if let RelNodeKind::Ref { allowed_recs } =
                                    &self.plan.nodes[*elem].kind
                                {
                                    self.pending_refs.push(RelPendingRef {
                                        target: RelPendingTarget::Arr { arr_id, arr_idx },
                                        raw_str: raw_s,
                                        tail: self.plan.nodes[*elem].tail.as_ref(),
                                        allowed_recs: allowed_recs.as_slice(),
                                        container: arr_ref,
                                        own_seg: seg,
                                    });
                                }
                            }
                            if self.need_output {
                                self.arrs[arr_id].vals.push(rv);
                            } else {
                                self.arrs[arr_id].vals.push(RelVal::Absent);
                            }
                        } else if self.need_output {
                            self.arrs[arr_id].vals.push(rv);
                        }
                    }
                }
                (RelVal::Arr(arr_id), Some(arr_ref))
            }
            RelNodeKind::Map { key_leaf, val } => {
                let CoreValue::Object(entries) = raw else {
                    self.push_rel_fail(
                        node.tail.as_ref(),
                        parent,
                        own_seg,
                        "expected map".into(),
                        "E4001",
                    );
                    return (RelVal::Taint, None);
                };
                let map_id = self.maps.len();
                let map_ref = RelContainerRef::Map(map_id);
                let mut entries_map = FxHashMap::default();
                entries_map.reserve(entries.len());
                self.maps.push(RelMapInst {
                    parent,
                    own_seg,
                    entries_map,
                    vals: Vec::with_capacity(if self.need_output { entries.len() } else { 0 }),
                });
                let key_is_any_str = matches!(
                    self.plan.leaf_plan.nodes[*key_leaf].kind,
                    FastNodeKind::Prim(FastPrimKind::String) | FastNodeKind::Any
                );
                let val_is_ref = matches!(self.plan.nodes[*val].kind, RelNodeKind::Ref { .. });
                for (k, v) in entries {
                    if !key_is_any_str {
                        let k_cv = CoreValue::Str(k.clone());
                        if !self.plan.leaf_plan.check_node(&k_cv, *key_leaf) {
                            let mut segs = self.copy_rel_segs(Some(map_ref), None);
                            self.plan.leaf_plan.validate_node(
                                &k_cv,
                                *key_leaf,
                                &mut segs,
                                &mut self.diags,
                            );
                            continue;
                        }
                    }
                    let seg = RelSegRef::Key(k.as_str());
                    let (rv, rc) = self.bind_node_core(v, *val, Some(map_ref), Some(seg));
                    if self.fallback_needed {
                        return (RelVal::Taint, None);
                    }
                    if !matches!(rv, RelVal::Taint) {
                        if let Some(c) = rc {
                            self.maps[map_id].entries_map.insert(k.as_str(), c);
                        }
                        if val_is_ref {
                            let map_pos = self.maps[map_id].vals.len();
                            if let RelVal::Str(Cow::Borrowed(raw_s)) = &rv {
                                if let RelNodeKind::Ref { allowed_recs } =
                                    &self.plan.nodes[*val].kind
                                {
                                    self.pending_refs.push(RelPendingRef {
                                        target: RelPendingTarget::Map { map_id, map_pos },
                                        raw_str: raw_s,
                                        tail: self.plan.nodes[*val].tail.as_ref(),
                                        allowed_recs: allowed_recs.as_slice(),
                                        container: map_ref,
                                        own_seg: seg,
                                    });
                                }
                            }
                            if self.need_output {
                                self.maps[map_id].vals.push((k.as_str(), rv));
                            } else {
                                self.maps[map_id].vals.push((k.as_str(), RelVal::Absent));
                            }
                        } else if self.need_output {
                            self.maps[map_id].vals.push((k.as_str(), rv));
                        }
                    }
                }
                (RelVal::Map(map_id), Some(map_ref))
            }
            RelNodeKind::Rec(rec_id) => {
                let CoreValue::Object(entries) = raw else {
                    self.diags.push(FastDiag {
                        severity: IrSeverity::Error,
                        id: None,
                        message: "expected record".into(),
                        segs: self.copy_rel_segs(parent, own_seg),
                        code: "E4001".into(),
                    });
                    return (RelVal::Taint, None);
                };
                let rec = &self.plan.recs[*rec_id];
                let slot_count = rec.slots.len();
                let mut slots = Vec::with_capacity(slot_count);
                for sd in &rec.slots {
                    slots.push(match sd.kind {
                        RelSlotKind::Dflt => RelVal::UnforcedDflt,
                        RelSlotKind::Der => RelVal::UnforcedDer,
                        RelSlotKind::Req | RelSlotKind::Opt => RelVal::Absent,
                    });
                }
                let inst_id = self.instances.len();
                let inst_ref = RelContainerRef::Rec(inst_id);
                let slot_containers = if rec.has_container_slots {
                    vec![None; slot_count]
                } else {
                    Vec::new()
                };
                self.instances.push(RelRecInst {
                    rec_id: *rec_id,
                    parent,
                    own_seg,
                    slots,
                    slot_containers,
                    input_order: Vec::with_capacity(if self.need_output {
                        entries.len()
                    } else {
                        0
                    }),
                    supplied_mask: vec![false; slot_count],
                    open_extra_keys: FxHashSet::default(),
                });
                for (k, v) in entries {
                    let Some(&s_idx) = rec.slot_by_name.get(k.as_str()) else {
                        if rec.open {
                            if self.instances[inst_id].open_extra_keys.contains(k.as_str()) {
                                self.fallback_needed = true;
                                return (RelVal::Taint, None);
                            }
                            self.instances[inst_id].open_extra_keys.insert(k.as_str());
                            if self.need_output {
                                self.instances[inst_id]
                                    .input_order
                                    .push(RelRecOrderEntry::Extra(
                                        k.as_str(),
                                        RelInputRef::Core(v),
                                    ));
                            }
                        } else {
                            let segs = self
                                .copy_rel_segs(Some(inst_ref), Some(RelSegRef::Name(k.as_str())));
                            self.diags.push(FastDiag {
                                severity: IrSeverity::Error,
                                id: None,
                                message: format!(
                                    "undeclared member {k} on closed record{}",
                                    rec.closed_suffix
                                ),
                                segs,
                                code: "E4003".into(),
                            });
                        }
                        continue;
                    };
                    if self.instances[inst_id].supplied_mask[s_idx] {
                        self.fallback_needed = true;
                        return (RelVal::Taint, None);
                    }
                    self.instances[inst_id].supplied_mask[s_idx] = true;
                    let sd = &rec.slots[s_idx];
                    if sd.kind == RelSlotKind::Der {
                        self.fallback_needed = true;
                        return (RelVal::Taint, None);
                    }
                    let slot_node = sd.node;
                    let seg = RelSegRef::Name(sd.name.as_str());
                    let (rv, rc) = self.bind_node_core(v, slot_node, Some(inst_ref), Some(seg));
                    if self.fallback_needed {
                        return (RelVal::Taint, None);
                    }
                    if rec.has_container_slots {
                        self.instances[inst_id].slot_containers[s_idx] = rc;
                    }
                    if !matches!(rv, RelVal::Taint) {
                        if let RelNodeKind::Ref { allowed_recs } = &self.plan.nodes[slot_node].kind
                        {
                            if let RelVal::Str(Cow::Borrowed(raw_s)) = &rv {
                                self.pending_refs.push(RelPendingRef {
                                    target: RelPendingTarget::Slot {
                                        inst_id,
                                        slot_idx: s_idx,
                                    },
                                    raw_str: raw_s,
                                    tail: self.plan.nodes[slot_node].tail.as_ref(),
                                    allowed_recs: allowed_recs.as_slice(),
                                    container: inst_ref,
                                    own_seg: seg,
                                });
                            }
                        }
                        self.instances[inst_id].slots[s_idx] = rv;
                        if self.need_output {
                            self.instances[inst_id]
                                .input_order
                                .push(RelRecOrderEntry::Slot(s_idx));
                        }
                    } else {
                        self.instances[inst_id].slots[s_idx] = RelVal::Taint;
                    }
                }
                for s_idx in 0..slot_count {
                    let sd = &rec.slots[s_idx];
                    if sd.kind == RelSlotKind::Req && !self.instances[inst_id].supplied_mask[s_idx]
                    {
                        self.instances[inst_id].slots[s_idx] = RelVal::Taint;
                        let segs = self
                            .copy_rel_segs(Some(inst_ref), Some(RelSegRef::Name(sd.name.as_str())));
                        self.diags.push(FastDiag {
                            severity: IrSeverity::Error,
                            id: None,
                            message: format!("required member {} missing", sd.name),
                            segs,
                            code: "E4002".into(),
                        });
                    }
                }
                (RelVal::Rec(inst_id), Some(inst_ref))
            }
        }
    }

    fn bind_leaf_core(
        &mut self,
        raw: &'a CoreValue,
        leaf_idx: usize,
        parent: Option<RelContainerRef>,
        own_seg: Option<RelSegRef<'a>>,
    ) -> (RelVal<'a>, Option<RelContainerRef>) {
        if self.plan.leaf_plan.check_node(raw, leaf_idx) {
            let rv = match (&self.plan.leaf_plan.nodes[leaf_idx].kind, raw) {
                (FastNodeKind::Prim(FastPrimKind::Float), CoreValue::Int(b))
                | (FastNodeKind::RangeFloat { .. }, CoreValue::Int(b))
                | (
                    FastNodeKind::Lit {
                        val: FastLitVal::Float(_),
                        ..
                    },
                    CoreValue::Int(b),
                ) => RelVal::Float(bigint_to_exact_f64(b).unwrap_or(0.0)),
                (_, CoreValue::Null) => RelVal::Null,
                (_, CoreValue::Bool(b)) => RelVal::Bool(*b),
                (_, CoreValue::Str(s)) => RelVal::Str(Cow::Borrowed(s.as_str())),
                (_, CoreValue::Float(f)) => RelVal::Float(if *f == 0.0 { 0.0 } else { *f }),
                (_, CoreValue::Int(b)) => {
                    if let Ok(i) = i64::try_from(b) {
                        RelVal::IntSmall(i)
                    } else {
                        RelVal::IntBig(b.clone())
                    }
                }
                _ => RelVal::Taint,
            };
            return (rv, Some(RelContainerRef::Scalar));
        }
        let mut segs = self.copy_rel_segs(parent, own_seg);
        self.plan
            .leaf_plan
            .validate_node(raw, leaf_idx, &mut segs, &mut self.diags);
        (RelVal::Taint, None)
    }

    #[cfg(feature = "serde")]
    fn bind_node_serde(
        &mut self,
        raw: &'a serde_json::Value,
        node_idx: usize,
        parent: Option<RelContainerRef>,
        own_seg: Option<RelSegRef<'a>>,
    ) -> (RelVal<'a>, Option<RelContainerRef>) {
        if self.fallback_needed {
            return (RelVal::Taint, None);
        }
        let node = &self.plan.nodes[node_idx];
        match &node.kind {
            RelNodeKind::Leaf(leaf_idx) => self.bind_leaf_serde(raw, *leaf_idx, parent, own_seg),
            RelNodeKind::Ref { .. } => {
                if let serde_json::Value::String(s) = raw {
                    (RelVal::Str(Cow::Borrowed(s.as_str())), None)
                } else {
                    self.push_rel_fail(
                        node.tail.as_ref(),
                        parent,
                        own_seg,
                        "expected reference path".into(),
                        "E4001",
                    );
                    (RelVal::Taint, None)
                }
            }
            RelNodeKind::Arr {
                elem,
                lo,
                hi,
                size_err_hi,
            } => {
                let serde_json::Value::Array(items) = raw else {
                    self.push_rel_fail(
                        node.tail.as_ref(),
                        parent,
                        own_seg,
                        "expected array".into(),
                        "E4001",
                    );
                    return (RelVal::Taint, None);
                };
                if let Some(l) = lo {
                    let n = items.len() as i64;
                    let h = hi.unwrap_or(i64::MAX);
                    if n < *l || n > h {
                        self.push_rel_fail(
                            node.tail.as_ref(),
                            parent,
                            own_seg,
                            format!("array size {n} outside {l}..{size_err_hi}"),
                            "E4001",
                        );
                        return (RelVal::Taint, None);
                    }
                }
                let arr_id = self.arrs.len();
                let arr_ref = RelContainerRef::Arr(arr_id);
                let len = items.len();
                self.arrs.push(RelArrInst {
                    parent,
                    own_seg,
                    items: vec![None; len],
                    vals: Vec::with_capacity(if self.need_output { len } else { 0 }),
                });
                let elem_is_ref = matches!(self.plan.nodes[*elem].kind, RelNodeKind::Ref { .. });
                for (i, item) in items.iter().enumerate() {
                    let seg = RelSegRef::Idx(i);
                    let (rv, rc) = self.bind_node_serde(item, *elem, Some(arr_ref), Some(seg));
                    if self.fallback_needed {
                        return (RelVal::Taint, None);
                    }
                    self.arrs[arr_id].items[i] = rc;
                    if !matches!(rv, RelVal::Taint) {
                        if elem_is_ref {
                            let arr_idx = self.arrs[arr_id].vals.len();
                            if let RelVal::Str(Cow::Borrowed(raw_s)) = &rv {
                                if let RelNodeKind::Ref { allowed_recs } =
                                    &self.plan.nodes[*elem].kind
                                {
                                    self.pending_refs.push(RelPendingRef {
                                        target: RelPendingTarget::Arr { arr_id, arr_idx },
                                        raw_str: raw_s,
                                        tail: self.plan.nodes[*elem].tail.as_ref(),
                                        allowed_recs: allowed_recs.as_slice(),
                                        container: arr_ref,
                                        own_seg: seg,
                                    });
                                }
                            }
                            if self.need_output {
                                self.arrs[arr_id].vals.push(rv);
                            } else {
                                self.arrs[arr_id].vals.push(RelVal::Absent);
                            }
                        } else if self.need_output {
                            self.arrs[arr_id].vals.push(rv);
                        }
                    }
                }
                (RelVal::Arr(arr_id), Some(arr_ref))
            }
            RelNodeKind::Map { key_leaf, val } => {
                let serde_json::Value::Object(map) = raw else {
                    self.push_rel_fail(
                        node.tail.as_ref(),
                        parent,
                        own_seg,
                        "expected map".into(),
                        "E4001",
                    );
                    return (RelVal::Taint, None);
                };
                let map_id = self.maps.len();
                let map_ref = RelContainerRef::Map(map_id);
                let mut entries_map = FxHashMap::default();
                entries_map.reserve(map.len());
                self.maps.push(RelMapInst {
                    parent,
                    own_seg,
                    entries_map,
                    vals: Vec::with_capacity(if self.need_output { map.len() } else { 0 }),
                });
                let key_is_any_str = matches!(
                    self.plan.leaf_plan.nodes[*key_leaf].kind,
                    FastNodeKind::Prim(FastPrimKind::String) | FastNodeKind::Any
                );
                let val_is_ref = matches!(self.plan.nodes[*val].kind, RelNodeKind::Ref { .. });
                for (k, v) in map {
                    if !key_is_any_str {
                        let k_sv = serde_json::Value::String(k.clone());
                        if !self.plan.leaf_plan.check_serde_node(&k_sv, *key_leaf) {
                            let mut segs = self.copy_rel_segs(Some(map_ref), None);
                            self.plan.leaf_plan.validate_serde_node(
                                &k_sv,
                                *key_leaf,
                                &mut segs,
                                &mut self.diags,
                            );
                            continue;
                        }
                    }
                    let seg = RelSegRef::Key(k.as_str());
                    let (rv, rc) = self.bind_node_serde(v, *val, Some(map_ref), Some(seg));
                    if self.fallback_needed {
                        return (RelVal::Taint, None);
                    }
                    if !matches!(rv, RelVal::Taint) {
                        if let Some(c) = rc {
                            self.maps[map_id].entries_map.insert(k.as_str(), c);
                        }
                        if val_is_ref {
                            let map_pos = self.maps[map_id].vals.len();
                            if let RelVal::Str(Cow::Borrowed(raw_s)) = &rv {
                                if let RelNodeKind::Ref { allowed_recs } =
                                    &self.plan.nodes[*val].kind
                                {
                                    self.pending_refs.push(RelPendingRef {
                                        target: RelPendingTarget::Map { map_id, map_pos },
                                        raw_str: raw_s,
                                        tail: self.plan.nodes[*val].tail.as_ref(),
                                        allowed_recs: allowed_recs.as_slice(),
                                        container: map_ref,
                                        own_seg: seg,
                                    });
                                }
                            }
                            if self.need_output {
                                self.maps[map_id].vals.push((k.as_str(), rv));
                            } else {
                                self.maps[map_id].vals.push((k.as_str(), RelVal::Absent));
                            }
                        } else if self.need_output {
                            self.maps[map_id].vals.push((k.as_str(), rv));
                        }
                    }
                }
                (RelVal::Map(map_id), Some(map_ref))
            }
            RelNodeKind::Rec(rec_id) => {
                let serde_json::Value::Object(map) = raw else {
                    self.diags.push(FastDiag {
                        severity: IrSeverity::Error,
                        id: None,
                        message: "expected record".into(),
                        segs: self.copy_rel_segs(parent, own_seg),
                        code: "E4001".into(),
                    });
                    return (RelVal::Taint, None);
                };
                let rec = &self.plan.recs[*rec_id];
                let slot_count = rec.slots.len();
                let mut slots = Vec::with_capacity(slot_count);
                for sd in &rec.slots {
                    slots.push(match sd.kind {
                        RelSlotKind::Dflt => RelVal::UnforcedDflt,
                        RelSlotKind::Der => RelVal::UnforcedDer,
                        RelSlotKind::Req | RelSlotKind::Opt => RelVal::Absent,
                    });
                }
                let inst_id = self.instances.len();
                let inst_ref = RelContainerRef::Rec(inst_id);
                let slot_containers = if rec.has_container_slots {
                    vec![None; slot_count]
                } else {
                    Vec::new()
                };
                self.instances.push(RelRecInst {
                    rec_id: *rec_id,
                    parent,
                    own_seg,
                    slots,
                    slot_containers,
                    input_order: Vec::with_capacity(if self.need_output { map.len() } else { 0 }),
                    supplied_mask: vec![false; slot_count],
                    open_extra_keys: FxHashSet::default(),
                });
                for (k, v) in map {
                    let Some(&s_idx) = rec.slot_by_name.get(k.as_str()) else {
                        if rec.open {
                            self.instances[inst_id].open_extra_keys.insert(k.as_str());
                            if self.need_output {
                                self.instances[inst_id]
                                    .input_order
                                    .push(RelRecOrderEntry::Extra(
                                        k.as_str(),
                                        RelInputRef::Serde(v),
                                    ));
                            }
                        } else {
                            let segs = self
                                .copy_rel_segs(Some(inst_ref), Some(RelSegRef::Name(k.as_str())));
                            self.diags.push(FastDiag {
                                severity: IrSeverity::Error,
                                id: None,
                                message: format!(
                                    "undeclared member {k} on closed record{}",
                                    rec.closed_suffix
                                ),
                                segs,
                                code: "E4003".into(),
                            });
                        }
                        continue;
                    };
                    self.instances[inst_id].supplied_mask[s_idx] = true;
                    let sd = &rec.slots[s_idx];
                    if sd.kind == RelSlotKind::Der {
                        self.fallback_needed = true;
                        return (RelVal::Taint, None);
                    }
                    let slot_node = sd.node;
                    let seg = RelSegRef::Name(sd.name.as_str());
                    let (rv, rc) = self.bind_node_serde(v, slot_node, Some(inst_ref), Some(seg));
                    if self.fallback_needed {
                        return (RelVal::Taint, None);
                    }
                    if rec.has_container_slots {
                        self.instances[inst_id].slot_containers[s_idx] = rc;
                    }
                    if !matches!(rv, RelVal::Taint) {
                        if let RelNodeKind::Ref { allowed_recs } = &self.plan.nodes[slot_node].kind
                        {
                            if let RelVal::Str(Cow::Borrowed(raw_s)) = &rv {
                                self.pending_refs.push(RelPendingRef {
                                    target: RelPendingTarget::Slot {
                                        inst_id,
                                        slot_idx: s_idx,
                                    },
                                    raw_str: raw_s,
                                    tail: self.plan.nodes[slot_node].tail.as_ref(),
                                    allowed_recs: allowed_recs.as_slice(),
                                    container: inst_ref,
                                    own_seg: seg,
                                });
                            }
                        }
                        self.instances[inst_id].slots[s_idx] = rv;
                        if self.need_output {
                            self.instances[inst_id]
                                .input_order
                                .push(RelRecOrderEntry::Slot(s_idx));
                        }
                    } else {
                        self.instances[inst_id].slots[s_idx] = RelVal::Taint;
                    }
                }
                for s_idx in 0..slot_count {
                    let sd = &rec.slots[s_idx];
                    if sd.kind == RelSlotKind::Req && !self.instances[inst_id].supplied_mask[s_idx]
                    {
                        self.instances[inst_id].slots[s_idx] = RelVal::Taint;
                        let segs = self
                            .copy_rel_segs(Some(inst_ref), Some(RelSegRef::Name(sd.name.as_str())));
                        self.diags.push(FastDiag {
                            severity: IrSeverity::Error,
                            id: None,
                            message: format!("required member {} missing", sd.name),
                            segs,
                            code: "E4002".into(),
                        });
                    }
                }
                (RelVal::Rec(inst_id), Some(inst_ref))
            }
        }
    }

    #[cfg(feature = "serde")]
    fn bind_leaf_serde(
        &mut self,
        raw: &'a serde_json::Value,
        leaf_idx: usize,
        parent: Option<RelContainerRef>,
        own_seg: Option<RelSegRef<'a>>,
    ) -> (RelVal<'a>, Option<RelContainerRef>) {
        if self.plan.leaf_plan.check_serde_node(raw, leaf_idx) {
            let rv = match (&self.plan.leaf_plan.nodes[leaf_idx].kind, raw) {
                (FastNodeKind::Prim(FastPrimKind::Float), serde_json::Value::Number(n))
                | (FastNodeKind::RangeFloat { .. }, serde_json::Value::Number(n))
                | (
                    FastNodeKind::Lit {
                        val: FastLitVal::Float(_),
                        ..
                    },
                    serde_json::Value::Number(n),
                ) => {
                    let f = n.as_f64().unwrap_or(0.0);
                    RelVal::Float(if f == 0.0 { 0.0 } else { f })
                }
                (_, serde_json::Value::Null) => RelVal::Null,
                (_, serde_json::Value::Bool(b)) => RelVal::Bool(*b),
                (_, serde_json::Value::String(s)) => RelVal::Str(Cow::Borrowed(s.as_str())),
                (_, serde_json::Value::Number(n)) => {
                    if let Some(i) = n.as_i64() {
                        RelVal::IntSmall(i)
                    } else if let Some(u) = n.as_u64() {
                        if let Ok(i) = i64::try_from(u) {
                            RelVal::IntSmall(i)
                        } else {
                            RelVal::IntBig(BigInt::from(u))
                        }
                    } else if let Some(f) = n.as_f64() {
                        RelVal::Float(if f == 0.0 { 0.0 } else { f })
                    } else {
                        RelVal::Taint
                    }
                }
                _ => RelVal::Taint,
            };
            return (rv, Some(RelContainerRef::Scalar));
        }
        let mut segs = self.copy_rel_segs(parent, own_seg);
        self.plan
            .leaf_plan
            .validate_serde_node(raw, leaf_idx, &mut segs, &mut self.diags);
        (RelVal::Taint, None)
    }

    fn resolve_canonical_path(&self, raw_str: &str) -> RelPathRes {
        let bytes = raw_str.as_bytes();
        let len = bytes.len();
        if len == 0 {
            return RelPathRes::Fallback;
        }
        let mut pos;
        if bytes[0] == b'$' {
            pos = 1;
        } else {
            if !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_') {
                return RelPathRes::Fallback;
            }
            pos = 1;
            while pos < len && (bytes[pos].is_ascii_alphanumeric() || bytes[pos] == b'_') {
                pos += 1;
            }
            while pos < len {
                if bytes[pos] == b'.' {
                    pos += 1;
                    if pos >= len || !(bytes[pos].is_ascii_alphabetic() || bytes[pos] == b'_') {
                        return RelPathRes::Fallback;
                    }
                    pos += 1;
                    while pos < len && (bytes[pos].is_ascii_alphanumeric() || bytes[pos] == b'_') {
                        pos += 1;
                    }
                } else if bytes[pos] == b'[' {
                    let Some(rel_close) = raw_str[pos + 1..].find(']') else {
                        return RelPathRes::Fallback;
                    };
                    let close = pos + 1 + rel_close;
                    if bytes[pos + 1] == b'"' {
                        if close <= pos + 2 || bytes[close - 1] != b'"' {
                            return RelPathRes::Fallback;
                        }
                        for &qc in &bytes[pos + 2..close - 1] {
                            if qc == b'"' || qc == b'\\' || qc < 32 {
                                return RelPathRes::Fallback;
                            }
                        }
                    } else {
                        if close == pos + 1 {
                            return RelPathRes::Fallback;
                        }
                        for &qc in &bytes[pos + 1..close] {
                            if !qc.is_ascii_digit() {
                                return RelPathRes::Fallback;
                            }
                        }
                    }
                    pos = close + 1;
                } else {
                    return RelPathRes::Fallback;
                }
            }
            return RelPathRes::Dangling;
        }

        let mut cur = match self.root_container {
            Some(RelContainerRef::Rec(id)) => RelWalkCur::Rec(id),
            Some(RelContainerRef::Arr(id)) => RelWalkCur::Arr(id),
            Some(RelContainerRef::Map(id)) => RelWalkCur::Map(id),
            Some(RelContainerRef::Scalar) | None => RelWalkCur::Scalar,
        };
        let mut dangling = false;
        while pos < len {
            if bytes[pos] == b'.' {
                pos += 1;
                if pos >= len || !(bytes[pos].is_ascii_alphabetic() || bytes[pos] == b'_') {
                    return RelPathRes::Fallback;
                }
                let start = pos;
                pos += 1;
                while pos < len && (bytes[pos].is_ascii_alphanumeric() || bytes[pos] == b'_') {
                    pos += 1;
                }
                if dangling {
                    continue;
                }
                let name = &raw_str[start..pos];
                let RelWalkCur::Rec(inst_id) = cur else {
                    dangling = true;
                    continue;
                };
                if matches!(name, "true" | "false" | "null") {
                    dangling = true;
                    continue;
                }
                let inst = &self.instances[inst_id];
                let rec = &self.plan.recs[inst.rec_id];
                let Some(&s_idx) = rec.slot_by_name.get(name) else {
                    if rec.open && inst.open_extra_keys.contains(name) {
                        return RelPathRes::Fallback;
                    }
                    dangling = true;
                    continue;
                };
                if matches!(
                    self.plan.nodes[rec.slots[s_idx].node].kind,
                    RelNodeKind::Ref { .. }
                ) {
                    return RelPathRes::Fallback;
                }
                match inst.slots[s_idx] {
                    RelVal::UnforcedDer | RelVal::UnforcedDflt | RelVal::Forcing => {
                        return RelPathRes::Fallback;
                    }
                    RelVal::Absent | RelVal::Taint => {
                        dangling = true;
                        continue;
                    }
                    _ => {}
                }
                cur = if !rec.has_container_slots {
                    RelWalkCur::Scalar
                } else {
                    match inst.slot_containers[s_idx] {
                        Some(RelContainerRef::Rec(id)) => RelWalkCur::Rec(id),
                        Some(RelContainerRef::Arr(id)) => RelWalkCur::Arr(id),
                        Some(RelContainerRef::Map(id)) => RelWalkCur::Map(id),
                        Some(RelContainerRef::Scalar) => RelWalkCur::Scalar,
                        None => {
                            dangling = true;
                            continue;
                        }
                    }
                };
            } else if bytes[pos] == b'[' {
                let Some(rel_close) = raw_str[pos + 1..].find(']') else {
                    return RelPathRes::Fallback;
                };
                let close = pos + 1 + rel_close;
                if bytes[pos + 1] == b'"' {
                    if close <= pos + 2 || bytes[close - 1] != b'"' {
                        return RelPathRes::Fallback;
                    }
                    for &qc in &bytes[pos + 2..close - 1] {
                        if qc == b'"' || qc == b'\\' || qc < 32 {
                            return RelPathRes::Fallback;
                        }
                    }
                    let key = &raw_str[pos + 2..close - 1];
                    pos = close + 1;
                    if dangling {
                        continue;
                    }
                    match cur {
                        RelWalkCur::Map(map_id) => {
                            let Some(&hit) = self.maps[map_id].entries_map.get(key) else {
                                dangling = true;
                                continue;
                            };
                            cur = match hit {
                                RelContainerRef::Rec(id) => RelWalkCur::Rec(id),
                                RelContainerRef::Arr(id) => RelWalkCur::Arr(id),
                                RelContainerRef::Map(id) => RelWalkCur::Map(id),
                                RelContainerRef::Scalar => RelWalkCur::Scalar,
                            };
                        }
                        RelWalkCur::Rec(inst_id) => {
                            if dot_spellable(key) {
                                dangling = true;
                                continue;
                            }
                            let inst = &self.instances[inst_id];
                            let rec = &self.plan.recs[inst.rec_id];
                            let Some(&s_idx) = rec.slot_by_name.get(key) else {
                                if rec.open && inst.open_extra_keys.contains(key) {
                                    return RelPathRes::Fallback;
                                }
                                dangling = true;
                                continue;
                            };
                            if matches!(
                                self.plan.nodes[rec.slots[s_idx].node].kind,
                                RelNodeKind::Ref { .. }
                            ) {
                                return RelPathRes::Fallback;
                            }
                            match inst.slots[s_idx] {
                                RelVal::UnforcedDer | RelVal::UnforcedDflt | RelVal::Forcing => {
                                    return RelPathRes::Fallback;
                                }
                                RelVal::Absent | RelVal::Taint => {
                                    dangling = true;
                                    continue;
                                }
                                _ => {}
                            }
                            cur = if !rec.has_container_slots {
                                RelWalkCur::Scalar
                            } else {
                                match inst.slot_containers[s_idx] {
                                    Some(RelContainerRef::Rec(id)) => RelWalkCur::Rec(id),
                                    Some(RelContainerRef::Arr(id)) => RelWalkCur::Arr(id),
                                    Some(RelContainerRef::Map(id)) => RelWalkCur::Map(id),
                                    Some(RelContainerRef::Scalar) => RelWalkCur::Scalar,
                                    None => {
                                        dangling = true;
                                        continue;
                                    }
                                }
                            };
                        }
                        _ => {
                            dangling = true;
                        }
                    }
                } else {
                    if close == pos + 1 {
                        return RelPathRes::Fallback;
                    }
                    let mut idx = 0usize;
                    for &qc in &bytes[pos + 1..close] {
                        if !qc.is_ascii_digit() {
                            return RelPathRes::Fallback;
                        }
                        idx = idx.saturating_mul(10).saturating_add((qc - b'0') as usize);
                    }
                    pos = close + 1;
                    if dangling {
                        continue;
                    }
                    let RelWalkCur::Arr(arr_id) = cur else {
                        dangling = true;
                        continue;
                    };
                    let Some(item) = self.arrs[arr_id].items.get(idx).copied().flatten() else {
                        dangling = true;
                        continue;
                    };
                    cur = match item {
                        RelContainerRef::Rec(id) => RelWalkCur::Rec(id),
                        RelContainerRef::Arr(id) => RelWalkCur::Arr(id),
                        RelContainerRef::Map(id) => RelWalkCur::Map(id),
                        RelContainerRef::Scalar => RelWalkCur::Scalar,
                    };
                }
            } else {
                return RelPathRes::Fallback;
            }
        }
        if dangling {
            RelPathRes::Dangling
        } else if let RelWalkCur::Rec(target_id) = cur {
            RelPathRes::Found(target_id)
        } else {
            RelPathRes::Found(usize::MAX)
        }
    }

    fn force_slot(&mut self, inst_id: usize, slot_idx: usize) -> RelVal<'a> {
        let cur = self.instances[inst_id].slots[slot_idx].clone();
        match cur {
            RelVal::Forcing => {
                self.fallback_needed = true;
                return RelVal::Taint;
            }
            RelVal::UnforcedDflt | RelVal::UnforcedDer => {}
            other => return other,
        }
        let rec_id = self.instances[inst_id].rec_id;
        let sd = &self.plan.recs[rec_id].slots[slot_idx];
        let ex = if matches!(cur, RelVal::UnforcedDflt) {
            sd.dflt_expr.as_ref().expect("dflt_expr")
        } else {
            sd.der_expr.as_ref().expect("der_expr")
        };
        self.instances[inst_id].slots[slot_idx] = RelVal::Forcing;
        let raw_val = self.eval_rel_expr(ex, inst_id);
        if matches!(raw_val, RelVal::Taint) || self.fallback_needed {
            self.instances[inst_id].slots[slot_idx] = RelVal::Taint;
            return RelVal::Taint;
        }
        let RelNodeKind::Leaf(leaf_idx) = self.plan.nodes[sd.node].kind else {
            self.fallback_needed = true;
            self.instances[inst_id].slots[slot_idx] = RelVal::Taint;
            return RelVal::Taint;
        };
        let cv = match self.rel_val_to_core_for_leaf(&raw_val) {
            Some(c) => c,
            None => {
                self.fallback_needed = true;
                self.instances[inst_id].slots[slot_idx] = RelVal::Taint;
                return RelVal::Taint;
            }
        };
        let node_ref = &self.plan.leaf_plan.nodes[leaf_idx];
        if !self.plan.leaf_plan.check_node(&cv, leaf_idx) {
            let mut segs = self.copy_rel_segs(
                Some(RelContainerRef::Rec(inst_id)),
                Some(RelSegRef::Name(sd.name.as_str())),
            );
            self.plan
                .leaf_plan
                .validate_node(&cv, leaf_idx, &mut segs, &mut self.diags);
            self.instances[inst_id].slots[slot_idx] = RelVal::Taint;
            return RelVal::Taint;
        }
        let out_val = match (&node_ref.kind, &raw_val) {
            (FastNodeKind::Prim(FastPrimKind::Float), RelVal::IntSmall(i)) => {
                RelVal::Float(*i as f64)
            }
            (FastNodeKind::Prim(FastPrimKind::Float), RelVal::IntBig(b))
            | (FastNodeKind::RangeFloat { .. }, RelVal::IntBig(b))
            | (
                FastNodeKind::Lit {
                    val: FastLitVal::Float(_),
                    ..
                },
                RelVal::IntBig(b),
            ) => RelVal::Float(bigint_to_exact_f64(b).unwrap_or(0.0)),
            (FastNodeKind::RangeFloat { .. }, RelVal::IntSmall(i))
            | (
                FastNodeKind::Lit {
                    val: FastLitVal::Float(_),
                    ..
                },
                RelVal::IntSmall(i),
            ) => RelVal::Float(*i as f64),
            _ => raw_val,
        };
        self.instances[inst_id].slots[slot_idx] = out_val.clone();
        out_val
    }

    fn rel_val_to_core_for_leaf(&self, v: &RelVal<'a>) -> Option<CoreValue> {
        match v {
            RelVal::Null => Some(CoreValue::Null),
            RelVal::Bool(b) => Some(CoreValue::Bool(*b)),
            RelVal::IntSmall(i) => Some(CoreValue::Int(BigInt::from(*i))),
            RelVal::IntBig(b) => Some(CoreValue::Int(b.clone())),
            RelVal::Float(f) => Some(CoreValue::Float(if *f == 0.0 { 0.0 } else { *f })),
            RelVal::Str(s) => Some(CoreValue::Str(s.to_string())),
            _ => None,
        }
    }

    fn eval_rel_expr(&mut self, ex: &RelExpr, inst_id: usize) -> RelVal<'a> {
        if self.fallback_needed {
            return RelVal::Taint;
        }
        match ex {
            RelExpr::Lit(lv) => match lv {
                RelLitVal::Null => RelVal::Null,
                RelLitVal::Bool(b) => RelVal::Bool(*b),
                RelLitVal::Str(s) => RelVal::Str(Cow::Owned(s.clone())),
                RelLitVal::IntSmall(i) => RelVal::IntSmall(*i),
                RelLitVal::IntBig(b) => RelVal::IntBig(b.clone()),
                RelLitVal::Float(f) => RelVal::Float(*f),
            },
            RelExpr::This => RelVal::Rec(inst_id),
            RelExpr::Parent => {
                if let Some(RelContainerRef::Rec(pid)) = self.instances[inst_id].parent {
                    RelVal::Rec(pid)
                } else {
                    self.fallback_needed = true;
                    RelVal::Taint
                }
            }
            RelExpr::Root => {
                if let Some(RelContainerRef::Rec(rid)) = self.root_container {
                    RelVal::Rec(rid)
                } else {
                    self.fallback_needed = true;
                    RelVal::Taint
                }
            }
            RelExpr::Key => {
                let inst = &self.instances[inst_id];
                match (inst.parent, inst.own_seg) {
                    (Some(RelContainerRef::Map(_)), Some(RelSegRef::Key(k))) => {
                        RelVal::Str(Cow::Borrowed(k))
                    }
                    (Some(RelContainerRef::Arr(_)), Some(RelSegRef::Idx(i))) => {
                        if let Ok(ii) = i64::try_from(i) {
                            RelVal::IntSmall(ii)
                        } else {
                            RelVal::IntBig(BigInt::from(i))
                        }
                    }
                    _ => {
                        self.fallback_needed = true;
                        RelVal::Taint
                    }
                }
            }
            RelExpr::Path => {
                let segs = self.copy_rel_segs(Some(RelContainerRef::Rec(inst_id)), None);
                if segs.is_empty() {
                    RelVal::Str(Cow::Borrowed("$"))
                } else {
                    let root_seg = Seg::Name(Rc::from("$"));
                    RelVal::Str(Cow::Owned(path_str_iter(
                        std::iter::once(&root_seg).chain(segs.iter()),
                        None,
                    )))
                }
            }
            RelExpr::Slot(idx) => self.force_slot(inst_id, *idx),
            RelExpr::Member { x, name, safe } => {
                let xv = self.eval_rel_expr(x, inst_id);
                if matches!(xv, RelVal::Taint) || self.fallback_needed {
                    return RelVal::Taint;
                }
                if *safe && matches!(xv, RelVal::Null | RelVal::Absent) {
                    return RelVal::Absent;
                }
                let target_id = match xv {
                    RelVal::Ref { target_inst, .. } | RelVal::Rec(target_inst) => target_inst,
                    _ => {
                        self.fallback_needed = true;
                        return RelVal::Taint;
                    }
                };
                let target_inst = &self.instances[target_id];
                let target_rec = &self.plan.recs[target_inst.rec_id];
                let Some(&s_idx) = target_rec.slot_by_name.get(name.as_str()) else {
                    if target_rec.open && target_inst.open_extra_keys.contains(name.as_str()) {
                        self.fallback_needed = true;
                        return RelVal::Taint;
                    }
                    return RelVal::Absent;
                };
                self.force_slot(target_id, s_idx)
            }
            RelExpr::Tpl { strs, exprs } => {
                let mut out = strs[0].clone();
                for (i, sub_ex) in exprs.iter().enumerate() {
                    let vv = self.eval_rel_expr(sub_ex, inst_id);
                    if matches!(vv, RelVal::Taint) || self.fallback_needed {
                        return RelVal::Taint;
                    }
                    if !self.append_rel_str(&vv, &mut out) {
                        self.fallback_needed = true;
                        return RelVal::Taint;
                    }
                    out.push_str(&strs[i + 1]);
                }
                RelVal::Str(Cow::Owned(out))
            }
            RelExpr::If { c, t, f } => {
                let cv = self.eval_rel_expr(c, inst_id);
                if matches!(cv, RelVal::Taint) || self.fallback_needed {
                    return RelVal::Taint;
                }
                let RelVal::Bool(b) = cv else {
                    self.fallback_needed = true;
                    return RelVal::Taint;
                };
                self.eval_rel_expr(if b { t } else { f }, inst_id)
            }
            RelExpr::Un { op, x } => {
                let xv = self.eval_rel_expr(x, inst_id);
                if matches!(xv, RelVal::Taint) || self.fallback_needed {
                    return RelVal::Taint;
                }
                match (op, xv) {
                    (RelUnOp::Not, RelVal::Bool(b)) => RelVal::Bool(!b),
                    (RelUnOp::Neg, RelVal::IntSmall(i)) => match i.checked_neg() {
                        Some(n) => RelVal::IntSmall(n),
                        None => RelVal::IntBig(-BigInt::from(i)),
                    },
                    (RelUnOp::Neg, RelVal::IntBig(b)) => RelVal::IntBig(-b),
                    (RelUnOp::Neg, RelVal::Float(f)) => {
                        let nf = -f;
                        RelVal::Float(if nf == 0.0 { 0.0 } else { nf })
                    }
                    _ => {
                        self.fallback_needed = true;
                        RelVal::Taint
                    }
                }
            }
            RelExpr::Bin { op, l, r } => {
                if matches!(op, RelBinOp::And | RelBinOp::Or) {
                    let lv = self.eval_rel_expr(l, inst_id);
                    if matches!(lv, RelVal::Taint) || self.fallback_needed {
                        return RelVal::Taint;
                    }
                    let RelVal::Bool(lb) = lv else {
                        self.fallback_needed = true;
                        return RelVal::Taint;
                    };
                    if matches!(op, RelBinOp::And) && !lb {
                        return RelVal::Bool(false);
                    }
                    if matches!(op, RelBinOp::Or) && lb {
                        return RelVal::Bool(true);
                    }
                    let rv = self.eval_rel_expr(r, inst_id);
                    if matches!(rv, RelVal::Taint) || self.fallback_needed {
                        return RelVal::Taint;
                    }
                    let RelVal::Bool(rb) = rv else {
                        self.fallback_needed = true;
                        return RelVal::Taint;
                    };
                    return RelVal::Bool(rb);
                }
                let lv = self.eval_rel_expr(l, inst_id);
                if matches!(lv, RelVal::Taint) || self.fallback_needed {
                    return RelVal::Taint;
                }
                let rv = self.eval_rel_expr(r, inst_id);
                if matches!(rv, RelVal::Taint) || self.fallback_needed {
                    return RelVal::Taint;
                }
                match op {
                    RelBinOp::Eq | RelBinOp::Ne => {
                        let Some(eq) = self.rel_eq(&lv, &rv) else {
                            self.fallback_needed = true;
                            return RelVal::Taint;
                        };
                        RelVal::Bool(if matches!(op, RelBinOp::Eq) { eq } else { !eq })
                    }
                    RelBinOp::Lt | RelBinOp::Le | RelBinOp::Gt | RelBinOp::Ge => {
                        let Some(ord) = self.rel_cmp(&lv, &rv) else {
                            self.fallback_needed = true;
                            return RelVal::Taint;
                        };
                        RelVal::Bool(match op {
                            RelBinOp::Lt => ord.is_lt(),
                            RelBinOp::Le => ord.is_le(),
                            RelBinOp::Gt => ord.is_gt(),
                            RelBinOp::Ge => ord.is_ge(),
                            _ => false,
                        })
                    }
                    RelBinOp::Add | RelBinOp::Sub | RelBinOp::Mul => match (lv, rv) {
                        (RelVal::IntSmall(a), RelVal::IntSmall(b)) => {
                            let res = match op {
                                RelBinOp::Add => a.checked_add(b),
                                RelBinOp::Sub => a.checked_sub(b),
                                RelBinOp::Mul => a.checked_mul(b),
                                _ => None,
                            };
                            if let Some(v) = res {
                                RelVal::IntSmall(v)
                            } else {
                                let ba = BigInt::from(a);
                                let bb = BigInt::from(b);
                                RelVal::IntBig(match op {
                                    RelBinOp::Add => ba + bb,
                                    RelBinOp::Sub => ba - bb,
                                    RelBinOp::Mul => ba * bb,
                                    _ => unreachable!(),
                                })
                            }
                        }
                        (RelVal::IntSmall(a), RelVal::IntBig(b)) => {
                            let ba = BigInt::from(a);
                            RelVal::IntBig(match op {
                                RelBinOp::Add => ba + b,
                                RelBinOp::Sub => ba - b,
                                RelBinOp::Mul => ba * b,
                                _ => unreachable!(),
                            })
                        }
                        (RelVal::IntBig(a), RelVal::IntSmall(b)) => {
                            let bb = BigInt::from(b);
                            RelVal::IntBig(match op {
                                RelBinOp::Add => a + bb,
                                RelBinOp::Sub => a - bb,
                                RelBinOp::Mul => a * bb,
                                _ => unreachable!(),
                            })
                        }
                        (RelVal::IntBig(a), RelVal::IntBig(b)) => RelVal::IntBig(match op {
                            RelBinOp::Add => a + b,
                            RelBinOp::Sub => a - b,
                            RelBinOp::Mul => a * b,
                            _ => unreachable!(),
                        }),
                        (RelVal::Float(a), RelVal::Float(b)) => {
                            let ans = match op {
                                RelBinOp::Add => a + b,
                                RelBinOp::Sub => a - b,
                                RelBinOp::Mul => a * b,
                                _ => unreachable!(),
                            };
                            if !ans.is_finite() {
                                self.fallback_needed = true;
                                return RelVal::Taint;
                            }
                            RelVal::Float(if ans == 0.0 { 0.0 } else { ans })
                        }
                        _ => {
                            self.fallback_needed = true;
                            RelVal::Taint
                        }
                    },
                    RelBinOp::And | RelBinOp::Or => unreachable!(),
                }
            }
            RelExpr::RefCount(edge_idx) => {
                let num_inst = self.instances.len();
                let count = if self.edge_counts.is_empty() {
                    0
                } else {
                    self.edge_counts[edge_idx * num_inst + inst_id]
                };
                RelVal::IntSmall(count as i64)
            }
            RelExpr::ArrCount(arr_ex) => {
                let av = self.eval_rel_expr(arr_ex, inst_id);
                if matches!(av, RelVal::Taint) || self.fallback_needed {
                    return RelVal::Taint;
                }
                let RelVal::Arr(arr_id) = av else {
                    self.fallback_needed = true;
                    return RelVal::Taint;
                };
                RelVal::IntSmall(self.arrs[arr_id].items.len() as i64)
            }
        }
    }

    fn append_rel_str(&self, v: &RelVal<'a>, out: &mut String) -> bool {
        use std::fmt::Write;
        match v {
            RelVal::Str(s) => {
                out.push_str(s);
                true
            }
            RelVal::IntSmall(i) => {
                let _ = write!(out, "{i}");
                true
            }
            RelVal::IntBig(b) => {
                let _ = write!(out, "{b}");
                true
            }
            RelVal::Bool(b) => {
                out.push_str(if *b { "true" } else { "false" });
                true
            }
            _ => false,
        }
    }

    fn rel_eq(&self, a: &RelVal<'a>, b: &RelVal<'a>) -> Option<bool> {
        let id_of = |v: &RelVal<'a>| -> Option<usize> {
            match v {
                RelVal::Ref { target_inst, .. } | RelVal::Rec(target_inst) => Some(*target_inst),
                _ => None,
            }
        };
        if matches!(a, RelVal::Ref { .. }) || matches!(b, RelVal::Ref { .. }) {
            let ia = id_of(a)?;
            let ib = id_of(b)?;
            return Some(ia == ib);
        }
        match (a, b) {
            (RelVal::Null, RelVal::Null) | (RelVal::Absent, RelVal::Absent) => Some(true),
            (RelVal::Bool(x), RelVal::Bool(y)) => Some(x == y),
            (RelVal::Str(x), RelVal::Str(y)) => Some(x == y),
            (RelVal::IntSmall(x), RelVal::IntSmall(y)) => Some(x == y),
            (RelVal::IntBig(x), RelVal::IntBig(y)) => Some(x == y),
            (RelVal::IntSmall(x), RelVal::IntBig(y)) | (RelVal::IntBig(y), RelVal::IntSmall(x)) => {
                Some(&BigInt::from(*x) == y)
            }
            (RelVal::Float(x), RelVal::Float(y)) => Some(x == y),
            (RelVal::Rec(x), RelVal::Rec(y)) => Some(x == y),
            _ => Some(false),
        }
    }

    fn rel_cmp(&self, a: &RelVal<'a>, b: &RelVal<'a>) -> Option<std::cmp::Ordering> {
        match (a, b) {
            (RelVal::IntSmall(x), RelVal::IntSmall(y)) => Some(x.cmp(y)),
            (RelVal::IntBig(x), RelVal::IntBig(y)) => Some(x.cmp(y)),
            (RelVal::IntSmall(x), RelVal::IntBig(y)) => Some(BigInt::from(*x).cmp(y)),
            (RelVal::IntBig(x), RelVal::IntSmall(y)) => Some(x.cmp(&BigInt::from(*y))),
            (RelVal::Float(x), RelVal::Float(y)) => x.partial_cmp(y),
            (RelVal::Str(x), RelVal::Str(y)) => Some(x.cmp(y)),
            _ => None,
        }
    }

    fn run_passes(&mut self) -> Option<bool> {
        if self.fallback_needed {
            return None;
        }
        // Pass 2a: Resolve pending ref<T> paths
        if self.root_container.is_some() {
            let pending = std::mem::take(&mut self.pending_refs);
            for pr in pending {
                match self.resolve_canonical_path(pr.raw_str) {
                    RelPathRes::Fallback => return None,
                    RelPathRes::Dangling => {
                        if !matches!(pr.target, RelPendingTarget::Slot { .. })
                            && self.plan.any_rec_has_behavior
                        {
                            return None;
                        }
                        self.push_rel_fail(
                            pr.tail,
                            Some(pr.container),
                            Some(pr.own_seg),
                            format!("dangling reference {}", pr.raw_str),
                            "E6002",
                        );
                        if let RelPendingTarget::Slot { inst_id, slot_idx } = pr.target {
                            self.instances[inst_id].slots[slot_idx] = RelVal::Taint;
                        }
                    }
                    RelPathRes::Found(target_inst) => {
                        if target_inst == usize::MAX
                            || !pr
                                .allowed_recs
                                .get(self.instances[target_inst].rec_id)
                                .copied()
                                .unwrap_or(false)
                        {
                            if !matches!(pr.target, RelPendingTarget::Slot { .. })
                                && self.plan.any_rec_has_behavior
                            {
                                return None;
                            }
                            self.push_rel_fail(
                                pr.tail,
                                Some(pr.container),
                                Some(pr.own_seg),
                                format!(
                                    "reference target {} does not satisfy expected type",
                                    pr.raw_str
                                ),
                                "E4001",
                            );
                            if let RelPendingTarget::Slot { inst_id, slot_idx } = pr.target {
                                self.instances[inst_id].slots[slot_idx] = RelVal::Taint;
                            }
                            continue;
                        }
                        let ref_val = RelVal::Ref {
                            target_inst,
                            raw_str: Cow::Borrowed(pr.raw_str),
                        };
                        match pr.target {
                            RelPendingTarget::Slot { inst_id, slot_idx } => {
                                self.instances[inst_id].slots[slot_idx] = ref_val;
                            }
                            RelPendingTarget::Arr { arr_id, arr_idx } => {
                                if self.need_output {
                                    self.arrs[arr_id].vals[arr_idx] = ref_val;
                                }
                            }
                            RelPendingTarget::Map { map_id, map_pos } => {
                                if self.need_output {
                                    self.maps[map_id].vals[map_pos].1 = ref_val;
                                }
                            }
                        }
                    }
                }
            }
        }

        // Pass 2b: Force omitted defaults first, then derived slots
        let num_inst = self.instances.len();
        for inst_id in 0..num_inst {
            let rec_id = self.instances[inst_id].rec_id;
            let dflt_len = self.plan.recs[rec_id].dflt_indices.len();
            for j in 0..dflt_len {
                let s_idx = self.plan.recs[rec_id].dflt_indices[j];
                if matches!(self.instances[inst_id].slots[s_idx], RelVal::UnforcedDflt) {
                    self.force_slot(inst_id, s_idx);
                    if self.fallback_needed {
                        return None;
                    }
                }
            }
        }
        for inst_id in 0..num_inst {
            let rec_id = self.instances[inst_id].rec_id;
            let der_len = self.plan.recs[rec_id].der_indices.len();
            for j in 0..der_len {
                let s_idx = self.plan.recs[rec_id].der_indices[j];
                if matches!(self.instances[inst_id].slots[s_idx], RelVal::UnforcedDer) {
                    self.force_slot(inst_id, s_idx);
                    if self.fallback_needed {
                        return None;
                    }
                }
            }
        }

        // Pass 2c: Count ctx.referrers inbound edges once per referrer edge
        if self.plan.num_edges > 0 && num_inst > 0 {
            self.edge_counts = vec![0usize; self.plan.num_edges * num_inst];
            for inst_id in 0..num_inst {
                let rec_id = self.instances[inst_id].rec_id;
                for edge in &self.plan.recs[rec_id].outbound_edges {
                    if let RelVal::Ref { target_inst, .. } =
                        self.instances[inst_id].slots[edge.slot_idx]
                    {
                        self.edge_counts[edge.edge_idx * num_inst + target_inst] += 1;
                    }
                }
            }
        }

        // Pass 3: Evaluate Assert and When rules
        for inst_id in 0..num_inst {
            let rec_id = self.instances[inst_id].rec_id;
            let rules = &self.plan.recs[rec_id].rules;
            for r in rules {
                match r {
                    RelRule::Assert(ar) => {
                        self.run_assert_rule(inst_id, ar);
                        if self.fallback_needed {
                            return None;
                        }
                    }
                    RelRule::When { cond, asserts } => {
                        let cv = self.eval_rel_expr(cond, inst_id);
                        if matches!(cv, RelVal::Taint) {
                            continue;
                        }
                        if self.fallback_needed {
                            return None;
                        }
                        let RelVal::Bool(b) = cv else {
                            return None;
                        };
                        if b {
                            for ar in asserts {
                                self.run_assert_rule(inst_id, ar);
                                if self.fallback_needed {
                                    return None;
                                }
                            }
                        }
                    }
                }
            }
        }
        Some(true)
    }

    fn run_assert_rule(&mut self, inst_id: usize, ar: &RelAssertRule) {
        let cv = self.eval_rel_expr(&ar.cond, inst_id);
        if matches!(cv, RelVal::Taint) || self.fallback_needed {
            return;
        }
        let RelVal::Bool(b) = cv else {
            self.fallback_needed = true;
            return;
        };
        if b {
            return;
        }
        match &ar.diag {
            RelCompiledDiag::DefaultName(nm) => {
                let segs = self.copy_rel_segs(Some(RelContainerRef::Rec(inst_id)), None);
                self.diags.push(FastDiag {
                    severity: IrSeverity::Error,
                    id: Some(ar.id.clone()),
                    message: format!("assert {nm} failed"),
                    segs,
                    code: "E6001".into(),
                });
            }
            RelCompiledDiag::Tpl {
                severity,
                strs,
                exprs,
            } => {
                let mut msg = strs[0].clone();
                for (i, sub_ex) in exprs.iter().enumerate() {
                    let vv = self.eval_rel_expr(sub_ex, inst_id);
                    if matches!(vv, RelVal::Taint) || self.fallback_needed {
                        self.fallback_needed = true;
                        return;
                    }
                    if !self.append_rel_str(&vv, &mut msg) {
                        self.fallback_needed = true;
                        return;
                    }
                    msg.push_str(&strs[i + 1]);
                }
                let code = match severity {
                    IrSeverity::Error => "E6001",
                    IrSeverity::Warn => "W6001",
                    IrSeverity::Info => "I6001",
                };
                let segs = self.copy_rel_segs(Some(RelContainerRef::Rec(inst_id)), None);
                self.diags.push(FastDiag {
                    severity: *severity,
                    id: Some(ar.id.clone()),
                    message: msg,
                    segs,
                    code: code.into(),
                });
            }
        }
    }

    fn materialize_core(&self, val: &RelVal<'a>) -> CoreValue {
        match val {
            RelVal::Null => CoreValue::Null,
            RelVal::Bool(b) => CoreValue::Bool(*b),
            RelVal::IntSmall(i) => CoreValue::Int(BigInt::from(*i)),
            RelVal::IntBig(b) => CoreValue::Int(b.clone()),
            RelVal::Float(f) => CoreValue::Float(if *f == 0.0 { 0.0 } else { *f }),
            RelVal::Str(s) => CoreValue::Str(s.to_string()),
            RelVal::Ref { raw_str, .. } => CoreValue::Str(raw_str.to_string()),
            RelVal::Arr(arr_id) => {
                let arr = &self.arrs[*arr_id];
                CoreValue::Array(arr.vals.iter().map(|v| self.materialize_core(v)).collect())
            }
            RelVal::Map(map_id) => {
                let mp = &self.maps[*map_id];
                CoreValue::Object(
                    mp.vals
                        .iter()
                        .map(|(k, v)| ((*k).to_string(), self.materialize_core(v)))
                        .collect(),
                )
            }
            RelVal::Rec(inst_id) => {
                let inst = &self.instances[*inst_id];
                let rec = &self.plan.recs[inst.rec_id];
                let mut out = Vec::with_capacity(
                    inst.input_order.len() + rec.dflt_indices.len() + rec.der_indices.len(),
                );
                for item in &inst.input_order {
                    match item {
                        RelRecOrderEntry::Slot(s_idx) => {
                            out.push((
                                rec.slots[*s_idx].name.clone(),
                                self.materialize_core(&inst.slots[*s_idx]),
                            ));
                        }
                        RelRecOrderEntry::Extra(k, RelInputRef::Core(v)) => {
                            out.push(((*k).to_string(), (*v).clone()));
                        }
                        #[cfg(feature = "serde")]
                        RelRecOrderEntry::Extra(k, RelInputRef::Serde(v)) => {
                            out.push(((*k).to_string(), serde_value_to_core_value(v)));
                        }
                    }
                }
                for &d_idx in &rec.dflt_indices {
                    if !inst.supplied_mask[d_idx] {
                        out.push((
                            rec.slots[d_idx].name.clone(),
                            self.materialize_core(&inst.slots[d_idx]),
                        ));
                    }
                }
                for &der_idx in &rec.der_indices {
                    out.push((
                        rec.slots[der_idx].name.clone(),
                        self.materialize_core(&inst.slots[der_idx]),
                    ));
                }
                CoreValue::Object(out)
            }
            RelVal::Absent
            | RelVal::UnforcedDflt
            | RelVal::UnforcedDer
            | RelVal::Forcing
            | RelVal::Taint => CoreValue::Null,
        }
    }

    #[cfg(feature = "serde")]
    fn materialize_serde(&self, val: &RelVal<'a>) -> Option<serde_json::Value> {
        match val {
            RelVal::Null => Some(serde_json::Value::Null),
            RelVal::Bool(b) => Some(serde_json::Value::Bool(*b)),
            RelVal::IntSmall(i) => Some(serde_json::Value::Number(serde_json::Number::from(*i))),
            RelVal::IntBig(b) => {
                if let Ok(i) = i64::try_from(b) {
                    Some(serde_json::Value::Number(serde_json::Number::from(i)))
                } else if let Ok(u) = u64::try_from(b) {
                    Some(serde_json::Value::Number(serde_json::Number::from(u)))
                } else {
                    None
                }
            }
            RelVal::Float(f) => serde_json::Number::from_f64(*f).map(serde_json::Value::Number),
            RelVal::Str(s) => Some(serde_json::Value::String(s.to_string())),
            RelVal::Ref { raw_str, .. } => Some(serde_json::Value::String(raw_str.to_string())),
            RelVal::Arr(arr_id) => {
                let arr = &self.arrs[*arr_id];
                let mut out = Vec::with_capacity(arr.vals.len());
                for v in &arr.vals {
                    out.push(self.materialize_serde(v)?);
                }
                Some(serde_json::Value::Array(out))
            }
            RelVal::Map(map_id) => {
                let mp = &self.maps[*map_id];
                let mut out = serde_json::Map::with_capacity(mp.vals.len());
                for (k, v) in &mp.vals {
                    out.insert((*k).to_string(), self.materialize_serde(v)?);
                }
                Some(serde_json::Value::Object(out))
            }
            RelVal::Rec(inst_id) => {
                let inst = &self.instances[*inst_id];
                let rec = &self.plan.recs[inst.rec_id];
                let mut out = serde_json::Map::with_capacity(
                    inst.input_order.len() + rec.dflt_indices.len() + rec.der_indices.len(),
                );
                for item in &inst.input_order {
                    match item {
                        RelRecOrderEntry::Slot(s_idx) => {
                            out.insert(
                                rec.slots[*s_idx].name.clone(),
                                self.materialize_serde(&inst.slots[*s_idx])?,
                            );
                        }
                        RelRecOrderEntry::Extra(k, RelInputRef::Serde(v)) => {
                            out.insert((*k).to_string(), (*v).clone());
                        }
                        RelRecOrderEntry::Extra(k, RelInputRef::Core(v)) => {
                            out.insert((*k).to_string(), core_value_to_serde_value(v, &[]).ok()?);
                        }
                    }
                }
                for &d_idx in &rec.dflt_indices {
                    if !inst.supplied_mask[d_idx] {
                        out.insert(
                            rec.slots[d_idx].name.clone(),
                            self.materialize_serde(&inst.slots[d_idx])?,
                        );
                    }
                }
                for &der_idx in &rec.der_indices {
                    out.insert(
                        rec.slots[der_idx].name.clone(),
                        self.materialize_serde(&inst.slots[der_idx])?,
                    );
                }
                Some(serde_json::Value::Object(out))
            }
            RelVal::Absent
            | RelVal::UnforcedDflt
            | RelVal::UnforcedDer
            | RelVal::Forcing
            | RelVal::Taint => None,
        }
    }
}

impl CompiledRelPlan {
    fn run_core<'a>(
        &'a self,
        raw: &'a CoreValue,
        need_output: bool,
    ) -> Option<ValidationOutcome<CoreValue>> {
        let mut st = RelExecState::new(self, need_output);
        let (root_val, root_c) = st.bind_node_core(raw, self.root, None, None);
        if st.fallback_needed {
            return None;
        }
        st.root_container = root_c;
        st.run_passes()?;
        let (issues, warnings, has_error) = fast_diags_to_issues(std::mem::take(&mut st.diags));
        if has_error || matches!(root_val, RelVal::Taint) {
            return Some(ValidationOutcome {
                ok: false,
                value: None,
                issues,
                warnings,
            });
        }
        let value = if need_output {
            Some(st.materialize_core(&root_val))
        } else {
            None
        };
        Some(ValidationOutcome {
            ok: true,
            value,
            warnings,
            issues,
        })
    }

    #[cfg(feature = "serde")]
    fn run_serde<'a>(
        &'a self,
        raw: &'a serde_json::Value,
        need_output: bool,
    ) -> Option<ValidationOutcome<serde_json::Value>> {
        let mut st = RelExecState::new(self, need_output);
        let (root_val, root_c) = st.bind_node_serde(raw, self.root, None, None);
        if st.fallback_needed {
            return None;
        }
        st.root_container = root_c;
        st.run_passes()?;
        let (issues, warnings, has_error) = fast_diags_to_issues(std::mem::take(&mut st.diags));
        if has_error || matches!(root_val, RelVal::Taint) {
            return Some(ValidationOutcome {
                ok: false,
                value: None,
                issues,
                warnings,
            });
        }
        let value = if need_output {
            Some(st.materialize_serde(&root_val)?)
        } else {
            None
        };
        Some(ValidationOutcome {
            ok: true,
            value,
            warnings,
            issues,
        })
    }
}

fn flatten_union_arms<'a>(
    schema: &'a SchemaType,
    schemas_by_name: &'a IndexMap<String, SchemaType>,
    seen: &mut BTreeSet<usize>,
    out: &mut Vec<&'a SchemaType>,
) {
    let s = resolve_schema_target(schema, schemas_by_name);
    if !seen.insert(s.ptr_id()) {
        return;
    }
    if s.kind() == HostKindTag::Union {
        for arm in &s.inner.arms {
            flatten_union_arms(arm, schemas_by_name, seen, out);
        }
    } else {
        out.push(s);
    }
}

fn core_scalar_matches_lit(cv: &CoreValue, lit: &IrScalar) -> bool {
    match (cv, lit) {
        (CoreValue::Null, IrScalar::Null) => true,
        (CoreValue::Bool(a), IrScalar::Bool(b)) => a == b,
        (CoreValue::Str(a), IrScalar::Str(b)) => a == b,
        (CoreValue::Int(a), IrScalar::Int(b)) => b.parse::<BigInt>().is_ok_and(|x| &x == a),
        (CoreValue::Float(a), IrScalar::Float(b)) => b.parse::<f64>().is_ok_and(|x| x == *a),
        _ => false,
    }
}

fn pick_union_object_arm<'a>(
    schema: &'a SchemaType,
    entries: &[(String, CoreValue)],
    schemas_by_name: &'a IndexMap<String, SchemaType>,
) -> Option<&'a SchemaType> {
    let mut arms = Vec::new();
    flatten_union_arms(schema, schemas_by_name, &mut BTreeSet::new(), &mut arms);
    let obj_arms: Vec<&SchemaType> = arms
        .into_iter()
        .filter(|a| matches!(a.kind(), HostKindTag::Object | HostKindTag::Map))
        .collect();
    if obj_arms.is_empty() {
        return None;
    }
    let mut matched = Vec::new();
    for arm in &obj_arms {
        if arm.kind() != HostKindTag::Object {
            continue;
        }
        let mut ok = true;
        let mut has_disc = false;
        for (pname, ps) in &arm.inner.prop_schemas {
            let target = resolve_schema_target(ps, schemas_by_name);
            let IrType::Lit(lit) = &target.inner.ir else {
                continue;
            };
            has_disc = true;
            let Some((_, got)) = entries.iter().find(|(k, _)| k == pname) else {
                ok = false;
                break;
            };
            if !core_scalar_matches_lit(got, lit) {
                ok = false;
                break;
            }
        }
        if ok && has_disc {
            matched.push(*arm);
        }
    }
    if let Some(first) = matched.first() {
        return Some(*first);
    }
    if obj_arms.len() == 1 {
        Some(obj_arms[0])
    } else {
        None
    }
}

fn lookup_member_schema<'a>(
    s: &'a SchemaType,
    key: &str,
    schemas_by_name: &'a IndexMap<String, SchemaType>,
) -> Option<&'a SchemaType> {
    if let Some(direct) = s
        .inner
        .prop_schemas
        .get(key)
        .or(s.inner.val_schema.as_ref())
    {
        return Some(direct);
    }
    if s.kind() == HostKindTag::Isect {
        for raw_arm in &s.inner.arms {
            let arm = resolve_schema_target(raw_arm, schemas_by_name);
            if let Some(found) = lookup_member_schema(arm, key, schemas_by_name) {
                return Some(found);
            }
        }
    }
    None
}

fn pick_array_elem_schema<'a>(
    s: &'a SchemaType,
    schemas_by_name: &'a IndexMap<String, SchemaType>,
) -> Option<&'a SchemaType> {
    if let Some(elem) = &s.inner.elem_schema {
        return Some(elem);
    }
    if s.kind() == HostKindTag::Union {
        let mut arms = Vec::new();
        flatten_union_arms(s, schemas_by_name, &mut BTreeSet::new(), &mut arms);
        let elems: Vec<&SchemaType> = arms
            .into_iter()
            .filter_map(|a| a.inner.elem_schema.as_ref())
            .collect();
        if elems.len() == 1 {
            return Some(elems[0]);
        }
    }
    if s.kind() == HostKindTag::Isect {
        for raw_arm in &s.inner.arms {
            let arm = resolve_schema_target(raw_arm, schemas_by_name);
            if let Some(elem) = &arm.inner.elem_schema {
                return Some(elem);
            }
        }
    }
    None
}

pub(crate) fn core_value_coerce_for_schema(
    val: CoreValue,
    schema: Option<&SchemaType>,
    schemas_by_name: &IndexMap<String, SchemaType>,
) -> CoreValue {
    let resolved = schema.map(|s| resolve_schema_target(s, schemas_by_name));
    match val {
        CoreValue::Int(b) => {
            if let Some(s) = resolved {
                let wants_float_only = if s.kind() == HostKindTag::Union {
                    let mut arms = Vec::new();
                    flatten_union_arms(s, schemas_by_name, &mut BTreeSet::new(), &mut arms);
                    arms.iter().any(|a| is_float_based(a)) && !arms.iter().any(|a| is_int_based(a))
                } else {
                    is_float_based(s) && !is_int_based(s)
                };
                if wants_float_only {
                    if let Some(f) = bigint_to_exact_f64(&b) {
                        return CoreValue::Float(f);
                    }
                }
            }
            CoreValue::Int(b)
        }
        CoreValue::Array(items) => {
            let elem = resolved.and_then(|s| pick_array_elem_schema(s, schemas_by_name));
            CoreValue::Array(
                items
                    .into_iter()
                    .map(|it| core_value_coerce_for_schema(it, elem, schemas_by_name))
                    .collect(),
            )
        }
        CoreValue::Object(entries) => {
            let eff = resolved.map(|s| {
                if s.kind() == HostKindTag::Union {
                    pick_union_object_arm(s, &entries, schemas_by_name).unwrap_or(s)
                } else {
                    s
                }
            });
            let coerced = entries
                .into_iter()
                .map(|(k, v)| {
                    let mem_schema = eff.and_then(|s| lookup_member_schema(s, &k, schemas_by_name));
                    (
                        k,
                        core_value_coerce_for_schema(v, mem_schema, schemas_by_name),
                    )
                })
                .collect();
            CoreValue::Object(coerced)
        }
        other => other,
    }
}

fn resolve_schema_target<'a>(
    mut cur: &'a SchemaType,
    schemas_by_name: &'a IndexMap<String, SchemaType>,
) -> &'a SchemaType {
    let mut seen = BTreeSet::new();
    while seen.insert(cur.ptr_id()) {
        match cur.kind() {
            HostKindTag::Optional | HostKindTag::Default | HostKindTag::Refine => {
                if let Some(inner) = &cur.inner.inner_schema {
                    cur = inner;
                    continue;
                }
            }
            HostKindTag::RefType => {
                if let Some(target) = &cur.inner.ref_target {
                    cur = target;
                    continue;
                }
                if let Some(nm) = &cur.inner.ref_target_name {
                    if let Some(hit) = schemas_by_name.get(nm) {
                        cur = hit;
                        continue;
                    }
                }
            }
            HostKindTag::Nullable => {
                if let Some(inner) = &cur.inner.nullable_inner {
                    cur = inner;
                    continue;
                }
            }
            _ => {}
        }
        break;
    }
    cur
}

// ---------------- TypeCompiler & CompiledSchema ----------------

/// Compiled, warm schema validator/evaluator backed by [`CompiledModel`] and a fast structural path.
#[derive(Clone)]
pub struct CompiledSchema {
    compiled_model: CompiledModel,
    envelope: IrEnvelope,
    root_schema: SchemaType,
    schemas_by_name: IndexMap<String, SchemaType>,
    anon_root_name: Option<String>,
    default_engine_mode: EngineMode,
    /// `true` when every declaration in the schema uses only pure structural checks.
    pub is_pure_structural: bool,
    fast_plan: Option<Rc<CompiledFastPlan>>,
    rel_plan: Option<Rc<CompiledRelPlan>>,
    std_opts: StandardOptions,
}

impl CompiledSchema {
    /// Borrow the underlying `decl-ir/v1` envelope.
    pub fn to_ir(&self) -> &IrEnvelope {
        &self.envelope
    }

    /// Borrow the warm [`CompiledModel`] holding cached query programs.
    pub fn model(&self) -> &CompiledModel {
        &self.compiled_model
    }

    /// Root schema descriptor used to compile this validator.
    pub fn root_schema(&self) -> &SchemaType {
        &self.root_schema
    }

    /// Return a new [`CompiledSchema`] view with updated [`StandardOptions`].
    pub fn with_standard_options(&self, options: StandardOptions) -> Self {
        Self {
            compiled_model: self.compiled_model.clone(),
            envelope: self.envelope.clone(),
            root_schema: self.root_schema.clone(),
            schemas_by_name: self.schemas_by_name.clone(),
            anon_root_name: self.anon_root_name.clone(),
            default_engine_mode: self.default_engine_mode,
            is_pure_structural: self.is_pure_structural,
            fast_plan: self.fast_plan.clone(),
            rel_plan: self.rel_plan.clone(),
            std_opts: options,
        }
    }

    /// Validate using Standard Schema-style result & `fail_on_warn` behavior.
    pub fn standard_validate(&self, input: impl IntoCoreValue) -> StandardResult<CoreValue> {
        let res = self.safe_parse(input, None);
        let fail_issues: Vec<SchemaIssue> = if self.std_opts.fail_on_warn {
            res.issues.clone()
        } else {
            res.issues
                .iter()
                .filter(|i| i.severity == IrSeverity::Error)
                .cloned()
                .collect()
        };
        if !res.ok || !fail_issues.is_empty() {
            return StandardResult::Failure(
                fail_issues
                    .into_iter()
                    .map(|i| StandardIssue {
                        message: i.message,
                        path: if i.path.is_empty() {
                            None
                        } else {
                            Some(i.path)
                        },
                    })
                    .collect(),
            );
        }
        StandardResult::Success(res.value.expect("ok outcome carries value"))
    }

    fn run_fast(&self, raw: &CoreValue) -> ValidationOutcome<CoreValue> {
        let plan = self.fast_plan.as_ref().expect("fast_plan");
        let mut fast_diags = Vec::new();
        let out_val = plan.validate(raw, &mut fast_diags);
        let (issues, warnings, has_error) = fast_diags_to_issues(fast_diags);
        if has_error {
            return ValidationOutcome {
                ok: false,
                value: None,
                issues,
                warnings,
            };
        }
        ValidationOutcome {
            ok: true,
            value: out_val,
            warnings,
            issues,
        }
    }

    fn run_core(&self, input: CoreInput) -> ValidationOutcome<CoreValue> {
        let mut inputs = IndexMap::new();
        inputs.insert("__value".to_string(), input);
        let opts = EvaluateOptions {
            inputs,
            outputs: vec!["__value".to_string()],
        };
        let res = self.compiled_model.evaluate_value_only(&opts);
        let issues: Vec<SchemaIssue> = res
            .diagnostics
            .iter()
            .map(|d| core_diag_to_schema_issue(d, Some("__value")))
            .collect();
        let warnings = issues
            .iter()
            .filter(|i| i.severity != IrSeverity::Error)
            .cloned()
            .collect();
        if !res.ok {
            return ValidationOutcome {
                ok: false,
                value: None,
                issues,
                warnings,
            };
        }
        let mut outputs_map = res.outputs_value;
        let val = outputs_map.shift_remove("__value");
        ValidationOutcome {
            ok: true,
            value: val,
            warnings,
            issues,
        }
    }

    /// Non-throwing validation & evaluation of an in-memory host value.
    pub fn safe_parse(
        &self,
        input: impl IntoCoreValue,
        options: Option<&ParseOptions>,
    ) -> ValidationOutcome<CoreValue> {
        let mode = options
            .and_then(|o| o.engine_mode)
            .unwrap_or(self.default_engine_mode);
        let raw = input.into_core_value();
        if mode == EngineMode::Auto && self.is_pure_structural && self.fast_plan.is_some() {
            return self.run_fast(&raw);
        }
        if mode == EngineMode::Auto && !self.is_pure_structural {
            if let Some(rel) = &self.rel_plan {
                if let Some(res) = rel.run_core(&raw, true) {
                    return res;
                }
            }
        }
        let coerced =
            core_value_coerce_for_schema(raw, Some(&self.root_schema), &self.schemas_by_name);
        self.run_core(CoreInput::Value(coerced))
    }

    /// Validate and return the evaluated [`CoreValue`], or return [`SchemaError`] on error.
    pub fn parse(
        &self,
        input: impl IntoCoreValue,
        options: Option<&ParseOptions>,
    ) -> Result<CoreValue, SchemaError> {
        let res = self.safe_parse(input, options);
        if !res.ok {
            return Err(SchemaError::new(res.issues, None));
        }
        Ok(res.value.expect("ok validation produces value"))
    }

    /// Validate and decode the output directly into a strongly-typed Rust value `T`.
    pub fn parse_as<T: FromCoreValue>(
        &self,
        input: impl IntoCoreValue,
        options: Option<&ParseOptions>,
    ) -> Result<T, SchemaError> {
        let val = self.parse(input, options)?;
        T::from_core_value(&val).map_err(|issue| SchemaError::new(vec![issue], None))
    }

    /// Validate an in-memory host value and return normalized [`SchemaIssue`] diagnostics.
    pub fn validate(
        &self,
        input: impl IntoCoreValue,
        options: Option<&ParseOptions>,
    ) -> Vec<SchemaIssue> {
        self.safe_parse(input, options).issues
    }

    /// Zero-cloning boolean validity check over an existing [`CoreValue`] reference.
    pub fn check_ref(&self, input: &CoreValue, options: Option<&ParseOptions>) -> bool {
        let mode = options
            .and_then(|o| o.engine_mode)
            .unwrap_or(self.default_engine_mode);
        if mode == EngineMode::Auto {
            if self.is_pure_structural {
                if let Some(plan) = &self.fast_plan {
                    return plan.check(input);
                }
            } else if let Some(rel) = &self.rel_plan {
                if let Some(res) = rel.run_core(input, false) {
                    return res.ok && !(self.std_opts.fail_on_warn && !res.warnings.is_empty());
                }
            }
        }
        let res = self.safe_parse(input.clone(), options);
        res.ok && !(self.std_opts.fail_on_warn && !res.warnings.is_empty())
    }

    /// Return `true` when `input` passes validation without blocking diagnostics.
    pub fn check(&self, input: impl IntoCoreValue, options: Option<&ParseOptions>) -> bool {
        let cv = input.into_core_value();
        self.check_ref(&cv, options)
    }

    /// Assert that `input` is valid, returning [`SchemaError`] with structured diagnostics if invalid.
    pub fn assert_valid(
        &self,
        input: impl IntoCoreValue,
        options: Option<&ParseOptions>,
    ) -> Result<(), SchemaError> {
        let cv = input.into_core_value();
        let mode = options
            .and_then(|o| o.engine_mode)
            .unwrap_or(self.default_engine_mode);
        if mode == EngineMode::Auto {
            if self.is_pure_structural {
                if let Some(plan) = &self.fast_plan {
                    if plan.check(&cv) {
                        return Ok(());
                    }
                }
            } else if let Some(rel) = &self.rel_plan {
                if let Some(res) = rel.run_core(&cv, false) {
                    if !res.ok || (self.std_opts.fail_on_warn && !res.warnings.is_empty()) {
                        return Err(SchemaError::new(res.issues, None));
                    }
                    return Ok(());
                }
            }
        }
        let res = self.safe_parse(cv, options);
        if !res.ok || (self.std_opts.fail_on_warn && !res.warnings.is_empty()) {
            return Err(SchemaError::new(res.issues, None));
        }
        Ok(())
    }

    /// Non-throwing validation & evaluation of a raw JSON text payload.
    pub fn safe_parse_json(
        &self,
        json_text: &str,
        options: Option<&ParseOptions>,
    ) -> ValidationOutcome<CoreValue> {
        let mode = options
            .and_then(|o| o.engine_mode)
            .unwrap_or(self.default_engine_mode);
        if mode == EngineMode::Auto
            && ((self.is_pure_structural && self.fast_plan.is_some())
                || (!self.is_pure_structural && self.rel_plan.is_some()))
        {
            let parsed = validate_json_rfc8259(json_text)
                .and_then(|()| read_json(json_text).map_err(fail_msg));
            let raw = match parsed {
                Ok(v) => v,
                Err(_) => {
                    let issue = SchemaIssue {
                        code: Some("E6004".into()),
                        id: None,
                        severity: IrSeverity::Error,
                        message: "bound document is not well-formed JSON".into(),
                        path: Vec::new(),
                        decl_path: "$".into(),
                    };
                    return ValidationOutcome {
                        ok: false,
                        value: None,
                        issues: vec![issue],
                        warnings: Vec::new(),
                    };
                }
            };
            let Ok(cv) = value_to_core_value(&raw) else {
                let issue = SchemaIssue {
                    code: Some("E6004".into()),
                    id: None,
                    severity: IrSeverity::Error,
                    message: "bound document is not well-formed JSON".into(),
                    path: Vec::new(),
                    decl_path: "$".into(),
                };
                return ValidationOutcome {
                    ok: false,
                    value: None,
                    issues: vec![issue],
                    warnings: Vec::new(),
                };
            };
            if self.is_pure_structural && self.fast_plan.is_some() {
                return self.run_fast(&cv);
            }
            if let Some(rel) = &self.rel_plan {
                if let Some(res) = rel.run_core(&cv, true) {
                    return res;
                }
            }
        }
        self.run_core(CoreInput::Json(json_text.to_string()))
    }

    /// Validate raw JSON text and return the evaluated [`CoreValue`], or [`SchemaError`].
    pub fn parse_json(
        &self,
        json_text: &str,
        options: Option<&ParseOptions>,
    ) -> Result<CoreValue, SchemaError> {
        let res = self.safe_parse_json(json_text, options);
        if !res.ok {
            return Err(SchemaError::new(res.issues, None));
        }
        Ok(res.value.expect("ok validation produces value"))
    }

    /// Validate raw JSON text and decode the result into a typed Rust value `T`.
    pub fn parse_json_as<T: FromCoreValue>(
        &self,
        json_text: &str,
        options: Option<&ParseOptions>,
    ) -> Result<T, SchemaError> {
        let val = self.parse_json(json_text, options)?;
        T::from_core_value(&val).map_err(|issue| SchemaError::new(vec![issue], None))
    }

    /// Validate raw JSON text and return normalized [`SchemaIssue`] diagnostics.
    pub fn validate_json(
        &self,
        json_text: &str,
        options: Option<&ParseOptions>,
    ) -> Vec<SchemaIssue> {
        self.safe_parse_json(json_text, options).issues
    }

    fn strip_spec(&self) -> StripRootSpec {
        StripRootSpec {
            input_name: Some("__value".into()),
            type_name: self.anon_root_name.clone(),
        }
    }

    /// Return the static compile-time bidirectional dependency graph across schema elements.
    pub fn dependencies(&self) -> StaticDependencyGraph {
        let spec = self.strip_spec();
        self.compiled_model.dependencies(Some(&spec))
    }

    /// Return upstream dependencies read or referenced by `id`.
    pub fn deps_of(&self, id: &str, transitive: bool) -> Vec<String> {
        let opts = DependencyQueryOptions {
            transitive,
            strip_root: Some(self.strip_spec()),
        };
        self.compiled_model.deps_of(id, &opts)
    }

    /// Return downstream dependents impacted by `id`.
    pub fn dependents_of(&self, id: &str, transitive: bool) -> Vec<String> {
        let opts = DependencyQueryOptions {
            transitive,
            strip_root: Some(self.strip_spec()),
        };
        self.compiled_model.dependents_of(id, &opts)
    }

    /// Evaluate and return the full runtime instance/reference/constraint dependency trace.
    pub fn trace_dependencies(&self, input: impl IntoCoreValue) -> RuntimeDependencyTrace {
        let coerced = core_value_coerce_for_schema(
            input.into_core_value(),
            Some(&self.root_schema),
            &self.schemas_by_name,
        );
        self.trace_dependencies_input(CoreInput::Value(coerced))
    }

    /// Evaluate JSON text and return the full runtime instance/reference/constraint trace.
    pub fn trace_dependencies_json(&self, json_text: &str) -> RuntimeDependencyTrace {
        self.trace_dependencies_input(CoreInput::Json(json_text.to_string()))
    }

    fn trace_dependencies_input(&self, core_input: CoreInput) -> RuntimeDependencyTrace {
        let mut inputs = IndexMap::new();
        inputs.insert("__value".to_string(), core_input);
        let opts = TraceOptions {
            strip_root: Some("__value".into()),
            outputs: Some(vec!["__value".to_string()]),
        };
        let mut trace = self.compiled_model.trace_dependencies(&inputs, &opts);
        if trace.ok {
            if let Some(val) = trace
                .outputs_value
                .as_ref()
                .and_then(|m| m.get("__value"))
                .cloned()
            {
                trace.value = Some(val);
            }
        }
        trace
    }
}

#[cfg(feature = "serde")]
/// Convert a `serde_json::Value` into a [`CoreValue`].
pub fn serde_value_to_core_value(val: &serde_json::Value) -> CoreValue {
    match val {
        serde_json::Value::Null => CoreValue::Null,
        serde_json::Value::Bool(b) => CoreValue::Bool(*b),
        serde_json::Value::String(s) => CoreValue::Str(s.clone()),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                CoreValue::Int(BigInt::from(i))
            } else if let Some(u) = n.as_u64() {
                CoreValue::Int(BigInt::from(u))
            } else {
                let f = n.as_f64().unwrap_or(0.0);
                CoreValue::Float(if f == 0.0 { 0.0 } else { f })
            }
        }
        serde_json::Value::Array(items) => {
            CoreValue::Array(items.iter().map(serde_value_to_core_value).collect())
        }
        serde_json::Value::Object(map) => CoreValue::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), serde_value_to_core_value(v)))
                .collect(),
        ),
    }
}

#[cfg(feature = "serde")]
/// Convert a [`CoreValue`] into a `serde_json::Value`, failing with `E5008` on integers outside `i64`/`u64`.
pub fn core_value_to_serde_value(
    val: &CoreValue,
    path: &[PathSeg],
) -> Result<serde_json::Value, SchemaIssue> {
    match val {
        CoreValue::Null => Ok(serde_json::Value::Null),
        CoreValue::Bool(b) => Ok(serde_json::Value::Bool(*b)),
        CoreValue::Str(s) => Ok(serde_json::Value::String(s.clone())),
        CoreValue::Int(b) => {
            if let Ok(i) = i64::try_from(b) {
                Ok(serde_json::Value::Number(serde_json::Number::from(i)))
            } else if let Ok(u) = u64::try_from(b) {
                Ok(serde_json::Value::Number(serde_json::Number::from(u)))
            } else {
                Err(decode_issue(
                    Some("E5008"),
                    format!("integer {b} exceeds serde_json integer range; decode via CoreValue or num_bigint::BigInt"),
                    path,
                ))
            }
        }
        CoreValue::Float(f) => serde_json::Number::from_f64(*f)
            .map(serde_json::Value::Number)
            .ok_or_else(|| decode_issue(Some("E4001"), "non-finite float in serde output", path)),
        CoreValue::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for (i, it) in items.iter().enumerate() {
                let mut child = path.to_vec();
                child.push(PathSeg::Index(i));
                out.push(core_value_to_serde_value(it, &child)?);
            }
            Ok(serde_json::Value::Array(out))
        }
        CoreValue::Object(entries) => {
            let mut map = serde_json::Map::with_capacity(entries.len());
            for (k, v) in entries {
                let mut child = path.to_vec();
                child.push(PathSeg::Key(k.clone()));
                map.insert(k.clone(), core_value_to_serde_value(v, &child)?);
            }
            Ok(serde_json::Value::Object(map))
        }
    }
}

#[cfg(feature = "serde")]
impl CompiledSchema {
    /// Zero-allocation boolean validity check directly over a `serde_json::Value`.
    pub fn check_serde(&self, value: &serde_json::Value, options: Option<&ParseOptions>) -> bool {
        let mode = options
            .and_then(|o| o.engine_mode)
            .unwrap_or(self.default_engine_mode);
        if mode == EngineMode::Auto {
            if self.is_pure_structural {
                if let Some(plan) = &self.fast_plan {
                    return plan.check_serde(value);
                }
            } else if let Some(rel) = &self.rel_plan {
                if let Some(res) = rel.run_serde(value, false) {
                    return res.ok && !(self.std_opts.fail_on_warn && !res.warnings.is_empty());
                }
            }
        }
        let res = self.safe_parse(serde_value_to_core_value(value), options);
        res.ok && !(self.std_opts.fail_on_warn && !res.warnings.is_empty())
    }

    /// Assert that a `serde_json::Value` is valid, returning [`SchemaError`] on error without cloning valid structural inputs.
    pub fn assert_serde(
        &self,
        value: &serde_json::Value,
        options: Option<&ParseOptions>,
    ) -> Result<(), SchemaError> {
        let mode = options
            .and_then(|o| o.engine_mode)
            .unwrap_or(self.default_engine_mode);
        if mode == EngineMode::Auto {
            if self.is_pure_structural {
                if let Some(plan) = &self.fast_plan {
                    if plan.check_serde(value) {
                        return Ok(());
                    }
                    let res = self.safe_parse_serde(value, options);
                    if !res.ok {
                        return Err(SchemaError::new(res.issues, None));
                    }
                    return Ok(());
                }
            } else if let Some(rel) = &self.rel_plan {
                if let Some(res) = rel.run_serde(value, false) {
                    if !res.ok || (self.std_opts.fail_on_warn && !res.warnings.is_empty()) {
                        return Err(SchemaError::new(res.issues, None));
                    }
                    return Ok(());
                }
            }
        }
        let res = self.safe_parse(serde_value_to_core_value(value), options);
        if !res.ok || (self.std_opts.fail_on_warn && !res.warnings.is_empty()) {
            return Err(SchemaError::new(res.issues, None));
        }
        Ok(())
    }

    /// Validate and normalize a [`serde_json::Value`] without round-tripping through [`CoreValue`] when a fast plan applies.
    pub fn safe_parse_serde(
        &self,
        value: &serde_json::Value,
        options: Option<&ParseOptions>,
    ) -> ValidationOutcome<serde_json::Value> {
        let mode = options
            .and_then(|o| o.engine_mode)
            .unwrap_or(self.default_engine_mode);
        if mode == EngineMode::Auto {
            if self.is_pure_structural {
                if let Some(plan) = &self.fast_plan {
                    if plan.check_serde(value) {
                        return ValidationOutcome {
                            ok: true,
                            value: Some(plan.normalize_serde(value)),
                            warnings: Vec::new(),
                            issues: Vec::new(),
                        };
                    }
                    let mut fast_diags = Vec::new();
                    let out_val = plan.validate_serde(value, &mut fast_diags);
                    let (issues, warnings, has_error) = fast_diags_to_issues(fast_diags);
                    if has_error || out_val.is_none() {
                        return ValidationOutcome {
                            ok: false,
                            value: None,
                            issues,
                            warnings,
                        };
                    }
                    return ValidationOutcome {
                        ok: true,
                        value: out_val,
                        warnings,
                        issues,
                    };
                }
            } else if let Some(rel) = &self.rel_plan {
                if let Some(res) = rel.run_serde(value, true) {
                    return res;
                }
            }
        }
        let res = self.safe_parse(serde_value_to_core_value(value), options);
        if !res.ok {
            return ValidationOutcome {
                ok: false,
                value: None,
                issues: res.issues,
                warnings: res.warnings,
            };
        }
        let out = res.value.expect("ok validation produces value");
        match core_value_to_serde_value(&out, &[]) {
            Ok(sv) => ValidationOutcome {
                ok: true,
                value: Some(sv),
                warnings: res.warnings,
                issues: res.issues,
            },
            Err(issue) => {
                let mut issues = res.issues;
                issues.push(issue);
                ValidationOutcome {
                    ok: false,
                    value: None,
                    issues,
                    warnings: res.warnings,
                }
            }
        }
    }

    /// Validate a `serde_json::Value` document and return normalized issues.
    pub fn validate_serde(
        &self,
        value: &serde_json::Value,
        options: Option<&ParseOptions>,
    ) -> Vec<SchemaIssue> {
        let mode = options
            .and_then(|o| o.engine_mode)
            .unwrap_or(self.default_engine_mode);
        if mode == EngineMode::Auto {
            if self.is_pure_structural {
                if let Some(plan) = &self.fast_plan {
                    if plan.check_serde(value) {
                        return Vec::new();
                    }
                    return self.safe_parse_serde(value, options).issues;
                }
            } else if let Some(rel) = &self.rel_plan {
                if let Some(res) = rel.run_serde(value, false) {
                    return res.issues;
                }
            }
        }
        self.safe_parse(serde_value_to_core_value(value), options)
            .issues
    }

    /// Validate a `serde_json::Value` and convert the evaluated result back to `serde_json::Value`.
    pub fn parse_serde(
        &self,
        value: &serde_json::Value,
        options: Option<&ParseOptions>,
    ) -> Result<serde_json::Value, SchemaError> {
        let mode = options
            .and_then(|o| o.engine_mode)
            .unwrap_or(self.default_engine_mode);
        if mode == EngineMode::Auto && (self.fast_plan.is_some() || self.rel_plan.is_some()) {
            let res = self.safe_parse_serde(value, options);
            if !res.ok {
                return Err(SchemaError::new(res.issues, None));
            }
            return Ok(res.value.expect("ok validation produces value"));
        }
        let out = self.parse(serde_value_to_core_value(value), options)?;
        core_value_to_serde_value(&out, &[]).map_err(|issue| SchemaError::new(vec![issue], None))
    }

    /// Validate a `serde_json::Value` and deserialize into any `serde::de::DeserializeOwned` target `T`.
    pub fn parse_serde_as<T: serde::de::DeserializeOwned>(
        &self,
        value: &serde_json::Value,
        options: Option<&ParseOptions>,
    ) -> Result<T, SchemaError> {
        let mode = options
            .and_then(|o| o.engine_mode)
            .unwrap_or(self.default_engine_mode);
        if mode == EngineMode::Auto {
            if self.is_pure_structural {
                if let Some(plan) = &self.fast_plan {
                    if plan.check_serde(value) {
                        return T::deserialize(value).map_err(|err| {
                            SchemaError::new(
                                vec![decode_issue(
                                    Some("E4001"),
                                    format!("serde decode error: {err}"),
                                    &[],
                                )],
                                None,
                            )
                        });
                    }
                    let res = self.safe_parse_serde(value, options);
                    if !res.ok {
                        return Err(SchemaError::new(res.issues, None));
                    }
                    let sv = res.value.expect("ok validation produces value");
                    return serde_json::from_value(sv).map_err(|err| {
                        SchemaError::new(
                            vec![decode_issue(
                                Some("E4001"),
                                format!("serde decode error: {err}"),
                                &[],
                            )],
                            None,
                        )
                    });
                }
            } else if let Some(rel) = &self.rel_plan {
                if let Some(res) = rel.run_serde(value, true) {
                    if !res.ok {
                        return Err(SchemaError::new(res.issues, None));
                    }
                    let sv = res.value.expect("ok validation produces value");
                    return serde_json::from_value(sv).map_err(|err| {
                        SchemaError::new(
                            vec![decode_issue(
                                Some("E4001"),
                                format!("serde decode error: {err}"),
                                &[],
                            )],
                            None,
                        )
                    });
                }
            }
        }
        let out = self.parse(serde_value_to_core_value(value), options)?;
        let sv = core_value_to_serde_value(&out, &[])
            .map_err(|issue| SchemaError::new(vec![issue], None))?;
        serde_json::from_value(sv).map_err(|err| {
            SchemaError::new(
                vec![decode_issue(
                    Some("E4001"),
                    format!("serde decode error: {err}"),
                    &[],
                )],
                None,
            )
        })
    }
}

/// Entry compiler turning [`SchemaType`] or [`SchemaCompileInput`] into a warm [`CompiledSchema`].
pub struct TypeCompiler;

impl TypeCompiler {
    /// Compile a single root [`SchemaType`] into a warm [`CompiledSchema`].
    pub fn compile(
        root: &SchemaType,
        options: Option<&SchemaCompileOptions>,
    ) -> Result<CompiledSchema, SchemaError> {
        Self::compile_spec(&SchemaCompileInput::from_root(root), options)
    }

    /// Compile a full [`SchemaCompileInput`] universe into a warm [`CompiledSchema`].
    pub fn compile_spec(
        spec: &SchemaCompileInput,
        options: Option<&SchemaCompileOptions>,
    ) -> Result<CompiledSchema, SchemaError> {
        let engine_mode = options
            .and_then(|o| o.engine_mode)
            .or(spec.engine_mode)
            .unwrap_or(EngineMode::Auto);
        let bundle = build_schema_ir_envelope(spec, options);
        let compile_opts = CompileOptions::default();
        let res: CompileResult = compile_model(&bundle.envelope, &compile_opts);
        let Some(model) = res.model else {
            let issues: Vec<SchemaIssue> = res
                .diagnostics
                .iter()
                .map(|d| core_diag_to_schema_issue(d, Some("__value")))
                .collect();
            let first_msg = issues
                .first()
                .map(|i| i.message.as_str())
                .unwrap_or("error");
            return Err(SchemaError::new(
                issues.clone(),
                Some(format!("schema compilation failed: {first_msg}")),
            ));
        };
        if !res.ok {
            let issues: Vec<SchemaIssue> = res
                .diagnostics
                .iter()
                .map(|d| core_diag_to_schema_issue(d, Some("__value")))
                .collect();
            let msg = format!(
                "schema compilation failed: {}",
                issues
                    .first()
                    .map(|i| i.message.as_str())
                    .unwrap_or("error")
            );
            return Err(SchemaError::new(issues, Some(msg)));
        }
        let pure = is_pure_structural_envelope(&bundle.envelope);
        let fast_plan = if pure {
            model
                .resolve_input_rt("__value")
                .map(|rt| Rc::new(FastCompiler::compile(&rt)))
        } else {
            None
        };
        let rel_plan = if pure {
            None
        } else {
            compile_rel_plan(&model).map(Rc::new)
        };
        Ok(CompiledSchema {
            compiled_model: model,
            envelope: bundle.envelope,
            root_schema: bundle.root_schema,
            schemas_by_name: bundle.schemas_by_name,
            anon_root_name: bundle.anon_root_name,
            default_engine_mode: engine_mode,
            is_pure_structural: pure,
            fast_plan,
            rel_plan,
            std_opts: StandardOptions::default(),
        })
    }

    /// Validate a `decl-ir/v1` envelope structurally without linking or evaluating.
    pub fn validate_ir(envelope: &IrEnvelope) -> Vec<CoreDiagnostic> {
        validate_ir_envelope(envelope, &envelope.entry)
    }
}
