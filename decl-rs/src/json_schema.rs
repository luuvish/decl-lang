//! Loss-aware bidirectional JSON Schema Draft 2020-12 converter (`to_json_schema`,
//! `from_json_schema`, `export_hybrid_bundle`) backed cleanly by `decl-ir/v1` and [`CompiledModel`].
//!
//! Imports zero parser modules (`parse.rs` and `tree-sitter` are never imported).

use crate::core_model::{
    compile_model, core_value_to_json, json_to_core_value, CompileOptions, CompiledModel, CoreValue,
};
use crate::ir::{
    canonical_float, ir_anns_to_json, ir_decl_to_json, ir_expr_to_json, ir_json_to_anns,
    ir_json_to_decl, ir_json_to_expr, ir_json_to_member, ir_json_to_module, ir_json_to_tail,
    ir_json_to_type, ir_member_to_json, ir_module_to_json, ir_tail_to_json, ir_type_to_json,
    strip_ir_origins, validate_ir_envelope, IrAnnotation, IrBound, IrDecl, IrDeclBody, IrElseTail,
    IrEnvelope, IrExpr, IrMember, IrMemberBody, IrModule, IrObjEntry, IrScalar, IrTemplatePart,
    IrType, IR_VERSION,
};
use crate::schema::{CompiledSchema, SchemaType, TypeCompiler};
use crate::semantics::{key_of_vec, pattern_error, Env, Num, SharedText, Value};
use num_bigint::BigInt;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::rc::Rc;

/// Canonical JSON Schema Draft 2020-12 `$schema` URI.
pub const DRAFT_2020_12_SCHEMA_URI: &str = "https://json-schema.org/draft/2020-12/schema";

const CANONICAL_REF_PATTERN: &str =
    "^\\$(?:\\.[A-Za-z_][A-Za-z0-9_]*|\\[[0-9]+\\]|\\[\"(?:[^\"\\\\]|\\\\.)*\"\\])*$";
const INT_STRING_PATTERN: &str = "^-?(?:0|[1-9][0-9]*)$";
const UINT_STRING_PATTERN: &str = "^(?:0|[1-9][0-9]*)$";

const JS_MAX_SAFE_INT: i64 = 9_007_199_254_740_991;
const JS_MIN_SAFE_INT: i64 = -9_007_199_254_740_991;

/// Loss handling policy during JSON Schema export and import.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LossPolicy {
    /// Emit JSON Schema alongside an explicit [`SchemaLoss`] manifest.
    #[default]
    Report,
    /// Fail with [`SchemaLossError`] if any semantic loss occurs.
    Strict,
    /// Embed lossless `x-decl-*` metadata for exact Decl round-tripping.
    Embed,
}

impl LossPolicy {
    /// Lowercase wire string (`"report"`, `"strict"`, `"embed"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Report => "report",
            Self::Strict => "strict",
            Self::Embed => "embed",
        }
    }
}

/// Round-trip or export fidelity classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaFidelity {
    /// Every construct is represented without semantic loss.
    Exact,
    /// JSON Schema narrows Decl constructs; see recorded [`SchemaLoss`] items.
    Narrowed,
}

impl SchemaFidelity {
    /// Lowercase wire string (`"exact"` or `"narrowed"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::Narrowed => "narrowed",
        }
    }
}

/// Classification key for semantic losses reported between Decl and JSON Schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SchemaLossKind {
    /// Refinement predicates, assertions, `when` blocks, else tails, or function types.
    SemanticConstraint,
    /// Computed `derived` record members.
    DerivedComputation,
    /// Computed `hidden` record members omitted from serialized output.
    HiddenMember,
    /// Typed path references `ref<T>` narrowed to canonical strings.
    ReferenceTarget,
    /// Dimensional quantities `quantity<D>` narrowed without unit conversion arithmetic.
    UnitQuantity,
    /// Computed dynamic field defaults.
    ComputedDefault,
    /// Reverse `$referrers(...)` dependency queries.
    ReverseQuery,
    /// Arbitrary-precision integers or wide bounds narrowed for IEEE-754 JSON numbers.
    Int64Precision,
    /// Non-portable regex rejected under `E4119`.
    NonPortableRegex,
    /// Foreign JSON Schema keywords/combinators without exact Decl structural peers.
    UnsupportedCombinator,
}

impl SchemaLossKind {
    /// Lowercase snake_case wire string matching `tests/schema/expected.json`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SemanticConstraint => "semantic_constraint",
            Self::DerivedComputation => "derived_computation",
            Self::HiddenMember => "hidden_member",
            Self::ReferenceTarget => "reference_target",
            Self::UnitQuantity => "unit_quantity",
            Self::ComputedDefault => "computed_default",
            Self::ReverseQuery => "reverse_query",
            Self::Int64Precision => "int64_precision",
            Self::NonPortableRegex => "non_portable_regex",
            Self::UnsupportedCombinator => "unsupported_combinator",
        }
    }
}

/// Boundary direction affected by a [`SchemaLoss`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SchemaLossBoundary {
    /// Affects input validation/binding boundary.
    Input,
    /// Affects evaluated output serialization boundary.
    Output,
    /// Affects both input and output boundaries.
    Both,
}

impl SchemaLossBoundary {
    /// Lowercase wire string (`"input"`, `"output"`, `"both"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Input => "input",
            Self::Output => "output",
            Self::Both => "both",
        }
    }
}

/// Impact classification for a recorded [`SchemaLoss`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SchemaLossImpact {
    /// Enforced at runtime by the Decl engine only.
    RuntimeOnly,
    /// Round-tripping through plain JSON Schema loses Decl semantics.
    LossyRoundtrip,
    /// Construct is rejected or has no direct equivalent.
    Rejected,
}

impl SchemaLossImpact {
    /// Lowercase wire string (`"runtime_only"`, `"lossy_roundtrip"`, `"rejected"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RuntimeOnly => "runtime_only",
            Self::LossyRoundtrip => "lossy_roundtrip",
            Self::Rejected => "rejected",
        }
    }
}

/// Explicit semantic loss record produced during JSON Schema export or import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaLoss {
    /// Loss category tag.
    pub kind: SchemaLossKind,
    /// Canonical Decl/JSON Schema path where the construct appeared.
    pub path: String,
    /// Short construct summary (e.g. `"assert no_self_loop"`, `"oneOf"`).
    pub construct: String,
    /// Affected boundary direction.
    pub boundary: SchemaLossBoundary,
    /// Impact severity classification.
    pub impact: SchemaLossImpact,
    /// Detailed explanation message.
    pub detail: String,
}

/// Error raised when `loss_policy == LossPolicy::Strict` encounters any semantic loss.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaLossError {
    /// Summary message.
    pub message: String,
    /// All sorted [`SchemaLoss`] items that blocked strict conversion.
    pub losses: Vec<SchemaLoss>,
}

impl SchemaLossError {
    /// Construct a [`SchemaLossError`] from collected losses.
    pub fn new(losses: Vec<SchemaLoss>, message: Option<String>) -> Self {
        let msg = message.unwrap_or_else(|| {
            let locs: Vec<String> = losses
                .iter()
                .map(|l| format!("{}@{}", l.kind.as_str(), l.path))
                .collect();
            format!(
                "schema conversion encountered {} semantic loss(es): {}",
                losses.len(),
                locs.join(", ")
            )
        });
        Self {
            message: msg,
            losses,
        }
    }
}

impl fmt::Display for SchemaLossError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SchemaLossError {}

/// Contract boundary direction for JSON Schema export.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExportBoundary {
    /// Export input-facing schema (defaults optional on input, `derived` marked `readOnly`).
    #[default]
    Input,
    /// Export output-facing schema (defaults and `derived` required on output).
    Output,
}

/// Encoding policy for arbitrary-precision integers in exported JSON Schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BigintJsonMode {
    /// Emit `{"type": "integer"}` (reports `int64_precision`).
    #[default]
    Number,
    /// Emit lossless string decimal pattern (`^-?(?:0|[1-9][0-9]*)$`).
    StringPattern,
}

/// Options accepted by [`to_json_schema`].
#[derive(Debug, Clone, Default)]
pub struct ToJsonSchemaOptions {
    /// Input or output boundary orientation.
    pub boundary: ExportBoundary,
    /// Loss reporting, strict failure, or lossless `x-decl-*` embedding.
    pub loss_policy: LossPolicy,
    /// Big-integer JSON representation choice.
    pub bigint_json: BigintJsonMode,
    /// Optional top-level JSON Schema `title`.
    pub title: Option<String>,
    /// Optional named type inside the envelope to reference as the JSON Schema root.
    pub root_type: Option<String>,
}

/// Export outcome returned by [`to_json_schema`].
#[derive(Debug, Clone, PartialEq)]
pub struct JsonSchemaResult {
    /// Generated JSON Schema Draft 2020-12 document as lossless [`CoreValue`].
    pub schema: CoreValue,
    /// Deduplicated, sorted list of semantic losses encountered during export.
    pub losses: Vec<SchemaLoss>,
    /// Fidelity summary (`Exact` when `losses.is_empty()`).
    pub fidelity: SchemaFidelity,
}

/// Options accepted by [`from_json_schema`].
#[derive(Debug, Clone, Default)]
pub struct FromJsonSchemaOptions {
    /// Loss handling policy for foreign schemas (`Strict` aborts on any loss).
    pub loss_policy: LossPolicy,
    /// Override synthetic root type name when schema root is inline.
    pub root_type: Option<String>,
    /// Override synthetic module id (defaults to `"<json-schema>"`).
    pub module_id: Option<String>,
}

/// Import outcome returned by [`from_json_schema`].
#[derive(Clone)]
pub struct FromJsonSchemaResult {
    /// Compiled, validated [`CompiledModel`] built from the imported schema.
    pub model: CompiledModel,
    /// Deduplicated, sorted list of semantic losses encountered during import.
    pub losses: Vec<SchemaLoss>,
    /// Fidelity summary (`Exact` for `x-decl-*` embedded round-trips or exact Draft 2020-12 subsets).
    pub fidelity: SchemaFidelity,
}

/// Hybrid artifact bundle pairing raw `decl-ir/v1` with JSON Schema Draft 2020-12.
#[derive(Debug, Clone, PartialEq)]
pub struct HybridSchemaBundle {
    /// Canonical `decl-ir/v1` envelope.
    pub ir: IrEnvelope,
    /// JSON Schema Draft 2020-12 representation (defaults to `LossPolicy::Embed`).
    pub json_schema: CoreValue,
    /// Semantic losses recorded for plain JSON Schema consumers.
    pub losses: Vec<SchemaLoss>,
    /// Fidelity classification for plain JSON Schema consumers.
    pub fidelity: SchemaFidelity,
}

/// Input target accepted by [`to_json_schema`] and [`export_hybrid_bundle`].
pub enum JsonSchemaTarget<'a> {
    /// Compiled schema validator wrapper.
    Compiled(&'a CompiledSchema),
    /// Compiled core IR model.
    Model(&'a CompiledModel),
    /// Declarative schema descriptor (compiled cleanly on demand).
    Type(&'a SchemaType),
}

impl<'a> From<&'a CompiledSchema> for JsonSchemaTarget<'a> {
    fn from(s: &'a CompiledSchema) -> Self {
        Self::Compiled(s)
    }
}
impl<'a> From<&'a CompiledModel> for JsonSchemaTarget<'a> {
    fn from(m: &'a CompiledModel) -> Self {
        Self::Model(m)
    }
}
impl<'a> From<&'a SchemaType> for JsonSchemaTarget<'a> {
    fn from(t: &'a SchemaType) -> Self {
        Self::Type(t)
    }
}

/// Strip source `origin` provenance fields from an [`IrEnvelope`] for semantic structural comparison.
pub fn normalize_envelope(env: &IrEnvelope) -> IrEnvelope {
    strip_ir_origins(env)
}

// ---------------- CoreValue object helpers ----------------

type JsObj = Vec<(String, CoreValue)>;

fn obj_get<'a>(entries: &'a JsObj, key: &str) -> Option<&'a CoreValue> {
    entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

fn obj_has(entries: &JsObj, key: &str) -> bool {
    entries.iter().any(|(k, _)| k == key)
}

fn obj_set(entries: &mut JsObj, key: &str, val: CoreValue) {
    if let Some((_, slot)) = entries.iter_mut().find(|(k, _)| k == key) {
        *slot = val;
    } else {
        entries.push((key.to_string(), val));
    }
}

fn obj_to_cv(entries: JsObj) -> CoreValue {
    CoreValue::Object(entries)
}

fn ir_expr_to_cv(expr: &IrExpr) -> CoreValue {
    json_to_core_value(&ir_expr_to_json(expr)).expect("valid IR expr JSON")
}

fn ir_type_to_cv(ty: &IrType) -> CoreValue {
    json_to_core_value(&ir_type_to_json(ty)).expect("valid IR type JSON")
}

fn ir_member_to_cv(mem: &IrMember) -> CoreValue {
    json_to_core_value(&ir_member_to_json(mem)).expect("valid IR member JSON")
}

fn ir_tail_to_cv(tail: &IrElseTail) -> CoreValue {
    json_to_core_value(&ir_tail_to_json(tail)).expect("valid IR tail JSON")
}

fn ir_anns_to_cv(anns: &[IrAnnotation]) -> CoreValue {
    json_to_core_value(&ir_anns_to_json(anns)).expect("valid IR anns JSON")
}

fn ir_decl_to_cv(decl: &IrDecl) -> CoreValue {
    json_to_core_value(&ir_decl_to_json(decl)).expect("valid IR decl JSON")
}

fn ir_module_to_cv(m: &IrModule) -> CoreValue {
    json_to_core_value(&ir_module_to_json(m)).expect("valid IR module JSON")
}

fn cv_to_ir_expr(cv: &CoreValue) -> Option<IrExpr> {
    core_value_to_json(cv)
        .ok()
        .and_then(|s| ir_json_to_expr(&s, "$").ok())
}

fn cv_to_ir_type(cv: &CoreValue) -> Option<IrType> {
    core_value_to_json(cv)
        .ok()
        .and_then(|s| ir_json_to_type(&s, "$").ok())
}

fn cv_to_ir_member(cv: &CoreValue) -> Option<IrMember> {
    core_value_to_json(cv)
        .ok()
        .and_then(|s| ir_json_to_member(&s, "$").ok())
}

fn cv_to_ir_tail(cv: &CoreValue) -> Option<IrElseTail> {
    core_value_to_json(cv)
        .ok()
        .and_then(|s| ir_json_to_tail(&s, "$").ok())
}

fn cv_to_ir_anns(cv: &CoreValue) -> Option<Vec<IrAnnotation>> {
    core_value_to_json(cv)
        .ok()
        .and_then(|s| ir_json_to_anns(&s, "$").ok())
}

fn cv_to_ir_decl(cv: &CoreValue) -> Option<IrDecl> {
    core_value_to_json(cv)
        .ok()
        .and_then(|s| ir_json_to_decl(&s, "$").ok())
}

fn cv_to_ir_module(cv: &CoreValue) -> Option<IrModule> {
    core_value_to_json(cv)
        .ok()
        .and_then(|s| ir_json_to_module(&s, "$").ok())
}

// ---------------- Loss sorting & scalar helpers ----------------

