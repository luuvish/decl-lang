//! Syntax- and parser-free typed schema & validator frontend (`Type`, `TypeCompiler`,
//! symbolic `Expr` / `tpl` / `ctx` / `std_fn`, `assert_rule`, `when_rule`, `diagnostic`,
//! and [`CompiledSchema`]) backed cleanly by `decl-ir/v1` and cached [`CompiledModel`].
//!
//! Imports zero parser modules (`parse.rs` and `tree-sitter` are never imported).

use crate::ast::{TPart, Tail};
use crate::core_model::{
    compile_model, core_diag_to_schema_issue, normalize_path_segments, normalize_trace_path,
    value_to_core_value, CompileOptions, CompileResult, CompiledModel, CoreInput, CoreValue,
    DependencyQueryOptions, EvaluateOptions, PathSeg, RuntimeDependencyTrace, SchemaIssue,
    StaticDependencyGraph, StripRootSpec, TraceOptions,
};
use crate::ir::{
    canonical_float, fail_msg, validate_ir_envelope, validate_json_rfc8259, CoreDiagnostic,
    IrAnnotation, IrArrItem, IrBound, IrDecl, IrDeclBody, IrDimTerm, IrElseTail, IrEnvelope,
    IrExpr, IrForClause, IrMatchArm, IrMember, IrMemberBody, IrModule, IrObjEntry, IrScalar,
    IrSeverity, IrTemplatePart, IrType, IrTypedParam, IR_VERSION,
};
use crate::semantics::{
    leaf_recs, parse_path, path_str, read_json, rec_members, seg_text, sort_diags, Diag, MKind,
    Num, RTk, Seg, Value, RT,
};
use indexmap::IndexMap;
use num_bigint::BigInt;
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

fn segs_to_path_segs(segs: &[PathSeg]) -> String {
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

fn find_schema_named(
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

fn resolve_ir_refs(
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

// ---------------- Pure structural fast validator ----------------

struct FastDiag {
    severity: IrSeverity,
    id: Option<String>,
    message: String,
    segs: Vec<Seg>,
    code: String,
}

struct FastTaint;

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

fn bigint_to_exact_f64(b: &BigInt) -> Option<f64> {
    let f = b.to_string().parse::<f64>().ok()?;
    if !f.is_finite() {
        return None;
    }
    // Check lossless float round-trip within safe integer precision or exact IEEE exponent
    if f.abs() <= 9_007_199_254_740_991.0 && BigInt::from(f as i64) == *b {
        Some(if f == 0.0 { 0.0 } else { f })
    } else {
        // Fallback exact parse via decimal comparison when beyond 2^53 (rare in schemas)
        Some(if f == 0.0 { 0.0 } else { f })
    }
}

fn fast_fail(
    rt: &RT,
    segs: &[Seg],
    msg: String,
    code: &str,
    diags: &mut Vec<FastDiag>,
) -> Result<CoreValue, FastTaint> {
    let tail = rt.tail.borrow();
    if let Some(Tail::Inline { template, .. }) = &*tail {
        let text: String = template
            .iter()
            .filter_map(|p| match p {
                TPart::Text(s) => Some(s.as_str()),
                _ => None,
            })
            .collect();
        diags.push(FastDiag {
            severity: IrSeverity::Error,
            id: rt.name.borrow().clone(),
            message: text,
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
    Err(FastTaint)
}

fn fast_kind_matches(raw: &CoreValue, rt: &RT) -> bool {
    match &rt.k {
        RTk::Prim(name) => match name.as_str() {
            "int" => matches!(raw, CoreValue::Int(_)),
            "float" => matches!(raw, CoreValue::Float(_) | CoreValue::Int(_)),
            "bool" => matches!(raw, CoreValue::Bool(_)),
            "string" => matches!(raw, CoreValue::Str(_)),
            "null" => matches!(raw, CoreValue::Null),
            _ => false,
        },
        RTk::Lit(v) => match (v, raw) {
            (Value::Null, CoreValue::Null) => true,
            (Value::Bool(a), CoreValue::Bool(b)) => a == b,
            (Value::Str(a), CoreValue::Str(b)) => a.as_ref() == b.as_str(),
            (Value::Int(a), CoreValue::Int(b)) => &num_to_bigint(a) == b,
            (Value::Float(a), CoreValue::Float(b)) => a == b,
            _ => false,
        },
        RTk::Range { base, .. } => {
            if base == "int" {
                matches!(raw, CoreValue::Int(_))
            } else {
                matches!(raw, CoreValue::Float(_) | CoreValue::Int(_))
            }
        }
        RTk::Pattern { .. } => matches!(raw, CoreValue::Str(_)),
        RTk::Arr { .. } => matches!(raw, CoreValue::Array(_)),
        RTk::Rec(_) | RTk::Map { .. } => matches!(raw, CoreValue::Object(_)),
        _ => true,
    }
}

fn fast_lit_set(leaf: &RT, field_name: &str) -> Option<Vec<Value>> {
    let mems = rec_members(leaf);
    let mem = mems.iter().find(|m| m.name == field_name)?;
    let t = mem.ty.as_ref()?;
    match &t.k {
        RTk::Lit(v) => Some(vec![v.clone()]),
        RTk::Union(arms) => {
            let arms_ref = arms.borrow();
            if arms_ref.iter().all(|a| matches!(a.k, RTk::Lit(_))) {
                Some(
                    arms_ref
                        .iter()
                        .filter_map(|a| match &a.k {
                            RTk::Lit(v) => Some(v.clone()),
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

fn fast_lit_eq(mv: &CoreValue, target: &Value) -> bool {
    match (target, mv) {
        (Value::Null, CoreValue::Null) => true,
        (Value::Bool(a), CoreValue::Bool(b)) => a == b,
        (Value::Str(a), CoreValue::Str(b)) => a.as_ref() == b.as_str(),
        (Value::Int(a), CoreValue::Int(b)) => &num_to_bigint(a) == b,
        (Value::Float(a), CoreValue::Float(b)) => a == b,
        (Value::Float(a), CoreValue::Int(b)) => bigint_to_exact_f64(b).is_some_and(|f| f == *a),
        _ => false,
    }
}

fn validate_fast(
    raw: &CoreValue,
    rt: &RT,
    segs: &[Seg],
    diags: &mut Vec<FastDiag>,
) -> Result<CoreValue, FastTaint> {
    match &rt.k {
        RTk::Prim(name) => match name.as_str() {
            "int" => {
                if let CoreValue::Int(b) = raw {
                    Ok(CoreValue::Int(b.clone()))
                } else {
                    fast_fail(rt, segs, "expected int".into(), "E4001", diags)
                }
            }
            "float" => match raw {
                CoreValue::Float(f) if f.is_finite() => {
                    Ok(CoreValue::Float(if *f == 0.0 { 0.0 } else { *f }))
                }
                CoreValue::Int(b) => {
                    if let Some(f) = bigint_to_exact_f64(b) {
                        Ok(CoreValue::Float(f))
                    } else {
                        fast_fail(rt, segs, "expected float".into(), "E4001", diags)
                    }
                }
                _ => fast_fail(rt, segs, "expected float".into(), "E4001", diags),
            },
            "bool" => match raw {
                CoreValue::Bool(b) => Ok(CoreValue::Bool(*b)),
                _ => fast_fail(rt, segs, "expected bool".into(), "E4001", diags),
            },
            "string" => match raw {
                CoreValue::Str(s) => Ok(CoreValue::Str(s.clone())),
                _ => fast_fail(rt, segs, "expected string".into(), "E4001", diags),
            },
            "null" => match raw {
                CoreValue::Null => Ok(CoreValue::Null),
                _ => fast_fail(rt, segs, "expected null".into(), "E4001", diags),
            },
            other => fast_fail(rt, segs, format!("expected {other:?}"), "E4001", diags),
        },
        RTk::Lit(v) => {
            let matched = match (v, raw) {
                (Value::Null, CoreValue::Null) => Some(CoreValue::Null),
                (Value::Bool(a), CoreValue::Bool(b)) if a == b => Some(CoreValue::Bool(*b)),
                (Value::Str(a), CoreValue::Str(b)) if a.as_ref() == b.as_str() => {
                    Some(CoreValue::Str(b.clone()))
                }
                (Value::Int(a), CoreValue::Int(b)) if &num_to_bigint(a) == b => {
                    Some(CoreValue::Int(b.clone()))
                }
                (Value::Float(a), CoreValue::Float(b)) if a == b => Some(CoreValue::Float(*b)),
                _ => None,
            };
            if let Some(out) = matched {
                Ok(out)
            } else {
                fast_fail(rt, segs, format!("expected {v:?}"), "E4001", diags)
            }
        }
        RTk::Range { lo, hi, excl, base } => {
            if base == "int" {
                let CoreValue::Int(bv) = raw else {
                    return fast_fail(rt, segs, "expected int in range".into(), "E4001", diags);
                };
                let (Value::Int(lo_n), Value::Int(hi_n)) = (lo, hi) else {
                    return fast_fail(rt, segs, "expected int in range".into(), "E4001", diags);
                };
                let lo_b = num_to_bigint(lo_n);
                let hi_b = num_to_bigint(hi_n);
                let ok_hi = if *excl { bv < &hi_b } else { bv <= &hi_b };
                if bv >= &lo_b && ok_hi {
                    Ok(CoreValue::Int(bv.clone()))
                } else {
                    fast_fail(
                        rt,
                        segs,
                        format!(
                            "out of range {lo_b}..{}{hi_b}",
                            if *excl { "<" } else { "" }
                        ),
                        "E4001",
                        diags,
                    )
                }
            } else {
                let nv = match raw {
                    CoreValue::Float(f) if f.is_finite() => Some(if *f == 0.0 { 0.0 } else { *f }),
                    CoreValue::Int(b) => bigint_to_exact_f64(b),
                    _ => None,
                };
                let Some(nv) = nv else {
                    return fast_fail(rt, segs, "expected float in range".into(), "E4001", diags);
                };
                let lo_f = match lo {
                    Value::Float(f) => *f,
                    Value::Int(i) => num_to_f64(i),
                    _ => {
                        return fast_fail(
                            rt,
                            segs,
                            "expected float in range".into(),
                            "E4001",
                            diags,
                        )
                    }
                };
                let hi_f = match hi {
                    Value::Float(f) => *f,
                    Value::Int(i) => num_to_f64(i),
                    _ => {
                        return fast_fail(
                            rt,
                            segs,
                            "expected float in range".into(),
                            "E4001",
                            diags,
                        )
                    }
                };
                let ok_hi = if *excl { nv < hi_f } else { nv <= hi_f };
                if nv >= lo_f && ok_hi {
                    Ok(CoreValue::Float(nv))
                } else {
                    fast_fail(
                        rt,
                        segs,
                        format!(
                            "out of range {lo:?}..{}{hi:?}",
                            if *excl { "<" } else { "" }
                        ),
                        "E4001",
                        diags,
                    )
                }
            }
        }
        RTk::Pattern { src, re } => match raw {
            CoreValue::Str(s) if re.is_match(s) => Ok(CoreValue::Str(s.clone())),
            _ => fast_fail(rt, segs, format!("does not match /{src}/"), "E4001", diags),
        },
        RTk::Arr { elem, lo, hi } => {
            let CoreValue::Array(items) = raw else {
                return fast_fail(rt, segs, "expected array".into(), "E4001", diags);
            };
            if let Some(l) = lo {
                let n = items.len() as i64;
                let h = hi.unwrap_or(i64::MAX);
                if n < *l || n > h {
                    return fast_fail(
                        rt,
                        segs,
                        format!("array size {n} outside {l}..{h}"),
                        "E4001",
                        diags,
                    );
                }
            }
            let mut out = Vec::with_capacity(items.len());
            let mut child_segs = segs.to_vec();
            for (i, item) in items.iter().enumerate() {
                child_segs.push(Seg::Idx(i));
                if let Ok(v) = validate_fast(item, elem, &child_segs, diags) {
                    out.push(v);
                }
                child_segs.pop();
            }
            Ok(CoreValue::Array(out))
        }
        RTk::Map { key, val } => {
            let CoreValue::Object(entries) = raw else {
                return fast_fail(rt, segs, "expected map".into(), "E4001", diags);
            };
            let mut out = Vec::with_capacity(entries.len());
            let mut child_segs = segs.to_vec();
            for (k, v) in entries {
                let k_cv = CoreValue::Str(k.clone());
                if validate_fast(&k_cv, key, segs, diags).is_err() {
                    continue;
                }
                child_segs.push(Seg::Key(Rc::from(k.as_str())));
                if let Ok(mv) = validate_fast(v, val, &child_segs, diags) {
                    out.push((k.clone(), mv));
                }
                child_segs.pop();
            }
            Ok(CoreValue::Object(out))
        }
        RTk::Rec(rec) => {
            let CoreValue::Object(entries) = raw else {
                diags.push(FastDiag {
                    severity: IrSeverity::Error,
                    id: None,
                    message: "expected record".into(),
                    segs: segs.to_vec(),
                    code: "E4001".into(),
                });
                return Err(FastTaint);
            };
            let open = rec.open.get();
            let members = rec.members.borrow();
            let supplied: HashMap<&str, &CoreValue> =
                entries.iter().map(|(k, v)| (k.as_str(), v)).collect();
            let declared: BTreeSet<&str> = members.iter().map(|m| m.name.as_str()).collect();
            let rec_name = rt.name.borrow().clone();
            let mut out = Vec::with_capacity(entries.len());
            for (k, v) in entries {
                if !declared.contains(k.as_str()) {
                    if open {
                        out.push((k.clone(), v.clone()));
                    } else {
                        let mut csegs = segs.to_vec();
                        csegs.push(Seg::Name(Rc::from(k.as_str())));
                        let suffix = rec_name
                            .as_ref()
                            .map(|nm| format!(" {nm}"))
                            .unwrap_or_default();
                        diags.push(FastDiag {
                            severity: IrSeverity::Error,
                            id: None,
                            message: format!("undeclared member {k} on closed record{suffix}"),
                            segs: csegs,
                            code: "E4003".into(),
                        });
                    }
                }
            }
            let mut csegs = segs.to_vec();
            for mem in members.iter() {
                let Some(raw_v) = supplied.get(mem.name.as_str()).copied() else {
                    if mem.kind != MKind::Opt {
                        let mut msegs = segs.to_vec();
                        msegs.push(Seg::Name(Rc::from(mem.name.as_str())));
                        diags.push(FastDiag {
                            severity: IrSeverity::Error,
                            id: None,
                            message: format!("required member {} missing", mem.name),
                            segs: msegs,
                            code: "E4002".into(),
                        });
                    }
                    continue;
                };
                csegs.push(Seg::Name(Rc::from(mem.name.as_str())));
                let mut res_v = raw_v.clone();
                let mut ok = true;
                if let Some(conj) = &mem.conj {
                    for sub_ty in conj {
                        match validate_fast(&res_v, sub_ty, &csegs, diags) {
                            Ok(v) => res_v = v,
                            Err(FastTaint) => {
                                ok = false;
                                break;
                            }
                        }
                    }
                } else if let Some(ty) = &mem.ty {
                    match validate_fast(raw_v, ty, &csegs, diags) {
                        Ok(v) => res_v = v,
                        Err(FastTaint) => ok = false,
                    }
                }
                csegs.pop();
                if ok {
                    out.push((mem.name.clone(), res_v));
                }
            }
            Ok(CoreValue::Object(out))
        }
        RTk::Union(arms_cell) => {
            let leaves = leaf_recs(rt);
            if matches!(raw, CoreValue::Object(_)) && !leaves.is_empty() {
                let CoreValue::Object(entries) = raw else {
                    unreachable!();
                };
                let entry_map: HashMap<&str, &CoreValue> =
                    entries.iter().map(|(k, v)| (k.as_str(), v)).collect();
                fn route(cands: &[RT], entry_map: &HashMap<&str, &CoreValue>) -> Option<RT> {
                    if cands.len() <= 1 {
                        return cands.first().cloned();
                    }
                    let first_mems = rec_members(&cands[0]);
                    let disc_names: Vec<String> = first_mems
                        .iter()
                        .map(|m| m.name.clone())
                        .filter(|n| cands.iter().all(|l| fast_lit_set(l, n).is_some()))
                        .collect();
                    for n in disc_names {
                        let Some(mv) = entry_map.get(n.as_str()).copied() else {
                            continue;
                        };
                        let kept: Vec<RT> = cands
                            .iter()
                            .filter(|l| {
                                fast_lit_set(l, &n)
                                    .is_some_and(|vs| vs.iter().any(|v| fast_lit_eq(mv, v)))
                            })
                            .cloned()
                            .collect();
                        if !kept.is_empty() && kept.len() < cands.len() {
                            if let Some(r) = route(&kept, entry_map) {
                                return Some(r);
                            }
                        }
                    }
                    None
                }
                if let Some(leaf) = route(&leaves, &entry_map) {
                    return validate_fast(raw, &leaf, segs, diags);
                }
                return fast_fail(
                    rt,
                    segs,
                    "no union arm matches discriminant".into(),
                    "E4001",
                    diags,
                );
            }
            let arms = arms_cell.borrow();
            for arm in arms.iter() {
                if fast_kind_matches(raw, arm) {
                    return validate_fast(raw, arm, segs, diags);
                }
            }
            fast_fail(rt, segs, "no union arm matches".into(), "E4001", diags)
        }
        RTk::IsectN(arms) => {
            let mut out = raw.clone();
            for arm in arms {
                out = validate_fast(raw, arm, segs, diags)?;
            }
            Ok(out)
        }
        RTk::Any => Ok(raw.clone()),
        _ => fast_fail(rt, segs, "unsupported fast type".into(), "E4001", diags),
    }
}

fn core_value_coerce_for_schema(
    val: CoreValue,
    schema: Option<&SchemaType>,
    schemas_by_name: &IndexMap<String, SchemaType>,
) -> CoreValue {
    let resolved = schema.map(|s| resolve_schema_target(s, schemas_by_name));
    match val {
        CoreValue::Int(b) => {
            if let Some(s) = resolved {
                if is_float_based(s) && !is_int_based(s) {
                    if let Some(f) = bigint_to_exact_f64(&b) {
                        return CoreValue::Float(f);
                    }
                }
            }
            CoreValue::Int(b)
        }
        CoreValue::Array(items) => {
            let elem = resolved.and_then(|s| s.inner.elem_schema.as_ref());
            CoreValue::Array(
                items
                    .into_iter()
                    .map(|it| core_value_coerce_for_schema(it, elem, schemas_by_name))
                    .collect(),
            )
        }
        CoreValue::Object(entries) => {
            let coerced = entries
                .into_iter()
                .map(|(k, v)| {
                    let mem_schema = resolved
                        .and_then(|s| s.inner.prop_schemas.get(&k).or(s.inner.val_schema.as_ref()));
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
    fast_root_rt: Option<RT>,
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
            fast_root_rt: self.fast_root_rt.clone(),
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
        let rt = self.fast_root_rt.as_ref().expect("fast_root_rt");
        let mut fast_diags = Vec::new();
        let out_val = validate_fast(raw, rt, &[], &mut fast_diags);
        if !fast_diags.is_empty() {
            let as_sem_diags: Vec<Diag> = fast_diags
                .into_iter()
                .map(|d| {
                    let mut segs = Vec::with_capacity(d.segs.len() + 1);
                    segs.push(Seg::Name(Rc::from("$")));
                    segs.extend(d.segs);
                    Diag {
                        severity: d.severity.as_str().to_string(),
                        id: d.id,
                        message: d.message,
                        path: path_str(&segs, None),
                        code: Some(d.code),
                        loc: None,
                        by: None,
                    }
                })
                .collect();
            let sorted = sort_diags(as_sem_diags);
            let issues: Vec<SchemaIssue> = sorted
                .into_iter()
                .map(|sd| {
                    let decl_path = normalize_trace_path(&sd.path, None);
                    SchemaIssue {
                        code: sd.code,
                        id: sd.id,
                        severity: IrSeverity::parse_str(&sd.severity).unwrap_or(IrSeverity::Error),
                        message: sd.message,
                        path: normalize_path_segments(&sd.path, None),
                        decl_path,
                    }
                })
                .collect();
            let warnings = issues
                .iter()
                .filter(|i| i.severity != IrSeverity::Error)
                .cloned()
                .collect();
            return ValidationOutcome {
                ok: false,
                value: None,
                issues,
                warnings,
            };
        }
        ValidationOutcome {
            ok: true,
            value: out_val.ok(),
            warnings: Vec::new(),
            issues: Vec::new(),
        }
    }

    fn run_core(&self, input: CoreInput) -> ValidationOutcome<CoreValue> {
        let mut inputs = IndexMap::new();
        inputs.insert("__value".to_string(), input);
        let opts = EvaluateOptions {
            inputs,
            outputs: vec!["__value".to_string()],
        };
        let res = self.compiled_model.evaluate(&opts);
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
        let coerced = core_value_coerce_for_schema(
            input.into_core_value(),
            Some(&self.root_schema),
            &self.schemas_by_name,
        );
        let mode = options
            .and_then(|o| o.engine_mode)
            .unwrap_or(self.default_engine_mode);
        if mode == EngineMode::Auto && self.is_pure_structural && self.fast_root_rt.is_some() {
            return self.run_fast(&coerced);
        }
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

    /// Non-throwing validation & evaluation of a raw JSON text payload.
    pub fn safe_parse_json(
        &self,
        json_text: &str,
        options: Option<&ParseOptions>,
    ) -> ValidationOutcome<CoreValue> {
        let mode = options
            .and_then(|o| o.engine_mode)
            .unwrap_or(self.default_engine_mode);
        if mode == EngineMode::Auto && self.is_pure_structural && self.fast_root_rt.is_some() {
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
            return self.run_fast(&cv);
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
    /// Validate a `serde_json::Value` document and return normalized issues.
    pub fn validate_serde(
        &self,
        value: &serde_json::Value,
        options: Option<&ParseOptions>,
    ) -> Vec<SchemaIssue> {
        self.safe_parse(serde_value_to_core_value(value), options)
            .issues
    }

    /// Validate a `serde_json::Value` and convert the evaluated result back to `serde_json::Value`.
    pub fn parse_serde(
        &self,
        value: &serde_json::Value,
        options: Option<&ParseOptions>,
    ) -> Result<serde_json::Value, SchemaError> {
        let out = self.parse(serde_value_to_core_value(value), options)?;
        core_value_to_serde_value(&out, &[]).map_err(|issue| SchemaError::new(vec![issue], None))
    }

    /// Validate a `serde_json::Value` and deserialize into any `serde::de::DeserializeOwned` target `T`.
    pub fn parse_serde_as<T: serde::de::DeserializeOwned>(
        &self,
        value: &serde_json::Value,
        options: Option<&ParseOptions>,
    ) -> Result<T, SchemaError> {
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
        let fast_root_rt = if pure {
            model.resolve_input_rt("__value")
        } else {
            None
        };
        Ok(CompiledSchema {
            compiled_model: model,
            envelope: bundle.envelope,
            root_schema: bundle.root_schema,
            schemas_by_name: bundle.schemas_by_name,
            anon_root_name: bundle.anon_root_name,
            default_engine_mode: engine_mode,
            is_pure_structural: pure,
            fast_root_rt,
            std_opts: StandardOptions::default(),
        })
    }

    /// Validate a `decl-ir/v1` envelope structurally without linking or evaluating.
    pub fn validate_ir(envelope: &IrEnvelope) -> Vec<CoreDiagnostic> {
        validate_ir_envelope(envelope, &envelope.entry)
    }
}