fn sort_losses(losses: Vec<SchemaLoss>) -> Vec<SchemaLoss> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(losses.len());
    for l in losses {
        let key = format!(
            "{}\0{}\0{}\0{}\0{}",
            l.path,
            l.kind.as_str(),
            l.construct,
            l.boundary.as_str(),
            l.detail
        );
        if seen.insert(key) {
            out.push(l);
        }
    }
    out.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then_with(|| a.kind.as_str().cmp(b.kind.as_str()))
            .then_with(|| a.construct.cmp(&b.construct))
            .then_with(|| a.boundary.as_str().cmp(b.boundary.as_str()))
            .then_with(|| a.detail.cmp(&b.detail))
    });
    out
}

fn is_safe_js_int(b: &BigInt) -> bool {
    b >= &BigInt::from(JS_MIN_SAFE_INT) && b <= &BigInt::from(JS_MAX_SAFE_INT)
}

fn scalar_to_js_value(scalar: &IrScalar) -> Result<CoreValue, String> {
    match scalar {
        IrScalar::Null => Ok(CoreValue::Null),
        IrScalar::Bool(b) => Ok(CoreValue::Bool(*b)),
        IrScalar::Str(s) => Ok(CoreValue::Str(s.clone())),
        IrScalar::Float(f) => {
            let num = f.parse::<f64>().unwrap_or(0.0);
            Ok(CoreValue::Float(if num == 0.0 { 0.0 } else { num }))
        }
        IrScalar::Int(s) => {
            let b = s.parse::<BigInt>().unwrap_or_default();
            if !is_safe_js_int(&b) {
                return Err(format!("integer {s} exceeds IEEE-754 safe integer range"));
            }
            Ok(CoreValue::Int(b))
        }
    }
}

fn num_as_bigint(n: &Num) -> BigInt {
    match n {
        Num::Small(i) => BigInt::from(*i),
        Num::Big(b) => b.as_ref().clone(),
    }
}

fn resolve_int_bound(bound: &IrBound, env: &Env) -> Option<BigInt> {
    match bound {
        IrBound::Int(v) => v.parse::<BigInt>().ok(),
        IrBound::Const(name) => {
            match env.const_num(&Value::Str(SharedText::from_rc(Rc::from(name.as_str())))) {
                Value::Int(n) => Some(num_as_bigint(&n)),
                Value::Float(f) if f.is_finite() && f.fract() == 0.0 => {
                    format!("{f:.0}").parse::<BigInt>().ok()
                }
                _ => None,
            }
        }
        IrBound::Float(_) => None,
    }
}

fn resolve_float_bound(bound: &IrBound, env: &Env) -> Option<f64> {
    match bound {
        IrBound::Float(v) => v.parse::<f64>().ok(),
        IrBound::Int(v) => v.parse::<f64>().ok(),
        IrBound::Const(name) => {
            match env.const_num(&Value::Str(SharedText::from_rc(Rc::from(name.as_str())))) {
                Value::Float(f) => Some(f),
                Value::Int(n) => num_as_bigint(&n).to_string().parse::<f64>().ok(),
                _ => None,
            }
        }
    }
}

fn is_std_member(expr: &IrExpr, ns: &str, func: &str) -> bool {
    let IrExpr::Member { x, name, .. } = expr else {
        return false;
    };
    if name != func {
        return false;
    }
    let IrExpr::Member {
        x: x2,
        name: mod_name,
        ..
    } = x.as_ref()
    else {
        return false;
    };
    mod_name == ns && matches!(x2.as_ref(), IrExpr::Name(s) if s == "std")
}

fn match_int_pred(pred: &IrExpr) -> Option<(&'static str, BigInt)> {
    let IrExpr::Call { fun: fn_expr, args } = pred else {
        return None;
    };
    if args.len() != 1 {
        return None;
    }
    let IrExpr::Lit(IrScalar::Int(v)) = &args[0] else {
        return None;
    };
    let b = v.parse::<BigInt>().ok()?;
    if is_std_member(fn_expr, "int", "at_least") {
        Some((">=", b))
    } else if is_std_member(fn_expr, "int", "at_most") {
        Some(("<=", b))
    } else {
        None
    }
}

fn match_string_length_pred(pred: &IrExpr) -> Option<(&'static str, i64)> {
    let IrExpr::Lambda { params, body } = pred else {
        return None;
    };
    if params.len() != 1 {
        return None;
    }
    let p = &params[0];
    let IrExpr::Bin { op, l, r } = body.as_ref() else {
        return None;
    };
    let op_str = match op.as_str() {
        ">=" => ">=",
        "<=" => "<=",
        _ => return None,
    };
    let IrExpr::Call { fun: fn_expr, args } = l.as_ref() else {
        return None;
    };
    if !is_std_member(fn_expr, "string", "length") || args.len() != 1 {
        return None;
    }
    if !matches!(&args[0], IrExpr::Name(n) if n == p) {
        return None;
    }
    let IrExpr::Lit(IrScalar::Int(v)) = r.as_ref() else {
        return None;
    };
    let b = v.parse::<BigInt>().ok()?;
    if b >= BigInt::from(0) && is_safe_js_int(&b) {
        Some((op_str, i64::try_from(&b).ok()?))
    } else {
        None
    }
}

fn match_float_pred(pred: &IrExpr) -> Option<(&'static str, f64)> {
    let IrExpr::Lambda { params, body } = pred else {
        return None;
    };
    if params.len() != 1 {
        return None;
    }
    let p = &params[0];
    let IrExpr::Bin { op, l, r } = body.as_ref() else {
        return None;
    };
    let op_str = match op.as_str() {
        ">=" => ">=",
        "<=" => "<=",
        "<" => "<",
        ">" => ">",
        _ => return None,
    };
    if !matches!(l.as_ref(), IrExpr::Name(n) if n == p) {
        return None;
    }
    match r.as_ref() {
        IrExpr::Lit(IrScalar::Float(v) | IrScalar::Int(v)) => v
            .parse::<f64>()
            .ok()
            .map(|f| (op_str, if f == 0.0 { 0.0 } else { f })),
        _ => None,
    }
}

fn expr_has_referrers(expr: &IrExpr) -> bool {
    match expr {
        IrExpr::Referrers { .. } => true,
        IrExpr::Lit(_)
        | IrExpr::Quantity { .. }
        | IrExpr::Name(_)
        | IrExpr::Ctx(_)
        | IrExpr::Pattern(_) => false,
        IrExpr::Template(parts) => parts.iter().any(|p| match p {
            IrTemplatePart::Expr(ex) => expr_has_referrers(ex),
            IrTemplatePart::Text(_) => false,
        }),
        IrExpr::Obj(entries) => entries.iter().any(|e| match e {
            IrObjEntry::Kv { val, .. } => expr_has_referrers(val),
            IrObjEntry::Spread(ex) => expr_has_referrers(ex),
        }),
        IrExpr::Arr(items) => items.iter().any(|i| expr_has_referrers(&i.expr)),
        IrExpr::Comp { head, clauses } => {
            expr_has_referrers(head)
                || clauses.iter().any(|c| {
                    expr_has_referrers(&c.iter) || c.filters.iter().any(expr_has_referrers)
                })
        }
        IrExpr::MapComp { key, val, clauses } => {
            expr_has_referrers(key)
                || expr_has_referrers(val)
                || clauses.iter().any(|c| {
                    expr_has_referrers(&c.iter) || c.filters.iter().any(expr_has_referrers)
                })
        }
        IrExpr::Bin { l, r, .. } => expr_has_referrers(l) || expr_has_referrers(r),
        IrExpr::Un { x, .. } => expr_has_referrers(x),
        IrExpr::If { c, t, f } => {
            expr_has_referrers(c) || expr_has_referrers(t) || expr_has_referrers(f)
        }
        IrExpr::Lambda { body, .. } => expr_has_referrers(body),
        IrExpr::Call { fun: fn_expr, args } => {
            expr_has_referrers(fn_expr) || args.iter().any(expr_has_referrers)
        }
        IrExpr::Member { x, .. } => expr_has_referrers(x),
        IrExpr::Index { x, i } => expr_has_referrers(x) || expr_has_referrers(i),
        IrExpr::With { base, patch } => expr_has_referrers(base) || expr_has_referrers(patch),
        IrExpr::Match { subject, arms } => {
            expr_has_referrers(subject) || arms.iter().any(|a| expr_has_referrers(&a.body))
        }
    }
}

struct AnnMeta {
    description: Option<String>,
    deprecated: bool,
}

fn annotations_meta(annotations: &[IrAnnotation]) -> AnnMeta {
    let mut out = AnnMeta {
        description: None,
        deprecated: false,
    };
    for ann in annotations {
        if ann.name == "doc" && ann.args.len() == 1 {
            if let IrExpr::Lit(IrScalar::Str(s)) = &ann.args[0] {
                out.description = Some(s.clone());
            }
        } else if ann.name == "deprecated" {
            out.deprecated = true;
        }
    }
    out
}

fn extract_unit_enum_for_dimension(dim_ty: &IrType, env: &Rc<Env>) -> Option<Vec<String>> {
    let IrType::Named { name, .. } = dim_ty else {
        return None;
    };
    let dim_vec = env.resolve_dim(name, &mut Vec::new()).ok()?;
    let target_key = key_of_vec(&dim_vec);
    let mut units = Vec::new();
    for unit_name in env.unit_decls.borrow().keys() {
        if let Ok((key, _)) = env.unit_info(unit_name) {
            if key == target_key {
                units.push(unit_name.clone());
            }
        }
    }
    if units.is_empty() {
        return None;
    }
    units.sort();
    Some(units)
}

// ---------------- Export: Decl -> JSON Schema Draft 2020-12 ----------------

struct TypeDeclInfo<'a> {
    params_empty: bool,
    ty: &'a IrType,
    tail: Option<&'a IrElseTail>,
    exported: bool,
    annotations: &'a [IrAnnotation],
}

struct FuncDeclInfo<'a> {
    ret: Option<&'a IrType>,
}

struct ConstDeclInfo<'a> {
    ty: Option<&'a IrType>,
}

struct ExportContext<'a> {
    env: &'a Rc<Env>,
    boundary: ExportBoundary,
    bigint_json: BigintJsonMode,
    embed: bool,
    type_decls_by_name: BTreeMap<String, TypeDeclInfo<'a>>,
    func_decls_by_name: BTreeMap<String, FuncDeclInfo<'a>>,
    const_decls_by_name: BTreeMap<String, ConstDeclInfo<'a>>,
    losses: Vec<SchemaLoss>,
    anon_root_name: Option<String>,
}

fn infer_expr_json_schema(
    expr: &IrExpr,
    ec: &mut ExportContext<'_>,
    member_schemas: &BTreeMap<String, JsObj>,
) -> JsObj {
    match expr {
        IrExpr::Lit(sc) => match sc {
            IrScalar::Null => vec![("type".into(), CoreValue::Str("null".into()))],
            IrScalar::Bool(_) => vec![("type".into(), CoreValue::Str("boolean".into()))],
            IrScalar::Str(_) => vec![("type".into(), CoreValue::Str("string".into()))],
            IrScalar::Int(_) => {
                if ec.bigint_json == BigintJsonMode::StringPattern {
                    vec![
                        ("type".into(), CoreValue::Str("string".into())),
                        ("pattern".into(), CoreValue::Str(INT_STRING_PATTERN.into())),
                    ]
                } else {
                    vec![("type".into(), CoreValue::Str("integer".into()))]
                }
            }
            IrScalar::Float(_) => vec![("type".into(), CoreValue::Str("number".into()))],
        },
        IrExpr::Template(_) | IrExpr::Pattern(_) => {
            vec![("type".into(), CoreValue::Str("string".into()))]
        }
        IrExpr::Quantity { .. } => vec![
            ("type".into(), CoreValue::Str("object".into())),
            (
                "properties".into(),
                obj_to_cv(vec![
                    (
                        "value".into(),
                        obj_to_cv(vec![("type".into(), CoreValue::Str("number".into()))]),
                    ),
                    (
                        "unit".into(),
                        obj_to_cv(vec![("type".into(), CoreValue::Str("string".into()))]),
                    ),
                ]),
            ),
            (
                "required".into(),
                CoreValue::Array(vec![
                    CoreValue::Str("value".into()),
                    CoreValue::Str("unit".into()),
                ]),
            ),
            ("additionalProperties".into(), CoreValue::Bool(false)),
        ],
        IrExpr::Arr(_) | IrExpr::Comp { .. } | IrExpr::Referrers { .. } => {
            vec![("type".into(), CoreValue::Str("array".into()))]
        }
        IrExpr::Obj(_) | IrExpr::MapComp { .. } => {
            vec![("type".into(), CoreValue::Str("object".into()))]
        }
        IrExpr::Name(name) => {
            if let Some(ms) = member_schemas.get(name) {
                return ms.clone();
            }
            if let Some(c) = ec.const_decls_by_name.get(name) {
                if let Some(ty) = c.ty {
                    return export_ir_type(ty, "$", ec);
                }
            }
            Vec::new()
        }
        IrExpr::Bin { op, .. } => match op.as_str() {
            "==" | "!=" | "<" | "<=" | ">" | ">=" | "&&" | "||" | "matches" | "in" => {
                vec![("type".into(), CoreValue::Str("boolean".into()))]
            }
            "++" => vec![("type".into(), CoreValue::Str("string".into()))],
            "+" | "-" | "*" | "/" | "%" => {
                vec![("type".into(), CoreValue::Str("number".into()))]
            }
            _ => Vec::new(),
        },
        IrExpr::Un { op, .. } => vec![(
            "type".into(),
            CoreValue::Str(if op == "!" { "boolean" } else { "number" }.into()),
        )],
        IrExpr::Call { fun: fn_expr, .. } => {
            if let IrExpr::Name(name) = fn_expr.as_ref() {
                if let Some(f) = ec.func_decls_by_name.get(name.as_str()) {
                    if let Some(ret) = f.ret {
                        return export_ir_type(ret, "$", ec);
                    }
                }
            }
            if let IrExpr::Member {
                x: mod_x,
                name: fn_name,
                ..
            } = fn_expr.as_ref()
            {
                if let IrExpr::Member {
                    x: root_x,
                    name: mod_name,
                    ..
                } = mod_x.as_ref()
                {
                    if matches!(root_x.as_ref(), IrExpr::Name(s) if s == "std") {
                        match mod_name.as_str() {
                            "string" => {
                                let t = match fn_name.as_str() {
                                    "contains" | "starts_with" | "ends_with" => "boolean",
                                    "length" => "integer",
                                    _ => "string",
                                };
                                return vec![("type".into(), CoreValue::Str(t.into()))];
                            }
                            "array" if fn_name == "count" || fn_name == "length" => {
                                return vec![("type".into(), CoreValue::Str("integer".into()))];
                            }
                            "int" => {
                                return vec![("type".into(), CoreValue::Str("integer".into()))];
                            }
                            "float" => {
                                return vec![("type".into(), CoreValue::Str("number".into()))];
                            }
                            _ => {}
                        }
                    }
                }
            }
            Vec::new()
        }
        _ => Vec::new(),
    }
}

fn record_rule_walk(mem: &IrMember, path: &str, ec: &mut ExportContext<'_>) {
    match &mem.body {
        IrMemberBody::Assert { name, cond, .. } => {
            ec.losses.push(SchemaLoss {
                kind: SchemaLossKind::SemanticConstraint,
                path: path.to_string(),
                construct: format!("assert {name}"),
                boundary: SchemaLossBoundary::Both,
                impact: SchemaLossImpact::LossyRoundtrip,
                detail: format!(
                    "assert \"{name}\" is evaluated by Decl engine and omitted from plain JSON Schema"
                ),
            });
            if expr_has_referrers(cond) {
                ec.losses.push(SchemaLoss {
                    kind: SchemaLossKind::ReverseQuery,
                    path: path.to_string(),
                    construct: "$referrers".into(),
                    boundary: SchemaLossBoundary::Both,
                    impact: SchemaLossImpact::RuntimeOnly,
                    detail: format!(
                        "assert \"{name}\" uses reverse reference query $referrers(...)"
                    ),
                });
            }
        }
        IrMemberBody::When { cond, body } => {
            ec.losses.push(SchemaLoss {
                kind: SchemaLossKind::SemanticConstraint,
                path: path.to_string(),
                construct: "when".into(),
                boundary: SchemaLossBoundary::Both,
                impact: SchemaLossImpact::LossyRoundtrip,
                detail: "conditional constraint block \"when\" is evaluated only by Decl engine"
                    .into(),
            });
            if expr_has_referrers(cond) {
                ec.losses.push(SchemaLoss {
                    kind: SchemaLossKind::ReverseQuery,
                    path: path.to_string(),
                    construct: "$referrers".into(),
                    boundary: SchemaLossBoundary::Both,
                    impact: SchemaLossImpact::RuntimeOnly,
                    detail: "when guard uses reverse reference query $referrers(...)".into(),
                });
            }
            for sub in body {
                record_rule_walk(sub, path, ec);
            }
        }
        _ => {}
    }
}

fn apply_tail_loss(
    tail: Option<&IrElseTail>,
    path: &str,
    construct: &str,
    ec: &mut ExportContext<'_>,
) {
    if tail.is_none() {
        return;
    }
    ec.losses.push(SchemaLoss {
        kind: SchemaLossKind::SemanticConstraint,
        path: path.to_string(),
        construct: construct.to_string(),
        boundary: SchemaLossBoundary::Both,
        impact: SchemaLossImpact::LossyRoundtrip,
        detail: "custom diagnostic else-tail message/reference is only produced by Decl engine"
            .into(),
    });
}

fn type_display(ty: &IrType) -> &str {
    match ty {
        IrType::Named { name, .. } | IrType::Prim(name) => name.as_str(),
        IrType::Lit(_) => "lit",
        IrType::Range { .. } => "range",
        IrType::Pattern(_) => "pattern",
        IrType::Record { .. } => "record",
        IrType::Map { .. } => "map",
        IrType::Array { .. } => "array",
        IrType::Union(_) => "union",
        IrType::Isect(_) => "isect",
        IrType::Func { .. } => "func",
    }
}

fn has_interpolated_hole(re: &str) -> bool {
    let bytes = re.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == b'$' && bytes[i + 1] == b'{' {
            if let Some(end) = re[i + 2..].find('}') {
                let _ = end;
                return true;
            }
        }
        i += 1;
    }
    false
}

fn can_merge_primitive_arm(s: &JsObj) -> Option<&str> {
    if obj_has(s, "$ref") {
        return None;
    }
    match obj_get(s, "type") {
        Some(CoreValue::Str(t)) => Some(t.as_str()),
        _ => None,
    }
}

fn cv_num_f64(v: &CoreValue) -> Option<f64> {
    match v {
        CoreValue::Float(f) => Some(*f),
        CoreValue::Int(b) => b.to_string().parse::<f64>().ok(),
        _ => None,
    }
}

fn export_ir_type(ty: &IrType, path: &str, ec: &mut ExportContext<'_>) -> JsObj {
    match ty {
        IrType::Prim(name) => match name.as_str() {
            "string" => vec![("type".into(), CoreValue::Str("string".into()))],
            "bool" => vec![("type".into(), CoreValue::Str("boolean".into()))],
            "null" => vec![("type".into(), CoreValue::Str("null".into()))],
            "float" => vec![("type".into(), CoreValue::Str("number".into()))],
            "int" => {
                if ec.bigint_json == BigintJsonMode::StringPattern {
                    let mut out = vec![
                        ("type".into(), CoreValue::Str("string".into())),
                        ("pattern".into(), CoreValue::Str(INT_STRING_PATTERN.into())),
                    ];
                    if ec.embed {
                        out.push(("x-decl-type".into(), ir_type_to_cv(ty)));
                    }
                    out
                } else {
                    ec.losses.push(SchemaLoss {
                        kind: SchemaLossKind::Int64Precision,
                        path: path.to_string(),
                        construct: "int".into(),
                        boundary: SchemaLossBoundary::Both,
                        impact: SchemaLossImpact::RuntimeOnly,
                        detail: "arbitrary-precision Decl int is narrowed to JSON integer".into(),
                    });
                    let mut out = vec![("type".into(), CoreValue::Str("integer".into()))];
                    if ec.embed {
                        out.push(("x-decl-type".into(), ir_type_to_cv(ty)));
                    }
                    out
                }
            }
            "uint" => {
                if ec.bigint_json == BigintJsonMode::StringPattern {
                    let mut out = vec![
                        ("type".into(), CoreValue::Str("string".into())),
                        ("pattern".into(), CoreValue::Str(UINT_STRING_PATTERN.into())),
                    ];
                    if ec.embed {
                        out.push(("x-decl-type".into(), ir_type_to_cv(ty)));
                    }
                    out
                } else {
                    ec.losses.push(SchemaLoss {
                        kind: SchemaLossKind::Int64Precision,
                        path: path.to_string(),
                        construct: "uint".into(),
                        boundary: SchemaLossBoundary::Both,
                        impact: SchemaLossImpact::RuntimeOnly,
                        detail:
                            "arbitrary-precision Decl uint is narrowed to non-negative JSON integer"
                                .into(),
                    });
                    let mut out = vec![
                        ("type".into(), CoreValue::Str("integer".into())),
                        ("minimum".into(), CoreValue::Int(BigInt::from(0))),
                    ];
                    if ec.embed {
                        out.push(("x-decl-type".into(), ir_type_to_cv(ty)));
                    }
                    out
                }
            }
            _ => Vec::new(),
        },
        IrType::Lit(sc) => match scalar_to_js_value(sc) {
            Err(detail) => {
                if ec.bigint_json == BigintJsonMode::StringPattern {
                    if let IrScalar::Int(v) = sc {
                        let mut out = vec![("const".into(), CoreValue::Str(v.clone()))];
                        if ec.embed {
                            out.push(("x-decl-type".into(), ir_type_to_cv(ty)));
                        }
                        return out;
                    }
                }
                ec.losses.push(SchemaLoss {
                    kind: SchemaLossKind::Int64Precision,
                    path: path.to_string(),
                    construct: "int_literal".into(),
                    boundary: SchemaLossBoundary::Both,
                    impact: SchemaLossImpact::LossyRoundtrip,
                    detail,
                });
                let f = match sc {
                    IrScalar::Int(v) => v.parse::<f64>().unwrap_or(0.0),
                    _ => 0.0,
                };
                let mut out = vec![("const".into(), CoreValue::Float(f))];
                if ec.embed {
                    out.push(("x-decl-type".into(), ir_type_to_cv(ty)));
                }
                out
            }
            Ok(cv) => {
                let mut out = vec![("const".into(), cv)];
                if ec.embed && matches!(sc, IrScalar::Float(_)) {
                    out.push(("x-decl-type".into(), ir_type_to_cv(ty)));
                }
                out
            }
        },
        IrType::Pattern(re) => {
            let mut expanded = re.clone();
            let interpolated = has_interpolated_hole(re);
            if interpolated {
                if let Ok(ex) = ec.env.expand_pattern(re) {
                    expanded = ex;
                }
            }
            let mut out = vec![
                ("type".into(), CoreValue::Str("string".into())),
                ("pattern".into(), CoreValue::Str(expanded)),
            ];
            if ec.embed && interpolated {
                out.push(("x-decl-type".into(), ir_type_to_cv(ty)));
            }
            out
        }
        IrType::Range { lo, hi, excl } => {
            let lo_is_const_big = if let IrBound::Const(n) = lo {
                matches!(
                    ec.env
                        .const_num(&Value::Str(SharedText::from_rc(Rc::from(n.as_str())))),
                    Value::Int(_)
                )
            } else {
                false
            };
            let is_int_range =
                matches!(lo, IrBound::Int(_)) || matches!(hi, IrBound::Int(_)) || lo_is_const_big;
            if is_int_range {
                let lo_b = resolve_int_bound(lo, ec.env);
                let hi_b = resolve_int_bound(hi, ec.env);
                let mut out = vec![("type".into(), CoreValue::Str("integer".into()))];
                let mut unsafe_prec = false;
                if let Some(ref lb) = lo_b {
                    if is_safe_js_int(lb) {
                        out.push(("minimum".into(), CoreValue::Int(lb.clone())));
                    } else {
                        unsafe_prec = true;
                    }
                }
                if let Some(ref hb) = hi_b {
                    if is_safe_js_int(hb) {
                        out.push((
                            if *excl { "exclusiveMaximum" } else { "maximum" }.into(),
                            CoreValue::Int(hb.clone()),
                        ));
                    } else {
                        unsafe_prec = true;
                    }
                }
                if unsafe_prec || lo_b.is_none() || hi_b.is_none() {
                    ec.losses.push(SchemaLoss {
                        kind: SchemaLossKind::Int64Precision,
                        path: path.to_string(),
                        construct: "int_range".into(),
                        boundary: SchemaLossBoundary::Both,
                        impact: SchemaLossImpact::RuntimeOnly,
                        detail: "integer range bounds exceed JSON safe integer range".into(),
                    });
                }
                if ec.embed
                    && (matches!(lo, IrBound::Const(_))
                        || matches!(hi, IrBound::Const(_))
                        || unsafe_prec)
                {
                    out.push(("x-decl-type".into(), ir_type_to_cv(ty)));
                }
                out
            } else {
                let lo_f = resolve_float_bound(lo, ec.env);
                let hi_f = resolve_float_bound(hi, ec.env);
                let mut out = vec![("type".into(), CoreValue::Str("number".into()))];
                if let Some(lf) = lo_f {
                    out.push(("minimum".into(), CoreValue::Float(lf)));
                }
                if let Some(hf) = hi_f {
                    out.push((
                        if *excl { "exclusiveMaximum" } else { "maximum" }.into(),
                        CoreValue::Float(hf),
                    ));
                }
                if ec.embed
                    && (matches!(lo, IrBound::Const(_) | IrBound::Float(_))
                        || matches!(hi, IrBound::Const(_) | IrBound::Float(_)))
                {
                    out.push(("x-decl-type".into(), ir_type_to_cv(ty)));
                }
                out
            }
        }
        IrType::Array { elem, lo, hi, excl } => {
            let items = export_ir_type(elem, &format!("{path}[]"), ec);
            let mut out = vec![
                ("type".into(), CoreValue::Str("array".into())),
                ("items".into(), obj_to_cv(items)),
            ];
            if let Some(lb) = lo {
                if let Some(b) = resolve_int_bound(lb, ec.env) {
                    if is_safe_js_int(&b) {
                        out.push(("minItems".into(), CoreValue::Int(b)));
                    }
                }
            }
            if let Some(hb) = hi {
                if let Some(b) = resolve_int_bound(hb, ec.env) {
                    if is_safe_js_int(&b) {
                        let max_b = if *excl { b - BigInt::from(1) } else { b };
                        out.push(("maxItems".into(), CoreValue::Int(max_b)));
                    }
                }
            }
            if ec.embed
                && (matches!(lo, Some(IrBound::Const(_)))
                    || matches!(hi, Some(IrBound::Const(_)))
                    || *excl)
            {
                out.push(("x-decl-type".into(), ir_type_to_cv(ty)));
            }
            out
        }
        IrType::Map { key, val } => {
            let val_schema = export_ir_type(val, &format!("{path}[*]"), ec);
            let is_plain_str_key = matches!(key.as_ref(), IrType::Prim(k) if k == "string");
            let mut out = vec![
                ("type".into(), CoreValue::Str("object".into())),
                ("additionalProperties".into(), obj_to_cv(val_schema)),
            ];
            if !is_plain_str_key {
                let ks = export_ir_type(key, &format!("{path}<key>"), ec);
                out.push(("propertyNames".into(), obj_to_cv(ks)));
            }
            if ec.embed && !is_plain_str_key {
                out.push(("x-decl-type".into(), ir_type_to_cv(ty)));
            }
            out
        }
        IrType::Union(arms) => {
            if !arms.is_empty() && arms.iter().all(|a| matches!(a, IrType::Lit(_))) {
                let mut enum_vals = Vec::with_capacity(arms.len());
                let mut exact = true;
                let mut has_float = false;
                for a in arms {
                    if let IrType::Lit(sc) = a {
                        if matches!(sc, IrScalar::Float(_)) {
                            has_float = true;
                        }
                        match scalar_to_js_value(sc) {
                            Ok(v) => enum_vals.push(v),
                            Err(detail) => {
                                exact = false;
                                ec.losses.push(SchemaLoss {
                                    kind: SchemaLossKind::Int64Precision,
                                    path: path.to_string(),
                                    construct: "int_enum".into(),
                                    boundary: SchemaLossBoundary::Both,
                                    impact: SchemaLossImpact::LossyRoundtrip,
                                    detail,
                                });
                                let f = match sc {
                                    IrScalar::Int(s) => s.parse::<f64>().unwrap_or(0.0),
                                    _ => 0.0,
                                };
                                enum_vals.push(CoreValue::Float(f));
                            }
                        }
                    }
                }
                let mut out = vec![("enum".into(), CoreValue::Array(enum_vals))];
                if ec.embed && (!exact || has_float) {
                    out.push(("x-decl-type".into(), ir_type_to_cv(ty)));
                }
                out
            } else {
                let any_of = arms
                    .iter()
                    .enumerate()
                    .map(|(idx, a)| obj_to_cv(export_ir_type(a, &format!("{path}|{idx}"), ec)))
                    .collect();
                vec![("anyOf".into(), CoreValue::Array(any_of))]
            }
        }
        IrType::Isect(arms) => {
            let arm_schemas: Vec<JsObj> =
                arms.iter().map(|a| export_ir_type(a, path, ec)).collect();
            if arm_schemas.iter().all(|s| {
                can_merge_primitive_arm(s) == Some("string")
                    && !obj_has(s, "enum")
                    && !obj_has(s, "const")
            }) {
                let mut merged = vec![("type".into(), CoreValue::Str("string".into()))];
                let mut merge_ok = true;
                for s in &arm_schemas {
                    for (k, v) in s {
                        if k == "type" || k.starts_with("x-decl-") {
                            continue;
                        }
                        if let Some(existing) = obj_get(&merged, k) {
                            if existing != v {
                                merge_ok = false;
                                break;
                            }
                        } else {
                            merged.push((k.clone(), v.clone()));
                        }
                    }
                    if !merge_ok {
                        break;
                    }
                }
                if merge_ok {
                    if ec.embed {
                        merged.push(("x-decl-type".into(), ir_type_to_cv(ty)));
                    }
                    return merged;
                }
            }
            if arm_schemas
                .iter()
                .all(|s| matches!(can_merge_primitive_arm(s), Some("integer") | Some("number")))
            {
                let target_type = if arm_schemas
                    .iter()
                    .all(|s| can_merge_primitive_arm(s) == Some("integer"))
                {
                    "integer"
                } else {
                    "number"
                };
                let mut merged = vec![("type".into(), CoreValue::Str(target_type.into()))];
                for s in &arm_schemas {
                    for (k, v) in s {
                        if k == "type" || k.starts_with("x-decl-") {
                            continue;
                        }
                        if k == "minimum" {
                            if let (Some(prev), Some(nv)) = (
                                obj_get(&merged, "minimum").and_then(cv_num_f64),
                                cv_num_f64(v),
                            ) {
                                if nv > prev {
                                    obj_set(&mut merged, "minimum", v.clone());
                                }
                            } else if !obj_has(&merged, "minimum") {
                                merged.push((k.clone(), v.clone()));
                            }
                        } else if k == "maximum" {
                            if let (Some(prev), Some(nv)) = (
                                obj_get(&merged, "maximum").and_then(cv_num_f64),
                                cv_num_f64(v),
                            ) {
                                if nv < prev {
                                    obj_set(&mut merged, "maximum", v.clone());
                                }
                            } else if !obj_has(&merged, "maximum") {
                                merged.push((k.clone(), v.clone()));
                            }
                        } else if !obj_has(&merged, k) {
                            merged.push((k.clone(), v.clone()));
                        }
                    }
                }
                if ec.embed {
                    merged.push(("x-decl-type".into(), ir_type_to_cv(ty)));
                }
                return merged;
            }
            let all_of = arms
                .iter()
                .enumerate()
                .map(|(idx, a)| obj_to_cv(export_ir_type(a, &format!("{path}&{idx}"), ec)))
                .collect();
            let mut out = vec![("allOf".into(), CoreValue::Array(all_of))];
            if ec.embed {
                out.push(("x-decl-type".into(), ir_type_to_cv(ty)));
            }
            out
        }
        IrType::Record { members, open } => {
            let mut properties: JsObj = Vec::new();
            let mut required: Vec<CoreValue> = Vec::new();
            let mut member_schemas: BTreeMap<String, JsObj> = BTreeMap::new();
            let mut hidden_rules: Vec<CoreValue> = Vec::new();
            let mut constraint_rules: Vec<CoreValue> = Vec::new();
            let mut member_order: Vec<CoreValue> = Vec::with_capacity(members.len());

            for mem in members {
                if ec.embed {
                    member_order.push(ir_member_to_cv(mem));
                }
                match &mem.body {
                    IrMemberBody::Required { name, ty: m_ty }
                    | IrMemberBody::Optional { name, ty: m_ty } => {
                        let prop_path = format!("{path}.{name}");
                        let mut prop_schema = export_ir_type(m_ty, &prop_path, ec);
                        let ann = annotations_meta(&mem.annotations);
                        if let Some(desc) = ann.description {
                            obj_set(&mut prop_schema, "description", CoreValue::Str(desc));
                        }
                        if ann.deprecated {
                            obj_set(&mut prop_schema, "deprecated", CoreValue::Bool(true));
                        }
                        if matches!(mem.body, IrMemberBody::Required { .. }) {
                            required.push(CoreValue::Str(name.clone()));
                        }
                        member_schemas.insert(name.clone(), prop_schema.clone());
                        obj_set(&mut properties, name, obj_to_cv(prop_schema));
                    }
                    IrMemberBody::Defaulted {
                        name,
                        ty: m_ty,
                        expr,
                    } => {
                        let prop_path = format!("{path}.{name}");
                        let mut prop_schema = export_ir_type(m_ty, &prop_path, ec);
                        let ann = annotations_meta(&mem.annotations);
                        if let Some(desc) = ann.description {
                            obj_set(&mut prop_schema, "description", CoreValue::Str(desc));
                        }
                        if ann.deprecated {
                            obj_set(&mut prop_schema, "deprecated", CoreValue::Bool(true));
                        }
                        match expr {
                            IrExpr::Lit(sc) => {
                                match scalar_to_js_value(sc) {
                                    Ok(v) => obj_set(&mut prop_schema, "default", v),
                                    Err(detail) => ec.losses.push(SchemaLoss {
                                        kind: SchemaLossKind::Int64Precision,
                                        path: prop_path.clone(),
                                        construct: "default".into(),
                                        boundary: SchemaLossBoundary::Input,
                                        impact: SchemaLossImpact::LossyRoundtrip,
                                        detail,
                                    }),
                                }
                                if ec.embed && matches!(sc, IrScalar::Float(_)) {
                                    obj_set(
                                        &mut prop_schema,
                                        "x-decl-default",
                                        obj_to_cv(vec![("expr".into(), ir_expr_to_cv(expr))]),
                                    );
                                }
                            }
                            other => {
                                ec.losses.push(SchemaLoss {
                                    kind: SchemaLossKind::ComputedDefault,
                                    path: prop_path.clone(),
                                    construct: "default".into(),
                                    boundary: SchemaLossBoundary::Input,
                                    impact: SchemaLossImpact::RuntimeOnly,
                                    detail: format!(
                                        "default for \"{name}\" is computed dynamically and cannot be represented as a static JSON default"
                                    ),
                                });
                                if expr_has_referrers(other) {
                                    ec.losses.push(SchemaLoss {
                                        kind: SchemaLossKind::ReverseQuery,
                                        path: prop_path.clone(),
                                        construct: "$referrers".into(),
                                        boundary: SchemaLossBoundary::Both,
                                        impact: SchemaLossImpact::RuntimeOnly,
                                        detail: format!(
                                            "default expression for \"{name}\" uses $referrers(...)"
                                        ),
                                    });
                                }
                                if ec.embed {
                                    obj_set(
                                        &mut prop_schema,
                                        "x-decl-default",
                                        obj_to_cv(vec![("expr".into(), ir_expr_to_cv(other))]),
                                    );
                                }
                            }
                        }
                        if ec.boundary == ExportBoundary::Output {
                            required.push(CoreValue::Str(name.clone()));
                        }
                        member_schemas.insert(name.clone(), prop_schema.clone());
                        obj_set(&mut properties, name, obj_to_cv(prop_schema));
                    }
                    IrMemberBody::Derived {
                        name,
                        ty: m_ty,
                        expr,
                    } => {
                        let prop_path = format!("{path}.{name}");
                        ec.losses.push(SchemaLoss {
                            kind: SchemaLossKind::DerivedComputation,
                            path: prop_path.clone(),
                            construct: format!("derived {name}"),
                            boundary: SchemaLossBoundary::Both,
                            impact: SchemaLossImpact::RuntimeOnly,
                            detail: format!("derived member \"{name}\" is computed by Decl engine"),
                        });
                        if expr_has_referrers(expr) {
                            ec.losses.push(SchemaLoss {
                                kind: SchemaLossKind::ReverseQuery,
                                path: prop_path.clone(),
                                construct: "$referrers".into(),
                                boundary: SchemaLossBoundary::Both,
                                impact: SchemaLossImpact::RuntimeOnly,
                                detail: format!("derived member \"{name}\" uses $referrers(...)"),
                            });
                        }
                        let mut prop_schema = if let Some(dt) = m_ty {
                            export_ir_type(dt, &prop_path, ec)
                        } else {
                            infer_expr_json_schema(expr, ec, &member_schemas)
                        };
                        obj_set(&mut prop_schema, "readOnly", CoreValue::Bool(true));
                        let ann = annotations_meta(&mem.annotations);
                        if let Some(desc) = ann.description {
                            obj_set(&mut prop_schema, "description", CoreValue::Str(desc));
                        }
                        if ann.deprecated {
                            obj_set(&mut prop_schema, "deprecated", CoreValue::Bool(true));
                        }
                        if ec.embed {
                            let mut meta = vec![("expr".into(), ir_expr_to_cv(expr))];
                            if let Some(dt) = m_ty {
                                meta.push(("type".into(), ir_type_to_cv(dt)));
                            }
                            if !mem.annotations.is_empty() {
                                meta.push(("annotations".into(), ir_anns_to_cv(&mem.annotations)));
                            }
                            obj_set(&mut prop_schema, "x-decl-derived", obj_to_cv(meta));
                        }
                        member_schemas.insert(name.clone(), prop_schema.clone());
                        obj_set(&mut properties, name, obj_to_cv(prop_schema));
                        if ec.boundary == ExportBoundary::Output {
                            required.push(CoreValue::Str(name.clone()));
                        }
                    }
                    IrMemberBody::Hidden { name, expr, .. } => {
                        let prop_path = format!("{path}.{name}");
                        ec.losses.push(SchemaLoss {
                            kind: SchemaLossKind::HiddenMember,
                            path: prop_path.clone(),
                            construct: format!("hidden {name}"),
                            boundary: SchemaLossBoundary::Both,
                            impact: SchemaLossImpact::RuntimeOnly,
                            detail: format!(
                                "hidden member \"{name}\" is omitted from serialized JSON output"
                            ),
                        });
                        if expr_has_referrers(expr) {
                            ec.losses.push(SchemaLoss {
                                kind: SchemaLossKind::ReverseQuery,
                                path: prop_path,
                                construct: "$referrers".into(),
                                boundary: SchemaLossBoundary::Both,
                                impact: SchemaLossImpact::RuntimeOnly,
                                detail: format!("hidden member \"{name}\" uses $referrers(...)"),
                            });
                        }
                        if ec.embed {
                            hidden_rules.push(ir_member_to_cv(mem));
                        }
                    }
                    IrMemberBody::Context { variable, .. } => {
                        ec.losses.push(SchemaLoss {
                            kind: SchemaLossKind::SemanticConstraint,
                            path: format!("{path}.{variable}"),
                            construct: format!("context {variable}"),
                            boundary: SchemaLossBoundary::Both,
                            impact: SchemaLossImpact::LossyRoundtrip,
                            detail: format!(
                                "inherited context binding \"{variable}\" is Decl-only"
                            ),
                        });
                        if ec.embed {
                            constraint_rules.push(ir_member_to_cv(mem));
                        }
                    }
                    IrMemberBody::Assert { .. } | IrMemberBody::When { .. } => {
                        record_rule_walk(mem, path, ec);
                        if ec.embed {
                            constraint_rules.push(ir_member_to_cv(mem));
                        }
                    }
                }
            }

            let mut out = vec![
                ("type".into(), CoreValue::Str("object".into())),
                ("properties".into(), obj_to_cv(properties)),
            ];
            if !required.is_empty() {
                out.push(("required".into(), CoreValue::Array(required)));
            }
            out.push(("additionalProperties".into(), CoreValue::Bool(*open)));
            if ec.embed {
                if !hidden_rules.is_empty() {
                    out.push(("x-decl-hidden".into(), CoreValue::Array(hidden_rules)));
                }
                if !constraint_rules.is_empty() {
                    out.push((
                        "x-decl-constraints".into(),
                        CoreValue::Array(constraint_rules),
                    ));
                }
                out.push(("x-decl-member-order".into(), CoreValue::Array(member_order)));
            }
            out
        }
        IrType::Named {
            name,
            args,
            preds,
            ext,
        } => {
            if name == "ref" && args.len() == 1 {
                let target_disp = type_display(&args[0]).to_string();
                ec.losses.push(SchemaLoss {
                    kind: SchemaLossKind::ReferenceTarget,
                    path: path.to_string(),
                    construct: format!("ref<{target_disp}>"),
                    boundary: SchemaLossBoundary::Both,
                    impact: SchemaLossImpact::LossyRoundtrip,
                    detail: format!(
                        "typed reference target ref<{target_disp}> is narrowed to canonical Decl path string"
                    ),
                });
                let mut out = vec![
                    ("type".into(), CoreValue::Str("string".into())),
                    (
                        "pattern".into(),
                        CoreValue::Str(CANONICAL_REF_PATTERN.into()),
                    ),
                ];
                if ec.embed {
                    out.push((
                        "x-decl-ref".into(),
                        obj_to_cv(vec![("target".into(), ir_type_to_cv(&args[0]))]),
                    ));
                }
                return out;
            }
            if name == "quantity" && args.len() == 1 {
                let dim_disp = type_display(&args[0]).to_string();
                let units = extract_unit_enum_for_dimension(&args[0], ec.env);
                ec.losses.push(SchemaLoss {
                    kind: SchemaLossKind::UnitQuantity,
                    path: path.to_string(),
                    construct: format!("quantity<{dim_disp}>"),
                    boundary: SchemaLossBoundary::Both,
                    impact: SchemaLossImpact::LossyRoundtrip,
                    detail: format!(
                        "dimensional quantity<{dim_disp}> is narrowed to {{ value, unit }} without unit conversion arithmetic"
                    ),
                });
                let unit_schema = if let Some(us) = units {
                    vec![
                        ("type".into(), CoreValue::Str("string".into())),
                        (
                            "enum".into(),
                            CoreValue::Array(us.into_iter().map(CoreValue::Str).collect()),
                        ),
                    ]
                } else {
                    vec![("type".into(), CoreValue::Str("string".into()))]
                };
                let mut out = vec![
                    ("type".into(), CoreValue::Str("object".into())),
                    (
                        "properties".into(),
                        obj_to_cv(vec![
                            (
                                "value".into(),
                                obj_to_cv(vec![("type".into(), CoreValue::Str("number".into()))]),
                            ),
                            ("unit".into(), obj_to_cv(unit_schema)),
                        ]),
                    ),
                    (
                        "required".into(),
                        CoreValue::Array(vec![
                            CoreValue::Str("value".into()),
                            CoreValue::Str("unit".into()),
                        ]),
                    ),
                    ("additionalProperties".into(), CoreValue::Bool(false)),
                ];
                if ec.embed {
                    out.push((
                        "x-decl-quantity".into(),
                        obj_to_cv(vec![("dim".into(), ir_type_to_cv(&args[0]))]),
                    ));
                }
                return out;
            }
            if name == "map" && args.len() == 2 {
                let map_ty = IrType::Map {
                    key: Box::new(args[0].clone()),
                    val: Box::new(args[1].clone()),
                };
                return export_ir_type(&map_ty, path, ec);
            }
            if matches!(name.as_str(), "int" | "uint" | "float" | "string")
                && args.is_empty()
                && ext.is_none()
            {
                if preds.is_empty() {
                    return export_ir_type(&IrType::Prim(name.clone()), path, ec);
                }
                if name == "int" {
                    let mut lo: Option<BigInt> = None;
                    let mut hi: Option<BigInt> = None;
                    let mut has_unnarrowed = false;
                    for pred in preds {
                        match match_int_pred(pred) {
                            None => has_unnarrowed = true,
                            Some((">=", v)) => {
                                lo = Some(match lo {
                                    Some(prev) if prev >= v => prev,
                                    _ => v,
                                });
                            }
                            Some((_, v)) => {
                                hi = Some(match hi {
                                    Some(prev) if prev <= v => prev,
                                    _ => v,
                                });
                            }
                        }
                    }
                    if has_unnarrowed {
                        ec.losses.push(SchemaLoss {
                            kind: SchemaLossKind::SemanticConstraint,
                            path: path.to_string(),
                            construct: "int refinement".into(),
                            boundary: SchemaLossBoundary::Both,
                            impact: SchemaLossImpact::LossyRoundtrip,
                            detail: "custom integer refinement predicate cannot be expressed in JSON Schema"
                                .into(),
                        });
                    }
                    if ec.bigint_json == BigintJsonMode::StringPattern {
                        let pat = if lo.as_ref().is_some_and(|v| v >= &BigInt::from(0)) {
                            UINT_STRING_PATTERN
                        } else {
                            INT_STRING_PATTERN
                        };
                        let mut out = vec![
                            ("type".into(), CoreValue::Str("string".into())),
                            ("pattern".into(), CoreValue::Str(pat.into())),
                        ];
                        if ec.embed {
                            out.push(("x-decl-type".into(), ir_type_to_cv(ty)));
                        }
                        return out;
                    }
                    let mut out = vec![("type".into(), CoreValue::Str("integer".into()))];
                    let mut safe_all = true;
                    if let Some(ref lb) = lo {
                        if is_safe_js_int(lb) {
                            out.push(("minimum".into(), CoreValue::Int(lb.clone())));
                        } else {
                            safe_all = false;
                        }
                    }
                    if let Some(ref hb) = hi {
                        if is_safe_js_int(hb) {
                            out.push(("maximum".into(), CoreValue::Int(hb.clone())));
                        } else {
                            safe_all = false;
                        }
                    }
                    if !safe_all || lo.is_none() || hi.is_none() {
                        let construct =
                            if lo.as_ref().is_some_and(|v| *v == BigInt::from(0)) && hi.is_none() {
                                "uint"
                            } else {
                                "int"
                            };
                        ec.losses.push(SchemaLoss {
                            kind: SchemaLossKind::Int64Precision,
                            path: path.to_string(),
                            construct: construct.into(),
                            boundary: SchemaLossBoundary::Both,
                            impact: SchemaLossImpact::RuntimeOnly,
                            detail: "arbitrary-precision Decl integer is narrowed to JSON integer"
                                .into(),
                        });
                    }
                    if ec.embed {
                        out.push(("x-decl-type".into(), ir_type_to_cv(ty)));
                    }
                    return out;
                }
                if name == "string" {
                    let mut out = vec![("type".into(), CoreValue::Str("string".into()))];
                    let mut has_unnarrowed = false;
                    let mut min_l: Option<i64> = None;
                    let mut max_l: Option<i64> = None;
                    for pred in preds {
                        match match_string_length_pred(pred) {
                            None => has_unnarrowed = true,
                            Some((">=", v)) => {
                                min_l = Some(min_l.map_or(v, |p| p.max(v)));
                            }
                            Some((_, v)) => {
                                max_l = Some(max_l.map_or(v, |p| p.min(v)));
                            }
                        }
                    }
                    if let Some(v) = min_l {
                        out.push(("minLength".into(), CoreValue::Int(BigInt::from(v))));
                    }
                    if let Some(v) = max_l {
                        out.push(("maxLength".into(), CoreValue::Int(BigInt::from(v))));
                    }
                    if has_unnarrowed {
                        ec.losses.push(SchemaLoss {
                            kind: SchemaLossKind::SemanticConstraint,
                            path: path.to_string(),
                            construct: "string refinement".into(),
                            boundary: SchemaLossBoundary::Both,
                            impact: SchemaLossImpact::LossyRoundtrip,
                            detail: "custom string refinement predicate cannot be expressed in JSON Schema"
                                .into(),
                        });
                    }
                    if ec.embed {
                        out.push(("x-decl-type".into(), ir_type_to_cv(ty)));
                    }
                    return out;
                }
                if name == "float" {
                    let mut out = vec![("type".into(), CoreValue::Str("number".into()))];
                    let mut has_unnarrowed = false;
                    for pred in preds {
                        match match_float_pred(pred) {
                            None => has_unnarrowed = true,
                            Some((">=", v)) => out.push(("minimum".into(), CoreValue::Float(v))),
                            Some(("<=", v)) => out.push(("maximum".into(), CoreValue::Float(v))),
                            Some(("<", v)) => {
                                out.push(("exclusiveMaximum".into(), CoreValue::Float(v)));
                            }
                            Some((_, v)) => {
                                out.push(("exclusiveMinimum".into(), CoreValue::Float(v)));
                            }
                        }
                    }
                    if has_unnarrowed {
                        ec.losses.push(SchemaLoss {
                            kind: SchemaLossKind::SemanticConstraint,
                            path: path.to_string(),
                            construct: "float refinement".into(),
                            boundary: SchemaLossBoundary::Both,
                            impact: SchemaLossImpact::LossyRoundtrip,
                            detail: "custom float refinement predicate cannot be expressed in JSON Schema"
                                .into(),
                        });
                    }
                    if ec.embed {
                        out.push(("x-decl-type".into(), ir_type_to_cv(ty)));
                    }
                    return out;
                }
            }
            if args.is_empty() && ext.is_none() && preds.is_empty() {
                if ec.anon_root_name.as_deref() == Some(name.as_str()) {
                    if let Some(anon_ty) = ec.type_decls_by_name.get(name).map(|d| d.ty) {
                        return export_ir_type(anon_ty, "$", ec);
                    }
                }
                if ec.type_decls_by_name.contains_key(name) {
                    return vec![("$ref".into(), CoreValue::Str(format!("#/$defs/{name}")))];
                }
            }
            if ext.is_some() || !preds.is_empty() {
                let base_schema = if let (Some(e), "__RefineBase") = (ext, name.as_str()) {
                    export_ir_type(e, path, ec)
                } else {
                    let base_ty = IrType::Named {
                        name: name.clone(),
                        args: args.clone(),
                        preds: Vec::new(),
                        ext: None,
                    };
                    export_ir_type(&base_ty, path, ec)
                };
                if !preds.is_empty() {
                    ec.losses.push(SchemaLoss {
                        kind: SchemaLossKind::SemanticConstraint,
                        path: path.to_string(),
                        construct: format!("refinement {name}"),
                        boundary: SchemaLossBoundary::Both,
                        impact: SchemaLossImpact::LossyRoundtrip,
                        detail: format!(
                            "type refinement predicate(s) on {name} cannot be represented in JSON Schema"
                        ),
                    });
                }
                if let Some(e) = ext {
                    if name != "__RefineBase" {
                        let ext_schema = export_ir_type(e, path, ec);
                        let mut out = vec![(
                            "allOf".into(),
                            CoreValue::Array(vec![obj_to_cv(base_schema), obj_to_cv(ext_schema)]),
                        )];
                        if ec.embed {
                            out.push(("x-decl-type".into(), ir_type_to_cv(ty)));
                        }
                        return out;
                    }
                }
                let mut out = base_schema;
                if ec.embed {
                    obj_set(&mut out, "x-decl-type", ir_type_to_cv(ty));
                }
                return out;
            }
            if ec.embed {
                vec![("x-decl-type".into(), ir_type_to_cv(ty))]
            } else {
                Vec::new()
            }
        }
        IrType::Func { .. } => {
            ec.losses.push(SchemaLoss {
                kind: SchemaLossKind::SemanticConstraint,
                path: path.to_string(),
                construct: "function type".into(),
                boundary: SchemaLossBoundary::Both,
                impact: SchemaLossImpact::Rejected,
                detail: "function types cannot be serialized to JSON Schema".into(),
            });
            if ec.embed {
                vec![("x-decl-type".into(), ir_type_to_cv(ty))]
            } else {
                Vec::new()
            }
        }
    }
}

/// Export a compiled schema, core model, or raw [`SchemaType`] into JSON Schema Draft 2020-12
/// paired with an explicit loss report.
pub fn to_json_schema<'a>(
    target: impl Into<JsonSchemaTarget<'a>>,
    options: Option<&ToJsonSchemaOptions>,
) -> Result<JsonSchemaResult, SchemaLossError> {
    let opts = options.cloned().unwrap_or_default();
    let owned_model: CompiledModel;
    let compiled_model: &CompiledModel = match target.into() {
        JsonSchemaTarget::Compiled(c) => c.model(),
        JsonSchemaTarget::Model(m) => m,
        JsonSchemaTarget::Type(t) => {
            owned_model = TypeCompiler::compile(t, None)
                .map_err(|e| SchemaLossError::new(Vec::new(), Some(e.message)))?
                .model()
                .clone();
            &owned_model
        }
    };

    let envelope = normalize_envelope(compiled_model.envelope());
    let entry_mod = envelope
        .modules
        .iter()
        .find(|m| m.id == envelope.entry)
        .unwrap_or(&envelope.modules[0]);

    let has_anon_root = entry_mod
        .declarations
        .iter()
        .any(|d| matches!(&d.body, IrDeclBody::Type { name, .. } if name == "__Root"));
    let has_value_input = entry_mod
        .declarations
        .iter()
        .any(|d| matches!(&d.body, IrDeclBody::Input { name, .. } if name == "__value"));
    let anon_root_name = if has_anon_root && has_value_input {
        Some("__Root".to_string())
    } else {
        None
    };

    let mut type_decls_by_name: BTreeMap<String, TypeDeclInfo<'_>> = BTreeMap::new();
    let mut type_decl_order: Vec<String> = Vec::new();
    let mut func_decls_by_name: BTreeMap<String, FuncDeclInfo<'_>> = BTreeMap::new();
    let mut const_decls_by_name: BTreeMap<String, ConstDeclInfo<'_>> = BTreeMap::new();
    let mut inputs: Vec<(&str, &IrType)> = Vec::new();
    let mut outputs: Vec<(&str, &IrType)> = Vec::new();

    for m in &envelope.modules {
        for d in &m.declarations {
            match &d.body {
                IrDeclBody::Type {
                    name,
                    params,
                    ty,
                    tail,
                } => {
                    if !type_decls_by_name.contains_key(name) || m.id == entry_mod.id {
                        if !type_decls_by_name.contains_key(name) {
                            type_decl_order.push(name.clone());
                        }
                        type_decls_by_name.insert(
                            name.clone(),
                            TypeDeclInfo {
                                params_empty: params.is_empty(),
                                ty,
                                tail: tail.as_ref(),
                                exported: d.exported,
                                annotations: &d.annotations,
                            },
                        );
                    }
                }
                IrDeclBody::Func { name, ret, .. } if m.id == entry_mod.id => {
                    func_decls_by_name.insert(name.clone(), FuncDeclInfo { ret: ret.as_ref() });
                }
                IrDeclBody::Const { name, ty, .. } if m.id == entry_mod.id => {
                    const_decls_by_name.insert(name.clone(), ConstDeclInfo { ty: ty.as_ref() });
                }
                IrDeclBody::Input { name, ty, .. } if m.id == entry_mod.id => {
                    inputs.push((name.as_str(), ty));
                }
                IrDeclBody::Output { name, ty, .. } if m.id == entry_mod.id => {
                    outputs.push((name.as_str(), ty));
                }
                _ => {}
            }
        }
    }

    let mut ec = ExportContext {
        env: compiled_model.linked_entry_env(),
        boundary: opts.boundary,
        bigint_json: opts.bigint_json,
        embed: opts.loss_policy == LossPolicy::Embed,
        type_decls_by_name,
        func_decls_by_name,
        const_decls_by_name,
        losses: Vec::new(),
        anon_root_name: anon_root_name.clone(),
    };

    let mut defs: JsObj = Vec::new();
    for name in &type_decl_order {
        if anon_root_name.as_deref() == Some(name.as_str()) {
            continue;
        }
        let info = &ec.type_decls_by_name[name];
        if !info.params_empty {
            continue;
        }
        let ty = info.ty;
        let tail = info.tail;
        let exported = info.exported;
        let anns = info.annotations;
        let mut def_schema = export_ir_type(ty, name, &mut ec);
        let ann = annotations_meta(anns);
        if let Some(desc) = ann.description {
            obj_set(&mut def_schema, "description", CoreValue::Str(desc));
        }
        if ann.deprecated {
            obj_set(&mut def_schema, "deprecated", CoreValue::Bool(true));
        }
        apply_tail_loss(tail, name, &format!("type {name} else"), &mut ec);
        if ec.embed {
            let mut decl_meta = Vec::new();
            decl_meta.push(("exported".into(), CoreValue::Bool(exported)));
            if let Some(tl) = tail {
                decl_meta.push(("tail".into(), ir_tail_to_cv(tl)));
            }
            if !anns.is_empty() {
                decl_meta.push(("annotations".into(), ir_anns_to_cv(anns)));
            }
            if !decl_meta.is_empty() {
                obj_set(&mut def_schema, "x-decl-meta", obj_to_cv(decl_meta));
            }
        }
        defs.push((name.clone(), obj_to_cv(def_schema)));
    }

    let mut root_body: JsObj = Vec::new();
    let mut root_desc: Option<String> = None;
    let mut root_deprecated = false;
    let mut root_anns: Option<&[IrAnnotation]> = None;
    let mut root_tail: Option<&IrElseTail> = None;
    let mut root_exported = false;
    let mut root_is_anon = false;

    if let Some(ref rt_name) = opts.root_type {
        if !ec.type_decls_by_name.contains_key(rt_name) {
            return Err(SchemaLossError::new(
                Vec::new(),
                Some(format!("to_json_schema: unknown rootType \"{rt_name}\"")),
            ));
        }
        root_body.push(("$ref".into(), CoreValue::Str(format!("#/$defs/{rt_name}"))));
    } else if let Some(ref anon) = anon_root_name {
        if let Some(info) = ec.type_decls_by_name.get(anon) {
            let ty = info.ty;
            let anns = info.annotations;
            let tail = info.tail;
            let exp = info.exported;
            let ann = annotations_meta(anns);
            root_desc = ann.description;
            root_deprecated = ann.deprecated;
            root_anns = Some(anns);
            root_tail = tail;
            root_exported = exp;
            root_is_anon = true;
            root_body = export_ir_type(ty, "$", &mut ec);
            apply_tail_loss(tail, "$", "root else", &mut ec);
        }
    } else if opts.boundary == ExportBoundary::Output && outputs.len() == 1 {
        let o_ty = outputs[0].1;
        root_body = match o_ty {
            IrType::Named { name, .. } if ec.type_decls_by_name.contains_key(name) => {
                vec![("$ref".into(), CoreValue::Str(format!("#/$defs/{name}")))]
            }
            _ => export_ir_type(o_ty, "$", &mut ec),
        };
    } else if inputs.len() == 1 {
        let i_ty = inputs[0].1;
        root_body = match i_ty {
            IrType::Named { name, .. } if ec.type_decls_by_name.contains_key(name) => {
                vec![("$ref".into(), CoreValue::Str(format!("#/$defs/{name}")))]
            }
            _ => export_ir_type(i_ty, "$", &mut ec),
        };
    } else if inputs.len() > 1 {
        let mut props = Vec::with_capacity(inputs.len());
        let mut req = Vec::with_capacity(inputs.len());
        for (inp_name, inp_ty) in &inputs {
            let s = export_ir_type(inp_ty, &format!("$.{inp_name}"), &mut ec);
            props.push(((*inp_name).to_string(), obj_to_cv(s)));
            req.push(CoreValue::Str((*inp_name).to_string()));
        }
        root_body = vec![
            ("type".into(), CoreValue::Str("object".into())),
            ("properties".into(), obj_to_cv(props)),
            ("required".into(), CoreValue::Array(req)),
            ("additionalProperties".into(), CoreValue::Bool(false)),
        ];
    } else if outputs.len() == 1 {
        root_body = export_ir_type(outputs[0].1, "$", &mut ec);
    } else if let Some(last_name) = type_decl_order.last() {
        root_body = vec![(
            "$ref".into(),
            CoreValue::Str(format!("#/$defs/{last_name}")),
        )];
    }

    let mut schema: JsObj = vec![(
        "$schema".into(),
        CoreValue::Str(DRAFT_2020_12_SCHEMA_URI.into()),
    )];
    if let Some(title) = opts.title {
        schema.push(("title".into(), CoreValue::Str(title)));
    }
    if let Some(desc) = root_desc {
        schema.push(("description".into(), CoreValue::Str(desc)));
    }
    if root_deprecated {
        schema.push(("deprecated".into(), CoreValue::Bool(true)));
    }
    for (k, v) in root_body {
        obj_set(&mut schema, &k, v);
    }
    if !defs.is_empty() {
        schema.push(("$defs".into(), obj_to_cv(defs)));
    }

    if ec.embed {
        schema.push(("x-decl-version".into(), CoreValue::Str(IR_VERSION.into())));
        schema.push((
            "x-decl-entry".into(),
            CoreValue::Str(envelope.entry.clone()),
        ));
        if !envelope.extensions.is_empty() {
            schema.push((
                "x-decl-extensions".into(),
                CoreValue::Array(
                    envelope
                        .extensions
                        .iter()
                        .map(|s| CoreValue::Str(s.clone()))
                        .collect(),
                ),
            ));
        }
        let mod_decls: Vec<CoreValue> = entry_mod
            .declarations
            .iter()
            .map(|d| {
                let (d_kind, d_name, generic) = match &d.body {
                    IrDeclBody::Type { name, params, .. } => {
                        ("type", Some(name.as_str()), Some(!params.is_empty()))
                    }
                    IrDeclBody::Const { name, .. } => ("const", Some(name.as_str()), None),
                    IrDeclBody::Func { name, .. } => ("func", Some(name.as_str()), None),
                    IrDeclBody::Output { name, .. } => ("output", Some(name.as_str()), None),
                    IrDeclBody::Input { name, .. } => ("input", Some(name.as_str()), None),
                    IrDeclBody::Diagnostic { name, .. } => {
                        ("diagnostic", Some(name.as_str()), None)
                    }
                    IrDeclBody::Dimension { name, .. } => ("dimension", Some(name.as_str()), None),
                    IrDeclBody::Unit { name, .. } => ("unit", Some(name.as_str()), None),
                    IrDeclBody::Import { .. } => ("import", None, None),
                    IrDeclBody::ReExport { .. } => ("re_export", None, None),
                };
                let mut item = vec![("d".into(), CoreValue::Str(d_kind.into()))];
                if let Some(n) = d_name {
                    item.push(("name".into(), CoreValue::Str(n.into())));
                }
                if let Some(g) = generic {
                    item.push(("generic".into(), CoreValue::Bool(g)));
                }
                obj_to_cv(item)
            })
            .collect();
        schema.push((
            "x-decl-module".into(),
            obj_to_cv(vec![
                ("id".into(), CoreValue::Str(entry_mod.id.clone())),
                ("declarations".into(), CoreValue::Array(mod_decls)),
            ]),
        ));
        let non_type_decls: Vec<CoreValue> = entry_mod
            .declarations
            .iter()
            .filter(|d| !matches!(&d.body, IrDeclBody::Type { params, .. } if params.is_empty()))
            .map(ir_decl_to_cv)
            .collect();
        if !non_type_decls.is_empty() {
            schema.push(("x-decl-decls".into(), CoreValue::Array(non_type_decls)));
        }
        if root_is_anon {
            if let Some(anon) = anon_root_name {
                let mut ar = vec![
                    ("name".into(), CoreValue::Str(anon)),
                    ("exported".into(), CoreValue::Bool(root_exported)),
                ];
                if let Some(anns) = root_anns {
                    if !anns.is_empty() {
                        ar.push(("annotations".into(), ir_anns_to_cv(anns)));
                    }
                }
                if let Some(tl) = root_tail {
                    ar.push(("tail".into(), ir_tail_to_cv(tl)));
                }
                schema.push(("x-decl-anon-root".into(), obj_to_cv(ar)));
            }
        }
        if envelope.modules.len() > 1 {
            let extra: Vec<CoreValue> = envelope
                .modules
                .iter()
                .filter(|m| m.id != entry_mod.id)
                .map(ir_module_to_cv)
                .collect();
            schema.push(("x-decl-extra-modules".into(), CoreValue::Array(extra)));
        }
    }

    let sorted_losses = sort_losses(ec.losses);
    let fidelity = if sorted_losses.is_empty() {
        SchemaFidelity::Exact
    } else {
        SchemaFidelity::Narrowed
    };
    if opts.loss_policy == LossPolicy::Strict && !sorted_losses.is_empty() {
        return Err(SchemaLossError::new(sorted_losses, None));
    }
    Ok(JsonSchemaResult {
        schema: obj_to_cv(schema),
        losses: sorted_losses,
        fidelity,
    })
}

// ---------------- Import: JSON Schema Draft 2020-12 -> Decl Model ----------------

struct ImportContext<'a> {
    losses: Vec<SchemaLoss>,
    defs_by_name: &'a BTreeMap<String, &'a JsObj>,
}

fn cv_to_ir_scalar(v: &CoreValue) -> Option<IrScalar> {
    match v {
        CoreValue::Null => Some(IrScalar::Null),
        CoreValue::Bool(b) => Some(IrScalar::Bool(*b)),
        CoreValue::Str(s) => Some(IrScalar::Str(s.clone())),
        CoreValue::Int(b) => Some(IrScalar::Int(b.to_string())),
        CoreValue::Float(f) => Some(IrScalar::Float(canonical_float(*f).ok()?)),
        _ => None,
    }
}

fn recover_member_from_prop_schema(prop_name: &str, prop_obj: &JsObj) -> Option<IrMember> {
    let CoreValue::Object(dmeta) = obj_get(prop_obj, "x-decl-derived")? else {
        return None;
    };
    let expr = obj_get(dmeta, "expr").and_then(cv_to_ir_expr)?;
    let ty = obj_get(dmeta, "type").and_then(cv_to_ir_type);
    let annotations = obj_get(dmeta, "annotations")
        .and_then(cv_to_ir_anns)
        .unwrap_or_default();
    Some(IrMember {
        body: IrMemberBody::Derived {
            name: prop_name.to_string(),
            ty,
            expr,
        },
        annotations,
        origin: None,
    })
}

fn reconstruct_ir_type_from_embed(node: &JsObj, ic: &mut ImportContext<'_>, path: &str) -> IrType {
    if let Some(ty) = obj_get(node, "x-decl-type").and_then(cv_to_ir_type) {
        return ty;
    }
    if let Some(CoreValue::Object(r)) = obj_get(node, "x-decl-ref") {
        if let Some(target) = obj_get(r, "target").and_then(cv_to_ir_type) {
            return IrType::Named {
                name: "ref".into(),
                args: vec![target],
                preds: Vec::new(),
                ext: None,
            };
        }
    }
    if let Some(CoreValue::Object(q)) = obj_get(node, "x-decl-quantity") {
        if let Some(dim) = obj_get(q, "dim").and_then(cv_to_ir_type) {
            return IrType::Named {
                name: "quantity".into(),
                args: vec![dim],
                preds: Vec::new(),
                ext: None,
            };
        }
    }
    if let Some(CoreValue::Str(r)) = obj_get(node, "$ref") {
        if let Some(rest) = r.strip_prefix("#/$defs/") {
            return IrType::Named {
                name: rest.to_string(),
                args: Vec::new(),
                preds: Vec::new(),
                ext: None,
            };
        }
    }
    if let Some(cv) = obj_get(node, "const") {
        if let Some(sc) = cv_to_ir_scalar(cv) {
            return IrType::Lit(sc);
        }
    }
    if let Some(CoreValue::Array(items)) = obj_get(node, "enum") {
        let arms: Vec<IrType> = items
            .iter()
            .filter_map(cv_to_ir_scalar)
            .map(IrType::Lit)
            .collect();
        return IrType::Union(arms);
    }
    if let Some(CoreValue::Array(arms)) = obj_get(node, "anyOf") {
        let out = arms
            .iter()
            .enumerate()
            .filter_map(|(idx, a)| {
                let CoreValue::Object(ao) = a else {
                    return None;
                };
                Some(reconstruct_ir_type_from_embed(
                    ao,
                    ic,
                    &format!("{path}|{idx}"),
                ))
            })
            .collect();
        return IrType::Union(out);
    }
    if let Some(CoreValue::Array(arms)) = obj_get(node, "allOf") {
        let out = arms
            .iter()
            .enumerate()
            .filter_map(|(idx, a)| {
                let CoreValue::Object(ao) = a else {
                    return None;
                };
                Some(reconstruct_ir_type_from_embed(
                    ao,
                    ic,
                    &format!("{path}&{idx}"),
                ))
            })
            .collect();
        return IrType::Isect(out);
    }
    if matches!(obj_get(node, "type"), Some(CoreValue::Str(t)) if t == "array")
        || matches!(obj_get(node, "items"), Some(CoreValue::Object(_)))
    {
        let elem = match obj_get(node, "items") {
            Some(CoreValue::Object(io)) => {
                reconstruct_ir_type_from_embed(io, ic, &format!("{path}[]"))
            }
            _ => IrType::Prim("string".into()),
        };
        let lo = obj_get(node, "minItems")
            .and_then(cv_num_f64)
            .map(|n| IrBound::Int(format!("{:.0}", n)));
        let hi = obj_get(node, "maxItems")
            .and_then(cv_num_f64)
            .map(|n| IrBound::Int(format!("{:.0}", n)));
        return IrType::Array {
            elem: Box::new(elem),
            lo,
            hi,
            excl: false,
        };
    }
    if matches!(obj_get(node, "type"), Some(CoreValue::Str(t)) if t == "object")
        && matches!(
            obj_get(node, "x-decl-member-order"),
            Some(CoreValue::Array(_))
        )
    {
        let props: &JsObj = match obj_get(node, "properties") {
            Some(CoreValue::Object(ps)) => ps,
            _ => &const { Vec::new() },
        };
        let CoreValue::Array(raw_order) = obj_get(node, "x-decl-member-order").expect("checked")
        else {
            unreachable!();
        };
        let mut hidden_map: BTreeMap<String, IrMember> = BTreeMap::new();
        if let Some(CoreValue::Array(hlist)) = obj_get(node, "x-decl-hidden") {
            for hcv in hlist {
                if let Some(hm) = cv_to_ir_member(hcv) {
                    if let IrMemberBody::Hidden { ref name, .. } = hm.body {
                        hidden_map.insert(name.clone(), hm);
                    }
                }
            }
        }
        let mut members = Vec::with_capacity(raw_order.len());
        for mcv in raw_order {
            let Some(orig_mem) = cv_to_ir_member(mcv) else {
                continue;
            };
            match &orig_mem.body {
                IrMemberBody::Hidden { name, .. } => {
                    members.push(hidden_map.get(name).cloned().unwrap_or(orig_mem));
                }
                IrMemberBody::Derived { name, .. } => {
                    let rec = obj_get(props, name).and_then(|pv| {
                        let CoreValue::Object(po) = pv else {
                            return None;
                        };
                        recover_member_from_prop_schema(name, po)
                    });
                    members.push(rec.unwrap_or(orig_mem));
                }
                IrMemberBody::Required { name, .. } => {
                    if let Some(CoreValue::Object(po)) = obj_get(props, name) {
                        let inner_ty =
                            reconstruct_ir_type_from_embed(po, ic, &format!("{path}.{name}"));
                        members.push(IrMember {
                            body: IrMemberBody::Required {
                                name: name.clone(),
                                ty: inner_ty,
                            },
                            annotations: orig_mem.annotations,
                            origin: None,
                        });
                    } else {
                        members.push(orig_mem);
                    }
                }
                IrMemberBody::Optional { name, .. } => {
                    if let Some(CoreValue::Object(po)) = obj_get(props, name) {
                        let inner_ty =
                            reconstruct_ir_type_from_embed(po, ic, &format!("{path}.{name}"));
                        members.push(IrMember {
                            body: IrMemberBody::Optional {
                                name: name.clone(),
                                ty: inner_ty,
                            },
                            annotations: orig_mem.annotations,
                            origin: None,
                        });
                    } else {
                        members.push(orig_mem);
                    }
                }
                IrMemberBody::Defaulted { name, expr, .. } => {
                    if let Some(CoreValue::Object(po)) = obj_get(props, name) {
                        let inner_ty =
                            reconstruct_ir_type_from_embed(po, ic, &format!("{path}.{name}"));
                        let recovered_expr = obj_get(po, "x-decl-default")
                            .and_then(|v| match v {
                                CoreValue::Object(o) => obj_get(o, "expr").and_then(cv_to_ir_expr),
                                _ => None,
                            })
                            .or_else(|| {
                                obj_get(po, "default")
                                    .and_then(cv_to_ir_scalar)
                                    .map(IrExpr::Lit)
                            })
                            .unwrap_or_else(|| expr.clone());
                        members.push(IrMember {
                            body: IrMemberBody::Defaulted {
                                name: name.clone(),
                                ty: inner_ty,
                                expr: recovered_expr,
                            },
                            annotations: orig_mem.annotations,
                            origin: None,
                        });
                    } else {
                        members.push(orig_mem);
                    }
                }
                _ => members.push(orig_mem),
            }
        }
        let open = matches!(
            obj_get(node, "additionalProperties"),
            Some(CoreValue::Bool(true))
        );
        return IrType::Record { members, open };
    }
    if matches!(obj_get(node, "type"), Some(CoreValue::Str(t)) if t == "object")
        && !obj_has(node, "properties")
    {
        if let Some(CoreValue::Object(ap)) = obj_get(node, "additionalProperties") {
            let key_ty = match obj_get(node, "propertyNames") {
                Some(CoreValue::Object(pn)) => {
                    reconstruct_ir_type_from_embed(pn, ic, &format!("{path}<key>"))
                }
                _ => IrType::Prim("string".into()),
            };
            let val_ty = reconstruct_ir_type_from_embed(ap, ic, &format!("{path}[*]"));
            return IrType::Map {
                key: Box::new(key_ty),
                val: Box::new(val_ty),
            };
        }
    }
    convert_foreign_json_schema(&CoreValue::Object(node.clone()), path, ic)
}

fn convert_foreign_json_schema(
    node_raw: &CoreValue,
    path: &str,
    ic: &mut ImportContext<'_>,
) -> IrType {
    if let CoreValue::Bool(b) = node_raw {
        if !b {
            ic.losses.push(SchemaLoss {
                kind: SchemaLossKind::UnsupportedCombinator,
                path: path.to_string(),
                construct: "false schema".into(),
                boundary: SchemaLossBoundary::Both,
                impact: SchemaLossImpact::Rejected,
                detail: "boolean false schema (never valid) has no direct Decl type equivalent"
                    .into(),
            });
        }
        return IrType::Union(vec![
            IrType::Prim("string".into()),
            IrType::Prim("int".into()),
            IrType::Prim("float".into()),
            IrType::Prim("bool".into()),
            IrType::Prim("null".into()),
            IrType::Array {
                elem: Box::new(IrType::Prim("string".into())),
                lo: None,
                hi: None,
                excl: false,
            },
            IrType::Record {
                members: Vec::new(),
                open: true,
            },
        ]);
    }
    let CoreValue::Object(node) = node_raw else {
        ic.losses.push(SchemaLoss {
            kind: SchemaLossKind::UnsupportedCombinator,
            path: path.to_string(),
            construct: "invalid schema node".into(),
            boundary: SchemaLossBoundary::Both,
            impact: SchemaLossImpact::Rejected,
            detail: "expected JSON Schema object or boolean".into(),
        });
        return IrType::Prim("string".into());
    };

    const UNSUPPORTED_KEYS: &[&str] = &[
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
    ];
    for uk in UNSUPPORTED_KEYS {
        if obj_has(node, uk) {
            ic.losses.push(SchemaLoss {
                kind: SchemaLossKind::UnsupportedCombinator,
                path: path.to_string(),
                construct: (*uk).to_string(),
                boundary: SchemaLossBoundary::Both,
                impact: SchemaLossImpact::LossyRoundtrip,
                detail: format!(
                    "JSON Schema keyword \"{uk}\" is not supported directly by Decl structural types"
                ),
            });
        }
    }
    if matches!(obj_get(node, "uniqueItems"), Some(CoreValue::Bool(true))) {
        ic.losses.push(SchemaLoss {
            kind: SchemaLossKind::UnsupportedCombinator,
            path: path.to_string(),
            construct: "uniqueItems".into(),
            boundary: SchemaLossBoundary::Both,
            impact: SchemaLossImpact::LossyRoundtrip,
            detail: "JSON Schema \"uniqueItems: true\" is not enforced structurally by Decl arrays"
                .into(),
        });
    }

    if let Some(CoreValue::Str(ref_str)) = obj_get(node, "$ref") {
        if let Some(target_name) = ref_str
            .strip_prefix("#/$defs/")
            .or_else(|| ref_str.strip_prefix("#/definitions/"))
        {
            if !target_name.contains('/') && ic.defs_by_name.contains_key(target_name) {
                return IrType::Named {
                    name: target_name.to_string(),
                    args: Vec::new(),
                    preds: Vec::new(),
                    ext: None,
                };
            }
        }
        ic.losses.push(SchemaLoss {
            kind: SchemaLossKind::UnsupportedCombinator,
            path: path.to_string(),
            construct: format!("$ref {ref_str}"),
            boundary: SchemaLossBoundary::Both,
            impact: SchemaLossImpact::Rejected,
            detail: format!(
                "external or unsupported JSON Pointer $ref \"{ref_str}\" cannot be linked in Decl"
            ),
        });
        return IrType::Prim("string".into());
    }

    if let Some(cv) = obj_get(node, "const") {
        if let Some(sc) = cv_to_ir_scalar(cv) {
            return IrType::Lit(sc);
        }
        ic.losses.push(SchemaLoss {
            kind: SchemaLossKind::UnsupportedCombinator,
            path: path.to_string(),
            construct: "const object/array".into(),
            boundary: SchemaLossBoundary::Both,
            impact: SchemaLossImpact::LossyRoundtrip,
            detail: "non-scalar JSON Schema \"const\" cannot be lowered to a literal scalar type"
                .into(),
        });
        return IrType::Record {
            members: Vec::new(),
            open: true,
        };
    }

    if let Some(CoreValue::Array(items)) = obj_get(node, "enum") {
        let mut arms = Vec::new();
        for v in items {
            if let Some(sc) = cv_to_ir_scalar(v) {
                arms.push(IrType::Lit(sc));
            } else {
                ic.losses.push(SchemaLoss {
                    kind: SchemaLossKind::UnsupportedCombinator,
                    path: path.to_string(),
                    construct: "enum non-scalar".into(),
                    boundary: SchemaLossBoundary::Both,
                    impact: SchemaLossImpact::LossyRoundtrip,
                    detail: "non-scalar enum member omitted in Decl union".into(),
                });
            }
        }
        if arms.len() == 1 {
            return arms.into_iter().next().expect("checked");
        }
        if arms.is_empty() {
            arms.push(IrType::Prim("null".into()));
        }
        return IrType::Union(arms);
    }

    if let Some(CoreValue::Array(arms)) = obj_get(node, "anyOf") {
        if !arms.is_empty() {
            let converted: Vec<IrType> = arms
                .iter()
                .enumerate()
                .map(|(idx, a)| convert_foreign_json_schema(a, &format!("{path}.anyOf[{idx}]"), ic))
                .collect();
            return if converted.len() == 1 {
                converted.into_iter().next().expect("checked")
            } else {
                IrType::Union(converted)
            };
        }
    }

    if let Some(CoreValue::Array(arms)) = obj_get(node, "oneOf") {
        if !arms.is_empty() {
            ic.losses.push(SchemaLoss {
                kind: SchemaLossKind::UnsupportedCombinator,
                path: path.to_string(),
                construct: "oneOf".into(),
                boundary: SchemaLossBoundary::Both,
                impact: SchemaLossImpact::LossyRoundtrip,
                detail: "JSON Schema exclusive \"oneOf\" is widened to Decl union type".into(),
            });
            let converted: Vec<IrType> = arms
                .iter()
                .enumerate()
                .map(|(idx, a)| convert_foreign_json_schema(a, &format!("{path}.oneOf[{idx}]"), ic))
                .collect();
            return if converted.len() == 1 {
                converted.into_iter().next().expect("checked")
            } else {
                IrType::Union(converted)
            };
        }
    }

    if let Some(CoreValue::Array(arms)) = obj_get(node, "allOf") {
        if !arms.is_empty() {
            let converted: Vec<IrType> = arms
                .iter()
                .enumerate()
                .map(|(idx, a)| convert_foreign_json_schema(a, &format!("{path}.allOf[{idx}]"), ic))
                .collect();
            return if converted.len() == 1 {
                converted.into_iter().next().expect("checked")
            } else {
                IrType::Isect(converted)
            };
        }
    }

    if let Some(CoreValue::Array(ty_arr)) = obj_get(node, "type") {
        let arms: Vec<IrType> = ty_arr
            .iter()
            .map(|t| {
                let mut cloned = node.clone();
                obj_set(&mut cloned, "type", t.clone());
                convert_foreign_json_schema(&CoreValue::Object(cloned), path, ic)
            })
            .collect();
        return if arms.len() == 1 {
            arms.into_iter().next().expect("checked")
        } else {
            IrType::Union(arms)
        };
    }

    let ty_name = match obj_get(node, "type") {
        Some(CoreValue::Str(s)) => Some(s.as_str()),
        _ => None,
    };

    if ty_name == Some("boolean") {
        return IrType::Prim("bool".into());
    }
    if ty_name == Some("null") {
        return IrType::Prim("null".into());
    }

    if ty_name == Some("string")
        || matches!(obj_get(node, "pattern"), Some(CoreValue::Str(_)))
        || obj_get(node, "minLength").and_then(cv_num_f64).is_some()
        || obj_get(node, "maxLength").and_then(cv_num_f64).is_some()
    {
        let mut pattern_ir: Option<IrType> = None;
        if let Some(CoreValue::Str(pat)) = obj_get(node, "pattern") {
            if let Some(perr) = pattern_error(pat) {
                ic.losses.push(SchemaLoss {
                    kind: SchemaLossKind::NonPortableRegex,
                    path: path.to_string(),
                    construct: "pattern".into(),
                    boundary: SchemaLossBoundary::Both,
                    impact: SchemaLossImpact::Rejected,
                    detail: format!("E4119: non-portable regex /{pat}/: {perr}"),
                });
            } else {
                pattern_ir = Some(IrType::Pattern(pat.clone()));
            }
        }
        let mut preds = Vec::new();
        let make_len_pred = |op: &str, v: f64| IrExpr::Lambda {
            params: vec!["_v0".into()],
            body: Box::new(IrExpr::Bin {
                op: op.into(),
                l: Box::new(IrExpr::Call {
                    fun: Box::new(IrExpr::Member {
                        x: Box::new(IrExpr::Member {
                            x: Box::new(IrExpr::Name("std".into())),
                            name: "string".into(),
                            safe: false,
                        }),
                        name: "length".into(),
                        safe: false,
                    }),
                    args: vec![IrExpr::Name("_v0".into())],
                }),
                r: Box::new(IrExpr::Lit(IrScalar::Int(format!("{:.0}", v)))),
            }),
        };
        if let Some(min_l) = obj_get(node, "minLength").and_then(cv_num_f64) {
            preds.push(make_len_pred(">=", min_l));
        }
        if let Some(max_l) = obj_get(node, "maxLength").and_then(cv_num_f64) {
            preds.push(make_len_pred("<=", max_l));
        }
        return match (pattern_ir, preds.is_empty()) {
            (Some(pir), false) => IrType::Isect(vec![
                pir,
                IrType::Named {
                    name: "string".into(),
                    args: Vec::new(),
                    preds,
                    ext: None,
                },
            ]),
            (Some(pir), true) => pir,
            (None, false) => IrType::Named {
                name: "string".into(),
                args: Vec::new(),
                preds,
                ext: None,
            },
            (None, true) => IrType::Prim("string".into()),
        };
    }

    if ty_name == Some("integer") {
        let lo = if let Some(em) = obj_get(node, "exclusiveMinimum").and_then(cv_num_f64) {
            Some(BigInt::from(em.floor() as i64) + BigInt::from(1))
        } else {
            obj_get(node, "minimum")
                .and_then(cv_num_f64)
                .map(|m| BigInt::from(m.ceil() as i64))
        };
        let excl_max = obj_get(node, "exclusiveMaximum").and_then(cv_num_f64);
        let max_v = obj_get(node, "maximum").and_then(cv_num_f64);
        let excl = excl_max.is_some();
        let hi = if let Some(ex) = excl_max {
            Some(BigInt::from(ex.ceil() as i64))
        } else {
            max_v.map(|m| BigInt::from(m.floor() as i64))
        };
        if let (Some(l), Some(h)) = (lo.as_ref(), hi.as_ref()) {
            return IrType::Range {
                lo: IrBound::Int(l.to_string()),
                hi: IrBound::Int(h.to_string()),
                excl,
            };
        }
        if lo.is_some() || hi.is_some() {
            let mut preds = Vec::new();
            let mk_std_int = |fn_name: &str, v: BigInt| IrExpr::Call {
                fun: Box::new(IrExpr::Member {
                    x: Box::new(IrExpr::Member {
                        x: Box::new(IrExpr::Name("std".into())),
                        name: "int".into(),
                        safe: false,
                    }),
                    name: fn_name.into(),
                    safe: false,
                }),
                args: vec![IrExpr::Lit(IrScalar::Int(v.to_string()))],
            };
            if let Some(l) = lo {
                preds.push(mk_std_int("at_least", l));
            }
            if let Some(h) = hi {
                let adj = if excl { h - BigInt::from(1) } else { h };
                preds.push(mk_std_int("at_most", adj));
            }
            return IrType::Named {
                name: "int".into(),
                args: Vec::new(),
                preds,
                ext: None,
            };
        }
        return IrType::Prim("int".into());
    }

    if ty_name == Some("number") {
        let min_v = obj_get(node, "minimum").and_then(cv_num_f64);
        let ex_min = obj_get(node, "exclusiveMinimum").and_then(cv_num_f64);
        let max_v = obj_get(node, "maximum").and_then(cv_num_f64);
        let ex_max = obj_get(node, "exclusiveMaximum").and_then(cv_num_f64);
        if let (Some(lo_f), true) = (
            min_v.filter(|_| ex_min.is_none()),
            max_v.is_some() || ex_max.is_some(),
        ) {
            let excl = ex_max.is_some();
            let hi_f = ex_max.or(max_v).expect("checked");
            return IrType::Range {
                lo: IrBound::Float(canonical_float(lo_f).unwrap_or_else(|_| lo_f.to_string())),
                hi: IrBound::Float(canonical_float(hi_f).unwrap_or_else(|_| hi_f.to_string())),
                excl,
            };
        }
        let mut preds = Vec::new();
        let mk_pred = |op: &str, f: f64| IrExpr::Lambda {
            params: vec!["_v0".into()],
            body: Box::new(IrExpr::Bin {
                op: op.into(),
                l: Box::new(IrExpr::Name("_v0".into())),
                r: Box::new(IrExpr::Lit(IrScalar::Float(
                    canonical_float(f).unwrap_or_else(|_| f.to_string()),
                ))),
            }),
        };
        if let Some(v) = min_v {
            preds.push(mk_pred(">=", v));
        }
        if let Some(v) = ex_min {
            preds.push(mk_pred(">", v));
        }
        if let Some(v) = max_v {
            preds.push(mk_pred("<=", v));
        }
        if let Some(v) = ex_max {
            preds.push(mk_pred("<", v));
        }
        return if preds.is_empty() {
            IrType::Prim("float".into())
        } else {
            IrType::Named {
                name: "float".into(),
                args: Vec::new(),
                preds,
                ext: None,
            }
        };
    }

    if ty_name == Some("array") || obj_has(node, "items") {
        let elem = match obj_get(node, "items") {
            Some(iv) => convert_foreign_json_schema(iv, &format!("{path}[]"), ic),
            None => IrType::Prim("string".into()),
        };
        let lo = obj_get(node, "minItems")
            .and_then(cv_num_f64)
            .map(|n| IrBound::Int(format!("{:.0}", n)));
        let hi = obj_get(node, "maxItems")
            .and_then(cv_num_f64)
            .map(|n| IrBound::Int(format!("{:.0}", n)));
        return IrType::Array {
            elem: Box::new(elem),
            lo,
            hi,
            excl: false,
        };
    }

    if ty_name == Some("object")
        || obj_has(node, "properties")
        || obj_has(node, "additionalProperties")
    {
        let props: Option<&JsObj> = match obj_get(node, "properties") {
            Some(CoreValue::Object(ps)) => Some(ps),
            _ => None,
        };
        let mut req_set = BTreeSet::new();
        if let Some(CoreValue::Array(req_arr)) = obj_get(node, "required") {
            for r in req_arr {
                if let CoreValue::Str(s) = r {
                    req_set.insert(s.clone());
                }
            }
        }
        if props.is_none_or(Vec::is_empty) {
            if let Some(ap @ CoreValue::Object(_)) = obj_get(node, "additionalProperties") {
                let key_ty = match obj_get(node, "propertyNames") {
                    Some(pn @ CoreValue::Object(_)) => {
                        convert_foreign_json_schema(pn, &format!("{path}<key>"), ic)
                    }
                    _ => IrType::Prim("string".into()),
                };
                let val_ty = convert_foreign_json_schema(ap, &format!("{path}[*]"), ic);
                return IrType::Map {
                    key: Box::new(key_ty),
                    val: Box::new(val_ty),
                };
            }
        }
        let mut members = Vec::new();
        for (k, v) in props.into_iter().flat_map(|ps| ps.iter()) {
            let prop_path = format!("{path}.{k}");
            let prop_ty = convert_foreign_json_schema(v, &prop_path, ic);
            let prop_obj: &JsObj = match v {
                CoreValue::Object(po) => po,
                _ => &const { Vec::new() },
            };
            let mut anns = Vec::new();
            if let Some(CoreValue::Str(desc)) = obj_get(prop_obj, "description") {
                anns.push(IrAnnotation {
                    name: "doc".into(),
                    args: vec![IrExpr::Lit(IrScalar::Str(desc.clone()))],
                    origin: None,
                });
            }
            if matches!(obj_get(prop_obj, "deprecated"), Some(CoreValue::Bool(true))) {
                anns.push(IrAnnotation {
                    name: "deprecated".into(),
                    args: Vec::new(),
                    origin: None,
                });
            }
            if req_set.contains(k) {
                members.push(IrMember {
                    body: IrMemberBody::Required {
                        name: k.clone(),
                        ty: prop_ty,
                    },
                    annotations: anns,
                    origin: None,
                });
            } else if let Some(dflt_sc) = obj_get(prop_obj, "default").and_then(cv_to_ir_scalar) {
                members.push(IrMember {
                    body: IrMemberBody::Defaulted {
                        name: k.clone(),
                        ty: prop_ty,
                        expr: IrExpr::Lit(dflt_sc),
                    },
                    annotations: anns,
                    origin: None,
                });
            } else {
                members.push(IrMember {
                    body: IrMemberBody::Optional {
                        name: k.clone(),
                        ty: prop_ty,
                    },
                    annotations: anns,
                    origin: None,
                });
            }
        }
        let open = match obj_get(node, "additionalProperties") {
            None => true,
            Some(CoreValue::Bool(b)) => *b,
            Some(CoreValue::Null) | Some(CoreValue::Int(_)) => true,
            Some(CoreValue::Str(s)) => !s.is_empty(),
            Some(_) => true,
        };
        return IrType::Record { members, open };
    }

    IrType::Record {
        members: Vec::new(),
        open: true,
    }
}

fn import_embedded_schema(
    schema: &JsObj,
    options: &FromJsonSchemaOptions,
) -> Result<FromJsonSchemaResult, SchemaLossError> {
    let entry = match obj_get(schema, "x-decl-entry") {
        Some(CoreValue::Str(s)) => s.clone(),
        _ => options
            .module_id
            .clone()
            .unwrap_or_else(|| "<schema>".into()),
    };
    let mut defs_by_name: BTreeMap<String, &JsObj> = BTreeMap::new();
    let mut def_order: Vec<String> = Vec::new();
    if let Some(CoreValue::Object(defs)) = obj_get(schema, "$defs") {
        for (k, v) in defs {
            if let CoreValue::Object(vo) = v {
                def_order.push(k.clone());
                defs_by_name.insert(k.clone(), vo);
            }
        }
    }
    let mut ic = ImportContext {
        losses: Vec::new(),
        defs_by_name: &defs_by_name,
    };

    let mut non_type_queue: Vec<IrDecl> = Vec::new();
    if let Some(CoreValue::Array(items)) = obj_get(schema, "x-decl-decls") {
        for item in items {
            if let Some(d) = cv_to_ir_decl(item) {
                non_type_queue.push(d);
            }
        }
    }

    let anon_root_meta: Option<(String, bool, Vec<IrAnnotation>, Option<IrElseTail>)> =
        match obj_get(schema, "x-decl-anon-root") {
            Some(CoreValue::Object(ao)) => {
                let name = match obj_get(ao, "name") {
                    Some(CoreValue::Str(s)) => s.clone(),
                    _ => "__Root".into(),
                };
                let exported = matches!(obj_get(ao, "exported"), Some(CoreValue::Bool(true)));
                let anns = obj_get(ao, "annotations")
                    .and_then(cv_to_ir_anns)
                    .unwrap_or_default();
                let tail = obj_get(ao, "tail").and_then(cv_to_ir_tail);
                Some((name, exported, anns, tail))
            }
            _ => None,
        };

    let extensions: Vec<String> = match obj_get(schema, "x-decl-extensions") {
        Some(CoreValue::Array(items)) => items
            .iter()
            .filter_map(|v| match v {
                CoreValue::Str(s) => Some(s.clone()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };

    let mut extra_modules: Vec<IrModule> = Vec::new();
    if let Some(CoreValue::Array(mods)) = obj_get(schema, "x-decl-extra-modules") {
        for mv in mods {
            if let Some(m) = cv_to_ir_module(mv) {
                extra_modules.push(m);
            }
        }
    }

    let take_non_type = |queue: &mut Vec<IrDecl>, d_kind: &str, d_name: Option<&str>| {
        let pos = queue.iter().position(|item| {
            let (kind, name) = match &item.body {
                IrDeclBody::Type { name, .. } => ("type", Some(name.as_str())),
                IrDeclBody::Const { name, .. } => ("const", Some(name.as_str())),
                IrDeclBody::Func { name, .. } => ("func", Some(name.as_str())),
                IrDeclBody::Output { name, .. } => ("output", Some(name.as_str())),
                IrDeclBody::Input { name, .. } => ("input", Some(name.as_str())),
                IrDeclBody::Diagnostic { name, .. } => ("diagnostic", Some(name.as_str())),
                IrDeclBody::Dimension { name, .. } => ("dimension", Some(name.as_str())),
                IrDeclBody::Unit { name, .. } => ("unit", Some(name.as_str())),
                IrDeclBody::Import { .. } => ("import", None),
                IrDeclBody::ReExport { .. } => ("re_export", None),
            };
            kind == d_kind && (d_name.is_none() || name == d_name)
        });
        pos.map(|i| queue.remove(i))
    };

    let rebuild_type_decl = |name: &str,
                             ic: &mut ImportContext<'_>,
                             queue: &mut Vec<IrDecl>|
     -> Result<IrDecl, SchemaLossError> {
        if let Some((anon_name, exp, anns, tail)) = &anon_root_meta {
            if anon_name == name {
                let root_ty = reconstruct_ir_type_from_embed(schema, ic, "$");
                return Ok(IrDecl {
                    body: IrDeclBody::Type {
                        name: name.to_string(),
                        params: Vec::new(),
                        ty: root_ty,
                        tail: tail.clone(),
                    },
                    exported: *exp,
                    annotations: anns.clone(),
                    origin: None,
                });
            }
        }
        let Some(def_node) = defs_by_name.get(name).copied() else {
            if let Some(fallback) = take_non_type(queue, "type", Some(name)) {
                return Ok(fallback);
            }
            return Err(SchemaLossError::new(
                Vec::new(),
                Some(format!("from_json_schema: missing $defs entry \"{name}\"")),
            ));
        };
        let ty = reconstruct_ir_type_from_embed(def_node, ic, name);
        let mut exported = false;
        let mut tail = None;
        let mut annotations = Vec::new();
        if let Some(CoreValue::Object(meta)) = obj_get(def_node, "x-decl-meta") {
            exported = matches!(obj_get(meta, "exported"), Some(CoreValue::Bool(true)));
            tail = obj_get(meta, "tail").and_then(cv_to_ir_tail);
            if let Some(anns) = obj_get(meta, "annotations").and_then(cv_to_ir_anns) {
                annotations = anns;
            }
        }
        Ok(IrDecl {
            body: IrDeclBody::Type {
                name: name.to_string(),
                params: Vec::new(),
                ty,
                tail,
            },
            exported,
            annotations,
            origin: None,
        })
    };

    let mut decls = Vec::new();
    let mod_id;
    if let Some(CoreValue::Object(mod_meta)) = obj_get(schema, "x-decl-module") {
        mod_id = match obj_get(mod_meta, "id") {
            Some(CoreValue::Str(s)) => s.clone(),
            _ => entry.clone(),
        };
        if let Some(CoreValue::Array(items)) = obj_get(mod_meta, "declarations") {
            for item in items {
                let CoreValue::Object(io) = item else {
                    continue;
                };
                let d_kind = match obj_get(io, "d") {
                    Some(CoreValue::Str(s)) => s.as_str(),
                    _ => continue,
                };
                let d_name = match obj_get(io, "name") {
                    Some(CoreValue::Str(s)) => Some(s.as_str()),
                    _ => None,
                };
                let generic = matches!(obj_get(io, "generic"), Some(CoreValue::Bool(true)));
                if d_kind == "type" && !generic {
                    if let Some(nm) = d_name {
                        decls.push(rebuild_type_decl(nm, &mut ic, &mut non_type_queue)?);
                    }
                } else if let Some(nt) = take_non_type(&mut non_type_queue, d_kind, d_name) {
                    decls.push(nt);
                }
            }
        }
    } else {
        mod_id = entry.clone();
        for nm in &def_order {
            decls.push(rebuild_type_decl(nm, &mut ic, &mut non_type_queue)?);
        }
        decls.extend(non_type_queue);
    }

    let mut modules = vec![IrModule {
        id: mod_id,
        declarations: decls,
        origin: None,
    }];
    modules.extend(extra_modules);

    let envelope = IrEnvelope {
        ir_version: IR_VERSION.into(),
        entry,
        modules,
        extensions,
    };

    let compiled = compile_model(&envelope, &CompileOptions::default());
    if !compiled.ok || compiled.model.is_none() {
        let msg = compiled
            .diagnostics
            .first()
            .map(|d| d.message.as_str())
            .unwrap_or("error");
        return Err(SchemaLossError::new(
            Vec::new(),
            Some(format!(
                "from_json_schema: embedded IR compilation failed: {msg}"
            )),
        ));
    }
    Ok(FromJsonSchemaResult {
        model: compiled.model.expect("checked"),
        losses: Vec::new(),
        fidelity: SchemaFidelity::Exact,
    })
}

/// Import a foreign Draft 2020-12 or `x-decl-*` embedded JSON Schema into a compiled Decl model.
pub fn from_json_schema(
    json_schema: &CoreValue,
    options: Option<&FromJsonSchemaOptions>,
) -> Result<FromJsonSchemaResult, SchemaLossError> {
    let opts = options.cloned().unwrap_or_default();
    let CoreValue::Object(schema_obj) = json_schema else {
        return Err(SchemaLossError::new(
            Vec::new(),
            Some("from_json_schema expects a JSON Schema object".into()),
        ));
    };

    if matches!(obj_get(schema_obj, "x-decl-version"), Some(CoreValue::Str(v)) if v == IR_VERSION) {
        return import_embedded_schema(schema_obj, &opts);
    }

    let raw_defs_cv = obj_get(schema_obj, "$defs").or_else(|| obj_get(schema_obj, "definitions"));
    let mut defs_by_name: BTreeMap<String, &JsObj> = BTreeMap::new();
    let mut def_names: Vec<String> = Vec::new();
    if let Some(CoreValue::Object(raw_defs)) = raw_defs_cv {
        for (k, v) in raw_defs {
            if let CoreValue::Object(vo) = v {
                def_names.push(k.clone());
                defs_by_name.insert(k.clone(), vo);
            }
        }
    }

    let mut ic = ImportContext {
        losses: Vec::new(),
        defs_by_name: &defs_by_name,
    };
    let mut decls = Vec::new();
    for name in &def_names {
        let def_node = defs_by_name[name];
        let ty = convert_foreign_json_schema(&CoreValue::Object(def_node.clone()), name, &mut ic);
        let mut anns = Vec::new();
        if let Some(CoreValue::Str(desc)) = obj_get(def_node, "description") {
            anns.push(IrAnnotation {
                name: "doc".into(),
                args: vec![IrExpr::Lit(IrScalar::Str(desc.clone()))],
                origin: None,
            });
        }
        if matches!(obj_get(def_node, "deprecated"), Some(CoreValue::Bool(true))) {
            anns.push(IrAnnotation {
                name: "deprecated".into(),
                args: Vec::new(),
                origin: None,
            });
        }
        decls.push(IrDecl {
            body: IrDeclBody::Type {
                name: name.clone(),
                params: Vec::new(),
                ty,
                tail: None,
            },
            exported: true,
            annotations: anns,
            origin: None,
        });
    }

    let root_type_ref = if let Some(CoreValue::Str(r)) = obj_get(schema_obj, "$ref") {
        if let Some(target_name) = r.strip_prefix("#/$defs/") {
            if !target_name.contains('/') && defs_by_name.contains_key(target_name) {
                IrType::Named {
                    name: target_name.to_string(),
                    args: Vec::new(),
                    preds: Vec::new(),
                    ext: None,
                }
            } else {
                convert_foreign_json_schema(json_schema, "$", &mut ic)
            }
        } else {
            convert_foreign_json_schema(json_schema, "$", &mut ic)
        }
    } else {
        let root_type = convert_foreign_json_schema(json_schema, "$", &mut ic);
        let root_name = opts.root_type.unwrap_or_else(|| "__Root".into());
        let mut root_anns = Vec::new();
        if let Some(CoreValue::Str(desc)) = obj_get(schema_obj, "description") {
            root_anns.push(IrAnnotation {
                name: "doc".into(),
                args: vec![IrExpr::Lit(IrScalar::Str(desc.clone()))],
                origin: None,
            });
        }
        if matches!(
            obj_get(schema_obj, "deprecated"),
            Some(CoreValue::Bool(true))
        ) {
            root_anns.push(IrAnnotation {
                name: "deprecated".into(),
                args: Vec::new(),
                origin: None,
            });
        }
        decls.push(IrDecl {
            body: IrDeclBody::Type {
                name: root_name.clone(),
                params: Vec::new(),
                ty: root_type,
                tail: None,
            },
            exported: true,
            annotations: root_anns,
            origin: None,
        });
        IrType::Named {
            name: root_name,
            args: Vec::new(),
            preds: Vec::new(),
            ext: None,
        }
    };

    decls.push(IrDecl {
        body: IrDeclBody::Input {
            name: "__value".into(),
            ty: root_type_ref,
            fallback: None,
        },
        exported: true,
        annotations: Vec::new(),
        origin: None,
    });

    let mod_id = opts.module_id.unwrap_or_else(|| "<json-schema>".into());
    let envelope = IrEnvelope {
        ir_version: IR_VERSION.into(),
        entry: mod_id.clone(),
        modules: vec![IrModule {
            id: mod_id.clone(),
            declarations: decls,
            origin: None,
        }],
        extensions: Vec::new(),
    };

    let sorted_losses = sort_losses(ic.losses);
    if opts.loss_policy == LossPolicy::Strict && !sorted_losses.is_empty() {
        return Err(SchemaLossError::new(sorted_losses, None));
    }

    let struct_diags = validate_ir_envelope(&envelope, &mod_id);
    if let Some(first) = struct_diags.first() {
        return Err(SchemaLossError::new(
            sorted_losses,
            Some(format!(
                "from_json_schema produced invalid IR: {}",
                first.message
            )),
        ));
    }
    let compiled = compile_model(&envelope, &CompileOptions::default());
    if !compiled.ok || compiled.model.is_none() {
        let msg = compiled
            .diagnostics
            .first()
            .map(|d| d.message.as_str())
            .unwrap_or("error");
        return Err(SchemaLossError::new(
            sorted_losses,
            Some(format!("from_json_schema compilation failed: {msg}")),
        ));
    }

    let fidelity = if sorted_losses.is_empty() {
        SchemaFidelity::Exact
    } else {
        SchemaFidelity::Narrowed
    };
    Ok(FromJsonSchemaResult {
        model: compiled.model.expect("checked"),
        losses: sorted_losses,
        fidelity,
    })
}

/// Export a hybrid bundle containing both raw `decl-ir/v1` and embedded JSON Schema Draft 2020-12.
pub fn export_hybrid_bundle<'a>(
    target: impl Into<JsonSchemaTarget<'a>>,
    options: Option<&ToJsonSchemaOptions>,
) -> Result<HybridSchemaBundle, SchemaLossError> {
    let tgt = target.into();
    let owned_model: CompiledModel;
    let model_ref: &CompiledModel = match tgt {
        JsonSchemaTarget::Compiled(c) => c.model(),
        JsonSchemaTarget::Model(m) => m,
        JsonSchemaTarget::Type(t) => {
            owned_model = TypeCompiler::compile(t, None)
                .map_err(|e| SchemaLossError::new(Vec::new(), Some(e.message)))?
                .model()
                .clone();
            &owned_model
        }
    };
    let mut export_opts = options.cloned().unwrap_or_default();
    if options.is_none() || export_opts.loss_policy == LossPolicy::Strict {
        export_opts.loss_policy = LossPolicy::Embed;
    }
    let res = to_json_schema(model_ref, Some(&export_opts))?;
    Ok(HybridSchemaBundle {
        ir: model_ref.envelope().clone(),
        json_schema: res.schema,
        losses: res.losses,
        fidelity: res.fidelity,
    })
}
